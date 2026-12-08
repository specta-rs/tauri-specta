use std::{
    any::TypeId,
    borrow::Cow,
    collections::BTreeMap,
    fmt, io,
    path::Path,
    sync::atomic::{AtomicBool, Ordering},
};

use crate::{
    Casing, Command, Commands, EventRegistry, Events, LanguageExt,
    event::{DuplicateEvent, EventRegistryMeta},
    name::{
        invalid_plugin_name, is_reserved_tauri_event_name, is_valid_tauri_event_name,
        resolve_tauri_event_name,
    },
};
use serde::Serialize;
use specta::{Type, Types, datatype::Reference};
#[cfg(any(feature = "javascript", feature = "typescript"))]
use specta_typescript::semantic;
use tauri::{Manager, Runtime, ipc::Invoke};

/// The mode which the error handling is done in the bindings.
#[derive(Debug, Default, Copy, Clone, PartialEq, Eq)]
pub enum ErrorHandlingMode {
    /// Errors will be thrown.
    ///
    /// This is the default and matches what a plain [`tauri::command`] does: a failed
    /// command rejects the returned promise. Command results are typed as `T`, and the
    /// error type is not represented in the bindings.
    #[default]
    Throw,
    /// Errors will be returned as a status-tagged result object.
    ///
    /// Successful commands return `{ status: "ok"; data: T }`, failed commands return
    /// `{ status: "error"; error: E }`.
    Result,
    /// Errors will be returned as a status-tagged result object, with the error
    /// typed as `unknown`.
    ///
    /// This is the same shape as [`ErrorHandlingMode::Result`] — successful
    /// commands return `{ status: "ok"; data: T }`, failed commands return
    /// `{ status: "error"; error: unknown }` — but the injected runtime never
    /// rethrows, so every rejection is delivered inside the result object.
    ///
    /// A rejected `invoke` may carry the command's own error value or a
    /// framework-level failure (an unknown command, a badly typed argument, an
    /// ACL denial) and the two are indistinguishable at the JavaScript
    /// boundary. [`ErrorHandlingMode::Result`] assumes the value is the
    /// command's declared error type and rethrows anything that is an `Error`
    /// instance, which escapes the result union. Use this mode when you want
    /// exhaustive handling with no escape hatch and are happy to narrow the
    /// error yourself.
    ResultUnknown,
    /// Errors will be returned as a data/error result object.
    ///
    /// Successful commands return `{ data: T, error: null }`, while failed
    /// commands return `{ data: null, error: E }`.
    DataError,
}

/// Builder for configuring Tauri Specta in your application.
///
/// # Example
///
/// You can copy the following code into your `main.rs` file to get started with Tauri Specta.
///
/// This will automatically export a [Typescript](https://www.typescriptlang.org) file containing bindings for all of your commands and events.
///
/// You can extend this example by calling other methods on the builder to configure your application further.
///
/// ```rust,no_run
/// use tauri_specta::{collect_commands, collect_events, Builder};
/// use specta_typescript::Typescript;
///
///
/// let mut builder = Builder::new()
///     .commands(collect_commands![])
///     .events(collect_events![]);
///
/// #[cfg(debug_assertions)]
/// builder
///     .export(Typescript::default(), "../src/bindings.ts")
///     .expect("Failed to export typescript bindings");
///
/// tauri::Builder::default()
///     .invoke_handler(builder.invoke_handler()) // < Required for commands to work
///     .setup(move |app| {
///         builder.mount_events(app)?; // < Required for events to work
///
///         Ok(())
///     })
///     .run(tauri::test::mock_context(tauri::test::noop_assets()))
///     .expect("error while running tauri application");
/// ```
///
/// # Exporting using JSDoc
///
/// ```rust,no_run
/// use tauri_specta::{collect_commands,collect_events,Builder};
/// use specta_typescript::JSDoc;
///
///
/// let mut builder = Builder::new()
///     .commands(collect_commands![])
///     .events(collect_events![]);
///
/// // exporting to JsDoc
/// #[cfg(debug_assertions)]
/// builder
///     .export(JSDoc::default(), "../src/bindings.js")
///     .expect("Failed to export jsdoc bindings");
///
/// tauri::Builder::default()
///     .invoke_handler(builder.invoke_handler()) // < Required for commands to work
///     .setup(move |app| {
///         builder.mount_events(app)?; // < Required for events to work
///
///         Ok(())
///     })
///     .run(tauri::test::mock_context(tauri::test::noop_assets()))
///     .expect("error while running tauri application");
/// ```
#[non_exhaustive]
pub struct Builder<R: Runtime> {
    commands: Commands<R>,
    cfg: BuilderConfiguration,
    type_registrations: Vec<TypeRegistration>,
    /// Set once `invoke_handler` has captured the current command handler.
    ///
    /// Registering commands after that would leave the captured handler stale, so the
    /// debug assertion in [`Builder::commands`] rejects it.
    handler_taken: AtomicBool,
}

impl<R: Runtime> fmt::Debug for Builder<R> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Builder")
            .field("commands", &self.commands)
            .field("cfg", &self.cfg)
            .finish()
    }
}

#[derive(Clone)]
enum TypeRegistration {
    Commands,
    Events(Events),
    ExplicitType(fn(&mut Types)),
    ExplicitTypes(Types),
}

impl TypeRegistration {
    #[allow(clippy::panic)]
    fn apply<R: Runtime>(&self, commands: &Commands<R>, cfg: &mut BuilderConfiguration) {
        match self {
            Self::Commands => {
                cfg.commands = commands.collect(&mut cfg.types);
                if let Some(name) = crate::commands::duplicate_command_name(&cfg.commands) {
                    panic!(
                        "Command '{name}' is registered multiple times. Remove the duplicate registration."
                    );
                }
            }
            Self::Events(events) => {
                cfg.events.clear();
                cfg.events
                    .extend(events.events.iter().map(|(name, registration)| {
                        (
                            *name,
                            (registration.type_id, (registration.build)(&mut cfg.types)),
                        )
                    }));
                cfg.duplicate_events.clone_from(&events.duplicates);
            }
            Self::ExplicitType(register) => register(&mut cfg.types),
            Self::ExplicitTypes(types) => cfg.types.extend(types),
        }
    }
}

#[derive(Debug, Clone, Default)]
#[non_exhaustive]
/// Serializable builder state used to configure exported commands, events, and types.
pub struct BuilderConfiguration {
    /// Plugin name used when generating bindings for plugin commands.
    pub plugin_name: Option<&'static str>,
    /// Commands registered on the builder.
    pub commands: Vec<Command>,
    /// Error handling mode used by generated bindings.
    pub error_handling: ErrorHandlingMode,
    /// Event names mapped to their type metadata.
    pub events: BTreeMap<&'static str, (TypeId, Reference)>,
    /// Event types registered more than once in one collection, reported at mount/export.
    pub(crate) duplicate_events: Vec<DuplicateEvent>,
    /// Collected Specta types referenced by commands, events, and manual registrations.
    pub types: Types,
    /// Constants exported alongside generated bindings.
    pub constants: BTreeMap<Cow<'static, str>, serde_json::Value>,
    /// Constants whose value could not be serialized, as `(key, error)`.
    ///
    /// `Builder::constant` cannot fail without breaking its builder signature, so a
    /// serialization failure is deferred and reported when the bindings are exported. A
    /// key appears at most once: setting it again replaces the entry.
    pub(crate) constant_errors: Vec<(Cow<'static, str>, String)>,
    /// Implementation source used for typed frontend error helpers.
    pub typed_error_impl: Cow<'static, str>,
    /// Semantic type handling configuration for supported exporters.
    #[cfg(any(feature = "javascript", feature = "typescript"))]
    pub semantic_types: Option<semantic::Configuration>,
    /// Whether BigInt-style types should be exported as TypeScript `number`.
    #[cfg(any(feature = "javascript", feature = "typescript"))]
    pub dangerously_cast_bigints_to_number: bool,
    /// Whether serde serialize/deserialize phase differences should be ignored.
    pub disable_serde_phases: bool,
    /// Casing applied to generated command and event accessor names.
    pub function_casing: Casing,
    /// Whether typed mock helpers are exported alongside the bindings.
    pub mocks: bool,
}

impl BuilderConfiguration {
    /// The name a command's generated frontend accessor is derived from, before casing.
    ///
    /// This is the command's Rust identifier even when `#[tauri::command(rename = "...")]`
    /// changed the IPC name the bindings invoke.
    pub fn command_accessor_name<'a>(&'a self, command: &'a Command) -> &'a str {
        &command.accessor
    }

    /// Clone the configuration without its type graph.
    ///
    /// An export has to own the configuration that generates the runtime, but only the
    /// one consumer that needs a graph of its own (the semantic runtime types) reads
    /// [`types`](Self::types). Copying the graph is one of the largest and least useful
    /// parts of an export, so the caller that does not need it gets an empty collection.
    #[cfg(any(feature = "javascript", feature = "typescript"))]
    pub(crate) fn clone_without_types(&self) -> Self {
        Self {
            plugin_name: self.plugin_name,
            commands: self.commands.clone(),
            error_handling: self.error_handling,
            events: self.events.clone(),
            duplicate_events: self.duplicate_events.clone(),
            types: Types::default(),
            constants: self.constants.clone(),
            constant_errors: self.constant_errors.clone(),
            typed_error_impl: self.typed_error_impl.clone(),
            semantic_types: self.semantic_types.clone(),
            dangerously_cast_bigints_to_number: self.dangerously_cast_bigints_to_number,
            disable_serde_phases: self.disable_serde_phases,
            function_casing: self.function_casing,
            mocks: self.mocks,
        }
    }
}

impl<R: Runtime> Default for Builder<R> {
    fn default() -> Self {
        Self {
            commands: Default::default(),
            cfg: Default::default(),
            type_registrations: Vec::new(),
            handler_taken: AtomicBool::new(false),
        }
    }
}

impl<R: Runtime> Clone for Builder<R> {
    fn clone(&self) -> Self {
        Self {
            commands: self.commands.clone(),
            cfg: self.cfg.clone(),
            type_registrations: self.type_registrations.clone(),
            // The clone has not handed its handler to Tauri yet.
            handler_taken: AtomicBool::new(false),
        }
    }
}

/// An error from [`Builder::mount_events`].
///
/// The mount registers nothing when it returns an error, so the registry is left in the
/// state it was in before the call.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum MountEventsError {
    /// The builder's plugin name cannot namespace its commands or events.
    ///
    /// A plugin command is addressed as `plugin:<name>|<command>`, and Tauri splits the
    /// name at the first `|`. An invalid name makes every command this builder exports
    /// impossible to invoke, whether or not the builder also collects events.
    #[error(
        "Plugin name '{plugin}' is not valid because {reason}. Commands generated with it could never be invoked."
    )]
    InvalidPluginName {
        /// The configured plugin name.
        plugin: &'static str,
        /// Why Tauri cannot route with it.
        reason: &'static str,
    },
    /// An event resolves to a name Tauri does not accept.
    ///
    /// Tauri only checks this when the event is first used, where `emit` returns an error
    /// and `listen` panics.
    #[error(
        "Event '{event}' would mount as '{resolved}', which is not a valid Tauri event name. Tauri only accepts alphanumeric characters, '-', '/', ':' and '_', so change the event's `#[tauri_specta(event_name = ...)]` or the plugin name."
    )]
    InvalidEventName {
        /// The event's own name, before the plugin namespace.
        event: &'static str,
        /// The name the event would be mounted under.
        resolved: String,
    },
    /// An event resolves into Tauri's reserved `tauri://` namespace.
    ///
    /// Tauri emits its own lifecycle and drag-and-drop events there with payloads of its
    /// own. A listener for the user event would receive one of those payloads instead, and
    /// the typed event's deserialization panics.
    #[error(
        "Event '{event}' would mount as '{resolved}', which is in Tauri's reserved 'tauri://' namespace. Tauri emits its own events there, so a listener would receive another payload and fail to deserialize it. Change the event's `#[tauri_specta(event_name = ...)]`."
    )]
    ReservedEventName {
        /// The event's own name, before the plugin namespace.
        event: &'static str,
        /// The name the event would be mounted under.
        resolved: String,
    },
    /// An event name is registered more than once in one collection.
    ///
    /// Only the first type could ever be reached, so the collection is rejected.
    #[error(
        "Event '{event}' is registered by both '{first}' and '{duplicate}'. Only one of them could ever be reached, so give each Rust event type a distinct name with `#[tauri_specta(event_name = ...)]`."
    )]
    DuplicateEventName {
        /// The duplicated event name.
        event: &'static str,
        /// The Rust type that registered the name first.
        first: &'static str,
        /// The Rust type whose registration was rejected.
        duplicate: &'static str,
    },
    /// An event type is already mounted under a different namespace on this app.
    ///
    /// The same Rust event type cannot resolve to two Tauri names.
    #[error(
        "Event '{event}' is already mounted as '{mounted}' and cannot also be mounted as '{requested}' in the same Tauri app. Use a distinct Rust event type for each namespace."
    )]
    NamespaceConflict {
        /// The event's own name.
        event: &'static str,
        /// The Tauri name it is already mounted under.
        mounted: String,
        /// The Tauri name this mount would use.
        requested: String,
    },
}

impl<R: Runtime> Builder<R> {
    /// Construct a new Tauri Specta builder.
    pub fn new() -> Self {
        Self::default()
    }

    fn register(mut self, registration: TypeRegistration) -> Self {
        use TypeRegistration::{Commands, Events};

        if matches!(&registration, Commands | Events(_))
            && let Some(index) = self.type_registrations.iter().position(|previous| {
                matches!(
                    (previous, &registration),
                    (Commands, Commands) | (Events(_), Events(_))
                )
            })
        {
            // Types has no way to remove one registration's definitions or roots.
            // Replay the surviving registrations in order: the first definition wins
            // when multiple registrations supply the same type.
            self.type_registrations.remove(index);
            self.cfg.types = Types::default();
            self.cfg.duplicate_events.clear();
            for previous in &self.type_registrations {
                previous.apply(&self.commands, &mut self.cfg);
            }
        }

        registration.apply(&self.commands, &mut self.cfg);
        self.type_registrations.push(registration);
        self
    }

    /// Set the name of the current plugin.
    ///
    /// This is used to ensure the generated bindings correctly reference the plugin.
    ///
    /// Tauri addresses a plugin command as `plugin:<name>|<command>` and an event as
    /// `plugin:<name>:<event>`. A name that is empty, or that contains the `|` Tauri
    /// splits the command form on, can never route. [`Builder::export`] and
    /// [`Builder::mount_events`] reject such a name whether or not the builder collects
    /// events.
    ///
    /// # Example
    ///
    /// ```rust
    /// use tauri_specta::Builder;
    ///
    /// let builder = Builder::<tauri::Wry>::new().plugin_name("sample");
    /// ```
    pub fn plugin_name(mut self, plugin_name: &'static str) -> Self {
        self.cfg.plugin_name = Some(plugin_name);
        self
    }

    /// Register commands with the builder.
    ///
    /// This replaces any previously registered commands, including types collected
    /// only for those commands. Call it before [`Builder::invoke_handler`], which
    /// captures the handler at the point it is called.
    ///
    /// # Panics
    ///
    /// Panics if the same command is registered twice. Generated bindings key commands by
    /// name, so a duplicate would silently keep only the last registration. This is checked
    /// here rather than at export so it also fires in release builds, which usually don't
    /// export bindings.
    ///
    /// In debug builds it also panics when [`Builder::invoke_handler`] has already captured
    /// the command handler.
    ///
    /// # Example
    ///
    /// ```rust
    /// use tauri_specta::{Builder, collect_commands};
    ///
    /// #[tauri::command]
    /// fn hello_world(my_name: String) -> String {
    ///     format!("Hello, {my_name}! You've been greeted from Rust!")
    /// }
    ///
    /// let mut builder = Builder::<tauri::Wry>::new().commands(collect_commands![hello_world]);
    /// ```
    pub fn commands(mut self, commands: Commands<R>) -> Self {
        debug_assert!(
            !self.handler_taken.load(Ordering::Relaxed),
            "Builder::commands was called after Builder::invoke_handler. The handler captured earlier would not include these commands; register commands before calling invoke_handler."
        );
        self.commands = commands;
        self.register(TypeRegistration::Commands)
    }

    /// Register events with the builder.
    ///
    /// This replaces any previously registered events, including types collected
    /// only for those events. Use [`Events::merge`] to combine event collections first.
    ///
    /// # Example
    ///
    /// ```rust
    /// use serde::{Serialize, Deserialize};
    /// use specta::Type;
    /// use tauri_specta::{Builder, collect_events, Event};
    ///
    /// #[derive(Serialize, Deserialize, Debug, Clone, Type, Event)]
    /// pub struct DemoEvent(String);
    ///
    /// let mut builder = Builder::<tauri::Wry>::new().events(collect_events![DemoEvent]);
    /// ```
    pub fn events(self, events: Events) -> Self {
        self.register(TypeRegistration::Events(events))
    }

    /// Export a new type with the frontend.
    ///
    /// This is useful if you want to export types that do not appear in any events or commands.
    ///
    /// # Example
    ///
    /// ```rust
    /// use tauri_specta::Builder;
    /// use serde::{Serialize, Deserialize};
    /// use specta::Type;
    ///
    /// #[derive(Serialize, Deserialize, Type)]
    /// pub struct MyStruct {
    ///     a: String
    /// }
    ///
    /// let mut builder = Builder::<tauri::Wry>::new().typ::<MyStruct>();
    /// ```
    pub fn typ<T: Type>(self) -> Self {
        self.register(TypeRegistration::ExplicitType(|types| {
            types.register_mut::<T>();
        }))
    }

    /// Export a group of types to the frontend.
    ///
    /// This is useful if you want to export types that do not appear in any events or commands.
    ///
    /// # Example
    ///
    /// ```rust
    /// use tauri_specta::Builder;
    /// use specta::{Type, Types};
    ///
    /// let mut builder = Builder::<tauri::Wry>::new().types(&Types::default());
    /// ```
    pub fn types(self, types: &Types) -> Self {
        self.register(TypeRegistration::ExplicitTypes(types.clone()))
    }

    /// Export a constant value to the frontend.
    ///
    /// This is useful to share application-wide constants or expose data which is generated by Rust.
    ///
    /// The key is emitted verbatim as `export const <key> = ...`, so it must be a valid
    /// JavaScript binding name. Export fails with an error naming the key when it is not an
    /// identifier, is a reserved word, or would redeclare a name the generated runtime or
    /// the configured layout already declares (a command or event accessor object, a
    /// TypeScript type import, a namespace alias, ...). Keys are never renamed or quoted.
    ///
    /// A value that cannot be serialized to JSON is reported by export as well; the
    /// builder call itself cannot fail. Setting the same key again replaces the value and
    /// any earlier failure for that key, so export only reports a failure that still
    /// applies.
    ///
    /// # Example
    ///
    /// ```rust
    /// use tauri_specta::Builder;
    ///
    /// let mut builder = Builder::<tauri::Wry>::new().constant("CONSTANT_NAME","ANY_CONSTANT_VALUE");
    /// ```
    pub fn constant<T: Serialize>(mut self, k: impl Into<Cow<'static, str>>, v: T) -> Self {
        let key = k.into();

        // A later set of a key replaces whatever the earlier one recorded, so export only
        // ever sees the failure of the value that is actually in the builder.
        self.cfg
            .constant_errors
            .retain(|(existing, _)| *existing != key);

        match serde_json::to_value(v) {
            Ok(value) => {
                self.cfg.constants.insert(key, value);
            }
            // Deferred rather than panicked: the builder chain has nowhere to return an
            // error, and export already reports failures.
            Err(error) => self.cfg.constant_errors.push((key, error.to_string())),
        }
        self
    }

    /// Set the error handling mode for the generated bindings.
    ///
    /// [`ErrorHandlingMode::Result`] and [`ErrorHandlingMode::DataError`] inject a runtime
    /// that rethrows when the rejected value is an `Error` instance — a genuine
    /// JavaScript-level failure rather than a value the command returned — instead of
    /// returning it in the result object. [`ErrorHandlingMode::ResultUnknown`] (or a custom
    /// [`Builder::typed_error_impl`]) is how you opt out of that.
    ///
    /// Note that framework-level Tauri failures (an unknown command, a badly typed
    /// argument, an ACL denial) reject with a free-form string, so a command's declared
    /// error type `E` only describes errors the command itself returned.
    pub fn error_handling(mut self, error_handling: ErrorHandlingMode) -> Self {
        self.cfg.error_handling = error_handling;
        self
    }

    /// Replace the internal implementation of the `typedError` function.
    /// This would allow integrating with Effect or any other result library.
    /// The implementation must return the shape selected by [`ErrorHandlingMode`].
    ///
    /// The built-in runtime rethrows when the rejection is an `Error` instance (a genuine
    /// JavaScript-level failure) rather than returning it in the result object. A custom
    /// implementation is how you opt out of that, alongside
    /// [`ErrorHandlingMode::ResultUnknown`].
    ///
    /// ```rust
    /// use tauri_specta::Builder;
    ///
    /// const TYPED_ERROR_IMPL: &str = r#"async function typedError<T, E>(result: Promise<T>): Promise<{ status: "ok"; data: T } | { status: "error"; error: E }> {
    ///     try {
    ///         return { status: "ok", data: await result };
    ///     } catch (e) {
    ///         if (e instanceof Error) throw e;
    ///         return { status: "error", error: e as any };
    ///     }
    /// }"#;
    ///
    /// Builder::<tauri::Wry>::default()
    ///  .typed_error_impl(TYPED_ERROR_IMPL);
    /// ```
    pub fn typed_error_impl(mut self, runtime: impl Into<Cow<'static, str>>) -> Self {
        self.cfg.typed_error_impl = runtime.into();
        self
    }

    /// Enable semantic frontend type handling for exported bindings.
    ///
    /// This opts into runtime transforms and type remapping for transport-specific
    /// shapes such as bigints or custom semantic types.
    ///
    /// See the [`specta_typescript::semantic`](https://docs.rs/specta-typescript/latest/specta_typescript/semantic/index.html)
    /// docs for configuration details.
    #[cfg(any(feature = "javascript", feature = "typescript"))]
    pub fn semantic_types(mut self, semantic_types: semantic::Configuration) -> Self {
        self.cfg.semantic_types = Some(semantic_types);
        self
    }

    /// Dangerously export BigInt-style types as TypeScript `number`.
    ///
    /// This is dangerous as large numbers may be truncated or lose precision. Refer to the [upstream guidance](https://docs.rs/specta-typescript/latest/specta_typescript/struct.Error.html#bigint-forbidden) for more information.
    #[cfg(any(feature = "javascript", feature = "typescript"))]
    pub fn dangerously_cast_bigints_to_number(mut self) -> Self {
        self.cfg.dangerously_cast_bigints_to_number = true;
        self
    }

    /// Disable phase-aware serde export handling and use unified serde mode.
    ///
    /// This causes export to use `specta_serde::apply` instead of
    /// `specta_serde::apply_phases`.
    pub fn disable_serde_phases(mut self) -> Self {
        self.cfg.disable_serde_phases = true;
        self
    }

    /// Set the casing convention used for generated command and event accessor names.
    ///
    /// By default Tauri Specta renames Rust `snake_case` names to [`Casing::CamelCase`]
    /// (e.g. `hello_world` becomes `commands.helloWorld`). Use this to keep the original
    /// Rust naming or pick another convention.
    ///
    /// This does not affect the underlying Tauri command/event string used to invoke the
    /// command, only the JavaScript accessor name in the generated bindings.
    ///
    /// Command argument names are separate because they are part of Tauri's
    /// runtime IPC contract. To rename arguments, configure the command itself
    /// and `#[tauri::command(rename_all = "...")]` is applied by the generated
    /// bindings. This method never renames arguments.
    ///
    /// ```rust
    /// use tauri_specta::{Builder, Casing};
    ///
    /// let mut builder = Builder::<tauri::Wry>::new().function_casing(Casing::SnakeCase);
    /// ```
    pub fn function_casing(mut self, casing: Casing) -> Self {
        self.cfg.function_casing = casing;
        self
    }

    /// Export typed mock helpers alongside the bindings.
    ///
    /// This adds a `mockCommands` function and a `MockCommandHandlers` type to the
    /// generated bindings, so a frontend test can stub commands without hand-writing
    /// a module that satisfies the bindings' types. Refer to the crate docs for what
    /// the generated helpers do.
    ///
    /// The helper also installs Tauri's event mock, so `events` and `tauriEvents` deliver
    /// under test. That is what `.mocks()` is for on an export with no commands to stub.
    ///
    /// Requires `@tauri-apps/api` v2.7 or newer, which is where `mockIPC` gained
    /// the `shouldMockEvents` option the generated helper relies on.
    ///
    /// The mock helper is only useful to tests, so you usually only want this in a debug
    /// build — the same `#[cfg(debug_assertions)]` that usually guards the export itself.
    ///
    /// This is not supported together with [`Builder::semantic_types`]: where a semantic
    /// rule applies a transform, a handler would not receive or return the type the
    /// bindings declare, so the export fails rather than emit a binding that lies.
    ///
    /// ```rust
    /// use tauri_specta::Builder;
    ///
    /// let builder = Builder::<tauri::Wry>::new().mocks();
    /// ```
    pub fn mocks(mut self) -> Self {
        self.cfg.mocks = true;
        self
    }

    /// The Tauri invoke handler to trigger commands registered with the builder.
    ///
    /// The returned closure captures the commands registered at the moment it is called,
    /// so call it after [`Builder::commands`]. Registering commands afterwards would
    /// leave the returned handler without them; debug builds panic instead of silently
    /// dropping those commands.
    pub fn invoke_handler(&self) -> impl Fn(Invoke<R>) -> bool + Send + Sync + 'static {
        self.handler_taken.store(true, Ordering::Relaxed);
        let commands = self.commands.handler().clone();
        move |invoke| commands(invoke)
    }

    /// The plugin name and why Tauri cannot route with it, if it cannot.
    fn first_invalid_plugin_name(&self) -> Option<(&'static str, &'static str)> {
        self.cfg
            .plugin_name
            .and_then(|plugin| invalid_plugin_name(plugin).map(|reason| (plugin, reason)))
    }

    /// The first event that resolves into Tauri's reserved `tauri://` namespace.
    fn first_reserved_event_name(&self) -> Option<(&'static str, String)> {
        let plugin_name = self.cfg.plugin_name;
        self.cfg.events.keys().find_map(|&event| {
            let resolved = resolve_tauri_event_name(plugin_name, event);
            is_reserved_tauri_event_name(&resolved).then(|| (event, resolved.into_owned()))
        })
    }

    /// The first event whose resolved Tauri name is not one Tauri accepts.
    fn first_invalid_event_name(&self) -> Option<(&'static str, String)> {
        let plugin_name = self.cfg.plugin_name;
        self.cfg.events.keys().find_map(|&event| {
            // A plugin namespace makes resolving allocate, so resolve each name once.
            let resolved = resolve_tauri_event_name(plugin_name, event);
            (!is_valid_tauri_event_name(&resolved)).then(|| (event, resolved.into_owned()))
        })
    }

    /// Mount all of the events in the builder onto a Tauri app.
    ///
    /// This should be called within [`tauri::Builder::setup`](tauri::Builder::setup) like the
    /// example below.
    ///
    /// Each builder mounts only the event types it collected. A different builder may mount
    /// a different Rust type that resolves to the same Tauri event name: Tauri addresses
    /// events by name, so those two types are indistinguishable at the wire. Keep names
    /// unique across an app if that matters to you; `collect_events!` already rejects
    /// duplicate names within one collection.
    ///
    /// Mounting the same event type again in the same namespace is allowed.
    ///
    /// The returned `Result` should be propagated, for example with `?` in the setup closure
    /// below. Ignoring it makes a rejected mount silent: no event from this builder is
    /// registered, and the first `emit` or `listen` on one of them panics with "not found in
    /// registry".
    ///
    /// # Errors
    ///
    /// Returns an error, without registering any event from this builder, when:
    ///
    /// - the builder's plugin name is empty or contains `|`, so Tauri could not route the
    ///   commands it namespaces;
    /// - an event name is registered more than once in one collection, where only one of
    ///   the types could ever be reached;
    /// - an event's resolved name is not one Tauri accepts (alphanumeric characters, `-`,
    ///   `/`, `:` and `_`), which otherwise fails later at `emit` or `listen`;
    /// - an event resolves into Tauri's reserved `tauri://` namespace, where a listener
    ///   would receive one of Tauri's own payloads and fail to deserialize it;
    /// - an event type is already mounted under a different namespace on this app, which
    ///   would make its Rust and generated accessors disagree about the Tauri name.
    ///
    /// Use a distinct Rust event type for each plugin or application namespace.
    ///
    /// # Example
    ///
    /// ```rust,no_run
    /// use tauri_specta::{Builder, collect_events};
    ///
    /// let mut builder = Builder::new().events(collect_events![]);
    ///
    /// tauri::Builder::default()
    ///     .setup(move |app| {
    ///         builder.mount_events(app)?;
    ///
    ///         Ok(())
    ///     })
    ///     .run(tauri::test::mock_context(tauri::test::noop_assets()))
    ///     .expect("error while running tauri application");
    /// ```
    pub fn mount_events(&self, handle: &impl Manager<R>) -> Result<(), MountEventsError> {
        if let Some((plugin, reason)) = self.first_invalid_plugin_name() {
            return Err(MountEventsError::InvalidPluginName { plugin, reason });
        }

        if let Some(duplicate) = self.cfg.duplicate_events.first() {
            return Err(MountEventsError::DuplicateEventName {
                event: duplicate.name,
                first: duplicate.first,
                duplicate: duplicate.duplicate,
            });
        }

        // Tauri only validates the name when the event is first used, where `emit` returns an
        // error and `listen` panics. Check it before touching Tauri state so an invalid
        // config cannot leave a half-mounted registry behind.
        if let Some((event, resolved)) = self.first_invalid_event_name() {
            return Err(MountEventsError::InvalidEventName { event, resolved });
        }

        if let Some((event, resolved)) = self.first_reserved_event_name() {
            return Err(MountEventsError::ReservedEventName { event, resolved });
        }

        let plugin_name = self.cfg.plugin_name;
        let registry = EventRegistry::get_or_manage(handle);
        let mut map = registry.0.write().expect("Failed to lock EventRegistry");

        if let Some((event, mounted_plugin)) =
            self.cfg.events.iter().find_map(|(&name, (tid, _))| {
                let mounted = map.get(tid)?.plugin_name;
                (mounted != plugin_name).then_some((name, mounted))
            })
        {
            return Err(MountEventsError::NamespaceConflict {
                event,
                mounted: resolve_tauri_event_name(mounted_plugin, event).into_owned(),
                requested: resolve_tauri_event_name(plugin_name, event).into_owned(),
            });
        }

        // Event types are keyed by Rust type, so each builder's events are independent
        // entries. A conflicting namespace was rejected above, and the Tauri name is
        // resolved here, so remounting a type simply overwrites the entry.
        for (&name, (tid, _)) in &self.cfg.events {
            map.insert(*tid, EventRegistryMeta::new(plugin_name, name));
        }

        Ok(())
    }

    /// Export the bindings to the filesystem using the provided exporter.
    ///
    /// A single-file layout only rewrites the file when the generated bindings changed, so
    /// an export that produces the same output leaves the file and its timestamp alone and
    /// a watcher on the bindings does not reload the frontend for nothing. A multi-file
    /// layout always rewrites the files it owns.
    ///
    /// # Errors
    ///
    /// Returns an error from `language` when it cannot write the bindings. The export also
    /// fails before `language.export` runs when the builder recorded something the bindings
    /// cannot describe: an invalid plugin name, a duplicate event name, an event name
    /// Tauri cannot use, an event in Tauri's reserved `tauri://` namespace, or a constant
    /// whose value could not be serialized.
    ///
    /// # Example
    /// ```rust,no_run
    /// use tauri_specta::{Builder, collect_commands, collect_events};
    /// use specta_typescript::Typescript;
    ///
    /// let mut builder = Builder::<tauri::Wry>::new()
    ///     .commands(collect_commands![])
    ///     .events(collect_events![]);
    ///
    /// #[cfg(debug_assertions)] // only export on debug builds.
    /// builder
    ///     .export(Typescript::default(), "../src/bindings.ts")
    ///     .expect("Failed to export typescript bindings");
    /// ```
    pub fn export<L: LanguageExt>(
        &self,
        language: L,
        path: impl AsRef<Path>,
    ) -> Result<(), L::Error> {
        if let Some((plugin, reason)) = self.first_invalid_plugin_name() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "plugin name '{plugin}' is not valid because {reason}. Commands generated with it could never be invoked."
                ),
            )
            .into());
        }

        if let Some(duplicate) = self.cfg.duplicate_events.first() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "event '{}' is registered by both '{}' and '{}', so the bindings can't describe it. Give each Rust event type a distinct name with `#[tauri_specta(event_name = ...)]`.",
                    duplicate.name, duplicate.first, duplicate.duplicate
                ),
            )
            .into());
        }

        if let Some((event, resolved)) = self.first_invalid_event_name() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "event '{event}' would export as '{resolved}', which is not a valid Tauri event name. Tauri only accepts alphanumeric characters, '-', '/', ':' and '_', so change the event's `#[tauri_specta(event_name = ...)]` or the plugin name."
                ),
            )
            .into());
        }

        if let Some((event, resolved)) = self.first_reserved_event_name() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "event '{event}' would export as '{resolved}', which is in Tauri's reserved 'tauri://' namespace. Tauri emits its own events there, so a listener would receive another payload. Change the event's `#[tauri_specta(event_name = ...)]`."
                ),
            )
            .into());
        }

        if let Some((name, error)) = self.cfg.constant_errors.first() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("failed to serialize constant '{name}' for the bindings: {error}"),
            )
            .into());
        }

        language.export(&self.cfg, path.as_ref())
    }
}
