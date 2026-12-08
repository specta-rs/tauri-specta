//! Integration tests for mounting typed events.

#![cfg(feature = "derive")]
#![allow(clippy::unwrap_used)]

use std::{
    any::Any,
    io,
    panic::{AssertUnwindSafe, catch_unwind},
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

use serde::Serialize;
use specta::Type;
use tauri::{App, Listener, test::MockRuntime};
use tauri_specta::{Builder, BuilderConfiguration, Event, LanguageExt, collect_events};

/// Accepts every export. Used to prove `Builder::export` rejects a broken builder before
/// handing it to the language, including languages defined outside this crate.
struct NoopExporter;

impl LanguageExt for NoopExporter {
    type Error = io::Error;

    fn export(self, _: &BuilderConfiguration, _: &Path) -> Result<(), Self::Error> {
        Ok(())
    }
}

#[derive(Clone, Serialize, Type, Event)]
struct Shared(u32);

#[derive(Clone, Serialize, Type, Event)]
struct Extra(u32);

/// Tauri serializes the payload itself, so emitting must not require the event to be
/// `Clone`.
#[derive(Serialize, Type, Event)]
struct NotClone(u32);

fn count_deliveries(app: &App<MockRuntime>, name: &'static str) -> Arc<AtomicUsize> {
    let count = Arc::new(AtomicUsize::new(0));
    let listener_count = count.clone();
    app.listen(name, move |_| {
        listener_count.fetch_add(1, Ordering::Relaxed);
    });
    count
}

#[test]
fn emitting_does_not_require_clone() {
    let app = tauri::test::mock_app();
    let delivered = count_deliveries(&app, "not-clone");
    Builder::new()
        .events(collect_events![NotClone])
        .mount_events(&app)
        .expect("the event mounts");

    NotClone(1).emit(&app).unwrap();
    NotClone(2).emit_to(&app, tauri::EventTarget::Any).unwrap();
    NotClone(3).emit_filter(&app, |_| true).unwrap();

    assert_eq!(delivered.load(Ordering::Relaxed), 3);
}

fn panic_message(payload: &(dyn Any + Send)) -> &str {
    if let Some(message) = payload.downcast_ref::<String>() {
        message
    } else {
        payload.downcast_ref::<&str>().copied().unwrap()
    }
}

#[test]
fn mounting_the_same_type_twice_is_allowed() {
    let app = tauri::test::mock_app();
    let builder = Builder::new()
        .plugin_name("one")
        .events(collect_events![Shared]);
    let delivered = count_deliveries(&app, "plugin:one:shared");

    builder
        .mount_events(&app)
        .expect("the first mount succeeds");
    builder
        .mount_events(&app)
        .expect("remounting the same type is allowed");
    Shared(1).emit(&app).unwrap();

    assert_eq!(delivered.load(Ordering::Relaxed), 1);
}

#[test]
fn rejects_a_conflicting_namespace_without_changing_the_registry() {
    let app = tauri::test::mock_app();
    let one = Builder::new()
        .plugin_name("one")
        .events(collect_events![Shared]);
    let two = Builder::new()
        .plugin_name("two")
        .events(collect_events![Shared, Extra]);
    let delivered = count_deliveries(&app, "plugin:one:shared");

    one.mount_events(&app).expect("first namespace mounts");
    Shared(1).emit(&app).unwrap();

    let error = two
        .mount_events(&app)
        .expect_err("the same event type must not mount under two plugins");
    let message = error.to_string();
    assert!(message.contains("plugin:one:shared"), "{message}");
    assert!(message.contains("plugin:two:shared"), "{message}");

    // The registry is still usable and the first namespace still receives the event.
    Shared(2).emit(&app).unwrap();
    assert_eq!(delivered.load(Ordering::Relaxed), 2);

    // Extra sorts before Shared. Even it must not be mounted by the rejected batch.
    let missing = catch_unwind(AssertUnwindSafe(|| Extra(3).emit(&app)))
        .expect_err("the rejected batch must not mount other event types");
    assert!(panic_message(missing.as_ref()).contains("Event extra not found in registry"));

    let extra_delivered = count_deliveries(&app, "plugin:two:extra");
    Builder::new()
        .plugin_name("two")
        .events(collect_events![Extra])
        .mount_events(&app)
        .expect("a non-conflicting builder may still mount");
    Extra(4).emit(&app).unwrap();
    assert_eq!(extra_delivered.load(Ordering::Relaxed), 1);
}

#[test]
fn application_and_plugin_namespaces_also_conflict() {
    let app = tauri::test::mock_app();
    Builder::new()
        .events(collect_events![Shared])
        .mount_events(&app)
        .expect("the application namespace mounts");
    let plugin = Builder::new()
        .plugin_name("sample")
        .events(collect_events![Shared]);

    let error = plugin
        .mount_events(&app)
        .expect_err("an app event must not be remounted as a plugin event");
    let message = error.to_string();
    assert!(message.contains("'shared'"), "{message}");
    assert!(message.contains("plugin:sample:shared"), "{message}");
}

#[derive(Clone, Serialize, Type, Event)]
#[tauri_specta(event_name = "name-collision")]
struct NameCollision(u32);

#[derive(Clone, Serialize, Type, Event)]
#[tauri_specta(event_name = "name-collision")]
struct NameCollisionOther(String);

#[test]
fn different_event_types_may_share_a_name_across_builders() {
    let app = tauri::test::mock_app();

    // Each builder mounts only the types it collected. Tauri addresses events by name, so
    // two Rust types that resolve to the same name are indistinguishable at the wire; that
    // is the application's naming decision, not a mount error.
    Builder::new()
        .events(collect_events![NameCollision])
        .mount_events(&app)
        .expect("the first builder mounts its event");
    Builder::new()
        .events(collect_events![NameCollisionOther])
        .mount_events(&app)
        .expect("a second builder mounts its own event");

    NameCollision(1).emit(&app).unwrap();
    NameCollisionOther(String::new()).emit(&app).unwrap();
}

#[test]
fn the_same_name_may_be_used_in_a_different_namespace() {
    let app = tauri::test::mock_app();
    Builder::new()
        .events(collect_events![NameCollision])
        .mount_events(&app)
        .expect("the application namespace mounts");

    let plugin = Builder::new()
        .plugin_name("sample")
        .events(collect_events![NameCollisionOther]);
    plugin
        .mount_events(&app)
        .expect("a plugin namespace has separate wire names");

    let delivered = count_deliveries(&app, "plugin:sample:name-collision");
    NameCollisionOther(String::new()).emit(&app).unwrap();
    assert_eq!(delivered.load(Ordering::Relaxed), 1);
}

#[test]
fn collecting_the_same_type_twice_is_harmless() {
    // Concatenating event lists can repeat an entry. One Rust type cannot conflict with
    // itself, so this must register once and mount instead of reporting a duplicate.
    let app = tauri::test::mock_app();
    let builder = Builder::new().events(collect_events![Shared, Shared]);
    builder
        .mount_events(&app)
        .expect("a repeated entry is the same registration");

    let delivered = count_deliveries(&app, "shared");
    Shared(1).emit(&app).unwrap();
    assert_eq!(delivered.load(Ordering::Relaxed), 1);
}

#[derive(Clone, Serialize, Type, Event)]
#[tauri_specta(event_name = "duplicate-name")]
struct DuplicateA(u32);

#[derive(Clone, Serialize, Type, Event)]
#[tauri_specta(event_name = "duplicate-name")]
struct DuplicateB(u32);

#[test]
fn rejects_a_duplicate_name_in_one_collection() {
    let app = tauri::test::mock_app();
    // Building the collection no longer panics; the conflict is reported at mount, before
    // the registry is touched.
    let builder = Builder::new().events(collect_events![DuplicateA, DuplicateB]);

    let error = builder
        .mount_events(&app)
        .expect_err("two types cannot share one event name in one collection");
    let message = error.to_string();
    assert!(message.contains("'duplicate-name'"), "{message}");
    assert!(message.contains("DuplicateA"), "{message}");
    assert!(message.contains("DuplicateB"), "{message}");

    // The registry is untouched, so a valid builder still mounts.
    let delivered = count_deliveries(&app, "shared");
    Builder::new()
        .events(collect_events![Shared])
        .mount_events(&app)
        .expect("a valid collection still mounts");
    Shared(1).emit(&app).unwrap();
    assert_eq!(delivered.load(Ordering::Relaxed), 1);
}

#[derive(Clone, Serialize, Type)]
struct InvalidName(u32);

// The derive rejects this name at compile time, but Event is a public trait, so the
// mount-time check must also catch a hand-written implementation.
impl Event for InvalidName {
    const NAME: &'static str = "invalid event name";
}

#[test]
fn export_rejects_a_duplicate_name_in_one_collection() {
    // A custom language proves the check lives in `Builder::export`, not in the built-in
    // JS/TS exporter, so a third-party exporter cannot silently drop an event either.
    let builder = Builder::<MockRuntime>::new().events(collect_events![DuplicateA, DuplicateB]);

    let error = builder
        .export(NoopExporter, "bindings.ts")
        .expect_err("the bindings cannot describe two types with one event name");
    let message = error.to_string();
    assert!(message.contains("'duplicate-name'"), "{message}");
    assert!(message.contains("DuplicateA"), "{message}");
    assert!(message.contains("DuplicateB"), "{message}");
}

#[test]
fn export_rejects_an_event_name_tauri_cannot_use() {
    let builder = Builder::<MockRuntime>::new()
        .plugin_name("not a plugin")
        .events(collect_events![Shared]);

    let error = builder
        .export(NoopExporter, "bindings.ts")
        .expect_err("an unusable event name must not reach the bindings");
    assert!(
        error.to_string().contains("'plugin:not a plugin:shared'"),
        "{error}"
    );
}

#[test]
fn rejects_an_event_name_tauri_cannot_use() {
    let app = tauri::test::mock_app();
    let invalid = Builder::new().events(collect_events![InvalidName]);

    let error = invalid
        .mount_events(&app)
        .expect_err("Tauri rejects a space in an event name");
    let message = error.to_string();
    assert!(message.contains("'invalid event name'"), "{message}");
    assert!(message.contains("alphanumeric"), "{message}");

    // The rejected batch must not leave the registry in a state that blocks other events.
    let delivered = count_deliveries(&app, "shared");
    Builder::new()
        .events(collect_events![Shared])
        .mount_events(&app)
        .expect("a valid builder still mounts");
    Shared(1).emit(&app).unwrap();
    assert_eq!(delivered.load(Ordering::Relaxed), 1);
}

#[test]
fn export_rejects_a_plugin_name_tauri_cannot_route_without_events() {
    // The plugin name only namespaces commands here; with no events to resolve there is
    // nothing else to notice that Tauri splits the invoke string at the first '|'.
    let builder = Builder::<MockRuntime>::new().plugin_name("a|b");

    let error = builder
        .export(NoopExporter, "bindings.ts")
        .expect_err("a plugin name containing '|' cannot namespace a command");
    let message = error.to_string();
    assert!(message.contains("'a|b'"), "{message}");
    assert!(message.contains("plugin:"), "{message}");
}

#[test]
fn mount_rejects_a_plugin_name_tauri_cannot_route_without_events() {
    let app = tauri::test::mock_app();
    let invalid = Builder::new().plugin_name("a|b");

    let error = invalid
        .mount_events(&app)
        .expect_err("a plugin name containing '|' cannot namespace a command");
    assert!(error.to_string().contains("'a|b'"), "{error}");
}

#[test]
fn export_rejects_an_empty_plugin_name() {
    let builder = Builder::<MockRuntime>::new().plugin_name("");

    let error = builder
        .export(NoopExporter, "bindings.ts")
        .expect_err("an empty plugin name leaves no plugin to route to");
    assert!(error.to_string().contains("empty"), "{error}");
}

#[derive(Clone, Serialize, Type, Event)]
#[tauri_specta(event_name = "tauri://resize")]
struct ReservedName(u32);

#[test]
fn rejects_a_user_event_in_tauris_reserved_namespace() {
    let app = tauri::test::mock_app();
    let reserved = Builder::new().events(collect_events![ReservedName]);

    let error = reserved
        .mount_events(&app)
        .expect_err("a user event must not shadow Tauri's built-in tauri:// events");
    let message = error.to_string();
    assert!(message.contains("'tauri://resize'"), "{message}");
    assert!(message.contains("reserved"), "{message}");
}

#[test]
fn export_rejects_a_user_event_in_tauris_reserved_namespace() {
    let builder = Builder::<MockRuntime>::new().events(collect_events![ReservedName]);

    let error = builder
        .export(NoopExporter, "bindings.ts")
        .expect_err("Tauri's built-in events already own the tauri:// namespace");
    assert!(error.to_string().contains("'tauri://resize'"), "{error}");
}

#[test]
fn rejects_a_plugin_name_tauri_cannot_use() {
    let app = tauri::test::mock_app();
    let invalid = Builder::new()
        .plugin_name("not a plugin")
        .events(collect_events![Shared]);

    let error = invalid
        .mount_events(&app)
        .expect_err("Tauri rejects a space in the plugin-prefixed event name");
    assert!(
        error.to_string().contains("'plugin:not a plugin:shared'"),
        "{error}"
    );
}

#[test]
fn remounting_after_an_emit_keeps_delivering() {
    let app = tauri::test::mock_app();
    let builder = Builder::new()
        .plugin_name("bench")
        .events(collect_events![Shared]);
    let delivered = count_deliveries(&app, "plugin:bench:shared");

    builder
        .mount_events(&app)
        .expect("the first mount succeeds");
    Shared(1).emit(&app).unwrap();

    // The entry is replaced on remount; delivery must keep working under the same name.
    builder.mount_events(&app).expect("remounting succeeds");
    Shared(2).emit(&app).unwrap();

    assert_eq!(delivered.load(Ordering::Relaxed), 2);
}
