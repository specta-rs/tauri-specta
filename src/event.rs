use std::{
    any::TypeId,
    collections::{BTreeMap, HashMap},
    sync::{Arc, RwLock},
};

use serde::{Serialize, de::DeserializeOwned};
use specta::{Type, Types, datatype::Reference};
use tauri::{Emitter, EventId, EventTarget, Listener, Manager, Runtime};

use crate::name::resolve_tauri_event_name;

/// An event registered by `collect_events!`, before its type metadata is built.
#[derive(Clone)]
pub(crate) struct EventRegistration {
    /// The Rust type's `type_name`, used to make duplicate errors actionable.
    pub(crate) type_name: &'static str,
    /// The Rust type's `TypeId`, which keys the mounted registry.
    pub(crate) type_id: TypeId,
    /// Builds the event's type metadata.
    pub(crate) build: fn(&mut Types) -> Reference,
}

/// One event type that was registered under a name another type already used.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DuplicateEvent {
    /// The duplicated Tauri event name.
    pub(crate) name: &'static str,
    /// The Rust type that registered the name first.
    pub(crate) first: &'static str,
    /// The Rust type whose registration was rejected.
    pub(crate) duplicate: &'static str,
}

/// A wrapper around the output of the `collect_events` macro.
///
/// This acts to seal the implementation details of the macro.
#[derive(Clone, Default)]
pub struct Events {
    pub(crate) events: BTreeMap<&'static str, EventRegistration>,
    /// Event types registered more than once under one name.
    ///
    /// The first registration is kept and the conflict is reported by
    /// [`Builder::mount_events`](crate::Builder::mount_events) and by export, so a
    /// duplicate does not abort setup.
    pub(crate) duplicates: Vec<DuplicateEvent>,
}

impl Events {
    /// Registers one event, keeping the first type under a name.
    ///
    /// A different type under an existing name is recorded in [`duplicates`](Self::duplicates)
    /// rather than replacing the first; the same type is the same registration and is
    /// ignored. `collect_events!` and [`merge`](Self::merge) both go through this, so the
    /// two cannot disagree about a name.
    pub(crate) fn insert(&mut self, name: &'static str, registration: EventRegistration) {
        let previous = self
            .events
            .get(name)
            .map(|first| (first.type_id, first.type_name));

        match previous {
            Some((type_id, _)) if type_id == registration.type_id => {}
            Some((_, first)) => self.record_duplicate(name, first, registration.type_name),
            None => {
                self.events.insert(name, registration);
            }
        }
    }

    /// Records the first conflict under a name, leaving an earlier record intact.
    fn record_duplicate(
        &mut self,
        name: &'static str,
        first: &'static str,
        duplicate: &'static str,
    ) {
        if !self.duplicates.iter().any(|existing| existing.name == name) {
            self.duplicates.push(DuplicateEvent {
                name,
                first,
                duplicate,
            });
        }
    }

    /// Combines two event collections.
    ///
    /// Merging follows the same rules as one `collect_events!` list: the earlier
    /// registration wins, and a different type under a name already in `self` is recorded
    /// as a duplicate for [`Builder::mount_events`](crate::Builder::mount_events) and export
    /// to report. Registering the same type again is a no-op.
    ///
    /// `self` is the earlier collection, so its registration is the one kept when the two
    /// collections use the same name. A duplicate reported by `other` is only carried over
    /// when its winning type is still the one under that name; otherwise `self` is the
    /// first type and the reported pair names it instead.
    #[must_use]
    pub fn merge(mut self, other: Self) -> Self {
        let Self { events, duplicates } = other;

        for (name, registration) in events {
            let merged_duplicate = duplicates
                .iter()
                .find(|duplicate| duplicate.name == name)
                .map(|duplicate| duplicate.duplicate);

            let previous = self
                .events
                .get(&name)
                .map(|first| (first.type_id, first.type_name));

            match previous {
                Some((type_id, first)) if type_id == registration.type_id => {
                    if let Some(duplicate) = merged_duplicate {
                        self.record_duplicate(name, first, duplicate);
                    }
                }
                Some((_, first)) => {
                    self.record_duplicate(name, first, registration.type_name);
                }
                None => {
                    let first = registration.type_name;
                    self.events.insert(name, registration);
                    if let Some(duplicate) = merged_duplicate {
                        self.record_duplicate(name, first, duplicate);
                    }
                }
            }
        }

        self
    }
}

#[derive(Default)]
pub(crate) struct EventRegistryMeta {
    pub plugin_name: Option<&'static str>,
    /// The Tauri name, resolved once when the event is mounted.
    ///
    /// A plugin namespace makes the name differ from `E::NAME`, and an app may emit an
    /// event thousands of times, so the resolved name is stored here rather than rebuilt
    /// on every dispatch. It is shared behind an `Arc` so a dispatch can drop the registry
    /// lock before calling into Tauri instead of holding it across user code.
    name: Arc<str>,
}

impl EventRegistryMeta {
    pub fn new(plugin_name: Option<&'static str>, name: &str) -> Self {
        Self {
            plugin_name,
            name: Arc::from(&*resolve_tauri_event_name(plugin_name, name)),
        }
    }
}

/// A struct for managing events that is put into Tauri's state.
#[derive(Default)]
pub(crate) struct EventRegistry(pub(crate) RwLock<HashMap<TypeId, EventRegistryMeta>>);

impl EventRegistry {
    /// gets the name of the event (taking into account plugin prefixes) and ensuring it was correctly mounted to the current app.
    pub fn get_event_name<E: Event, R: Runtime>(handle: &impl Manager<R>) -> Arc<str> {
        get_event_name_by_id(handle, TypeId::of::<E>(), E::NAME)
    }

    pub fn get_or_manage<R: Runtime>(handle: &impl Manager<R>) -> tauri::State<'_, Self> {
        if handle.try_state::<Self>().is_none() {
            handle.manage(Self::default());
        }

        handle.state::<Self>()
    }
}

/// The registry lookup behind [`EventRegistry::get_event_name`], without the event
/// type parameter so it is compiled once per runtime instead of once per event.
#[allow(clippy::panic)]
fn get_event_name_by_id<R: Runtime>(
    handle: &impl Manager<R>,
    id: TypeId,
    name: &'static str,
) -> Arc<str> {
    let this = handle.try_state::<EventRegistry>().expect(
        "EventRegistry not found in Tauri state - Did you forget to call Builder::mount_events?",
    ).inner();

    let map = this.0.read().expect("Failed to read EventRegistry");
    map.get(&id)
        .unwrap_or_else(|| panic!("Event {name} not found in registry!"))
        .name
        .clone()
}

/// A typed event that was emitted.
pub struct TypedEvent<T: Event> {
    /// The [`EventId`] of the handler that was triggered.
    pub id: EventId,
    /// The event payload.
    pub payload: T,
}

macro_rules! make_handler {
    ($handler:ident) => {
        move |event| {
            $handler(TypedEvent {
                id: event.id(),
                payload: serde_json::from_str(event.payload())
                    .expect("Failed to deserialize event payload"),
            });
        }
    };
}

/// Extends your event type with typesafe methods for listening to and emitting events.
///
/// You should rely on the [`Event`](macro@crate::Event) derive macro to implement this for you.
///
/// Be aware most methods take anything that implements [`Manager`](tauri::Manager) so you can can scope the message using all of the following Tauri types:
///  - [`App`](https://docs.rs/tauri/2.0.0-beta.16/tauri/struct.App.html)
///  - [`AppHandle`](https://docs.rs/tauri/2.0.0-beta.16/tauri/struct.AppHandle.html)
///  - [`Webview`](https://docs.rs/tauri/2.0.0-beta.16/tauri/webview/struct.Webview.html)
///  - [`WebviewWindow`](https://docs.rs/tauri/2.0.0-beta.16/tauri/webview/struct.WebviewWindow.html)
///  - [`Window`](https://docs.rs/tauri/2.0.0-beta.16/tauri/window/struct.Window.html)
///
///
/// # Example
/// ```rust
/// use serde::{Serialize, Deserialize};
/// use specta::Type;
/// use tauri_specta::Event;
/// use tauri::AppHandle;
///
/// #[derive(Debug, Clone, Serialize, Deserialize, Type, Event)]
/// pub struct MyEvent(String);
///
/// fn use_event(app_handle: AppHandle<tauri::Wry>) {
///     MyEvent::listen(&app_handle, |event| {
///         dbg!(event.payload);
///     });
///
///     MyEvent("Test".to_string()).emit(&app_handle).ok();
/// }
/// ```
pub trait Event: Type + Sized + 'static {
    /// The unique name for this event. Derived from the struct's name via the [`Event`](macro@crate::Event) derive macro.
    const NAME: &'static str;

    /// Listen to an emitted event on this manager.
    fn listen<F, R: Runtime, H: Listener<R> + Manager<R>>(handle: &H, handler: F) -> EventId
    where
        F: Fn(TypedEvent<Self>) + Send + 'static,
        Self: DeserializeOwned,
    {
        handle.listen(
            String::from(&*EventRegistry::get_event_name::<Self, _>(handle)),
            make_handler!(handler),
        )
    }

    /// Listen to an emitted event to any [target](EventTarget).
    fn listen_any<F, R: Runtime, H: Listener<R> + Manager<R>>(handle: &H, handler: F) -> EventId
    where
        F: Fn(TypedEvent<Self>) + Send + 'static,
        Self: DeserializeOwned,
    {
        handle.listen_any(
            String::from(&*EventRegistry::get_event_name::<Self, _>(handle)),
            make_handler!(handler),
        )
    }

    /// Listen to an event on this manager only once.
    fn once<F, R: Runtime, H: Listener<R> + Manager<R>>(handle: &H, handler: F) -> EventId
    where
        F: FnOnce(TypedEvent<Self>) + Send + 'static,
        Self: DeserializeOwned,
    {
        handle.once(
            String::from(&*EventRegistry::get_event_name::<Self, _>(handle)),
            make_handler!(handler),
        )
    }

    /// Listens once to an emitted event to any [target](EventTarget) .
    ///
    /// See [`Self::listen_any`] for more information.
    fn once_any<F, R: Runtime, H: Listener<R> + Manager<R>>(handle: &H, handler: F) -> EventId
    where
        F: FnOnce(TypedEvent<Self>) + Send + 'static,
        Self: DeserializeOwned,
    {
        handle.once_any(
            String::from(&*EventRegistry::get_event_name::<Self, _>(handle)),
            make_handler!(handler),
        )
    }

    /// Emits an event to all [targets](EventTarget).
    fn emit<R: Runtime, H: Emitter<R> + Manager<R>>(&self, handle: &H) -> tauri::Result<()>
    where
        Self: Serialize,
    {
        handle.emit(&EventRegistry::get_event_name::<Self, _>(handle), self)
    }

    /// Emits an event to all [targets](EventTarget) matching the given target.
    fn emit_to<R: Runtime, H: Emitter<R> + Manager<R>, I: Into<EventTarget>>(
        &self,
        handle: &H,
        target: I,
    ) -> tauri::Result<()>
    where
        Self: Serialize,
    {
        handle.emit_to(
            target,
            &EventRegistry::get_event_name::<Self, _>(handle),
            self,
        )
    }

    /// Emits an event to all [targets](EventTarget) based on the given filter.
    fn emit_filter<F, R: Runtime, H: Emitter<R> + Manager<R>>(
        &self,
        handle: &H,
        filter: F,
    ) -> tauri::Result<()>
    where
        F: Fn(&EventTarget) -> bool,
        Self: Serialize,
    {
        handle.emit_filter(
            &EventRegistry::get_event_name::<Self, _>(handle),
            self,
            filter,
        )
    }
}
