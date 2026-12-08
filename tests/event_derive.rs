//! Integration tests for the event derive.

#![cfg(feature = "derive")]
// The raw-identifier fixtures are intentionally lower case and their fields are only
// read through `Event::NAME`.
#![allow(dead_code, non_camel_case_types)]

use std::marker::PhantomData;

use specta::Type;
use tauri_specta::{Builder, Event, collect_events};

#[derive(Type, Event)]
struct GenericEvent<T>(T);

// A raw identifier is still the type's real name: `r#type` names `type`, so the
// derived event name must not contain the `r#` escape.
#[derive(Type, Event)]
struct r#type(String);

#[derive(Type, Event)]
enum r#enum {
    Value,
}

// Tauri allows non-ASCII letters and the punctuation below, so the derive must not
// be stricter than the runtime it feeds.
#[derive(Type, Event)]
#[tauri_specta(event_name = "héllo/wörld:ok-name_1")]
struct TauriValidEvent(String);

#[derive(Clone)]
struct Marker;

#[derive(Type, Event)]
struct MarkerEvent<T = Marker>
where
    T: Clone,
{
    #[specta(skip)]
    marker: PhantomData<T>,
}

#[test]
fn raw_identifiers_use_the_unrawed_name() {
    assert_eq!(<r#type as Event>::NAME, "type");
    assert_eq!(<r#enum as Event>::NAME, "enum");
}

#[test]
fn tauri_valid_event_names_are_accepted() {
    assert_eq!(TauriValidEvent::NAME, "héllo/wörld:ok-name_1");
}

#[derive(Clone, serde::Serialize, Type, Event)]
struct GatedAlways(u32);

#[derive(Clone, serde::Serialize, Type, Event)]
struct GatedNever(u32);

/// Each entry's attributes must reach `register_event`, so the collection only contains
/// the events compiled for this platform.
#[test]
fn attributes_gate_collected_events() {
    use std::panic::{AssertUnwindSafe, catch_unwind};

    let app = tauri::test::mock_app();
    Builder::new()
        .events(collect_events![
            #[cfg(all())]
            GatedAlways,
            #[cfg(any())]
            GatedNever,
        ])
        .mount_events(&app)
        .expect("only the live entry is collected");

    GatedAlways(1)
        .emit(&app)
        .expect("the live event is mounted");
    let missing = catch_unwind(AssertUnwindSafe(|| GatedNever(1).emit(&app)))
        .expect_err("the gated event must not be mounted");
    let message = missing
        .downcast_ref::<String>()
        .map(String::as_str)
        .or_else(|| missing.downcast_ref::<&str>().copied())
        .expect("panic payload is a string");
    assert!(
        message.contains("Event gated-never not found in registry"),
        "{message}"
    );
}

#[test]
fn generic_event_derives_without_explicit_bounds() {
    let _ =
        Builder::<tauri::test::MockRuntime>::new().events(collect_events![GenericEvent<String>]);
    assert_eq!(GenericEvent::<String>::NAME, "generic-event");
}

#[test]
fn skipped_event_parameter_does_not_require_type() {
    assert_eq!(MarkerEvent::<Marker>::NAME, "marker-event");
    let _ = collect_events![MarkerEvent];
}
