//! Integration tests for replacing a builder's commands or events.

#![cfg(feature = "derive")]
#![allow(dead_code, clippy::unwrap_used)]

use std::{any::TypeId, collections::BTreeSet, io, path::Path};

use serde::Serialize;
use specta::{Type, Types};
use tauri::test::MockRuntime;
use tauri_specta::{
    Builder, BuilderConfiguration, Event, LanguageExt, collect_commands, collect_events,
};

#[derive(Serialize, Type)]
struct SharedPayload(String);

#[derive(Serialize, Type)]
struct OldCommandPayload(OldCommandField, SharedPayload, ExplicitType);

#[derive(Serialize, Type)]
struct OldCommandField(String);

#[derive(Serialize, Type)]
struct ExplicitType(String);

#[tauri::command]
fn old_command() -> OldCommandPayload {
    OldCommandPayload(
        OldCommandField(String::new()),
        SharedPayload(String::new()),
        ExplicitType(String::new()),
    )
}

#[tauri::command]
fn current_command() -> SharedPayload {
    SharedPayload(String::new())
}

#[derive(Type, Event)]
struct CurrentEvent(SharedPayload);

#[derive(Type, Event)]
struct OldEvent(OldEventField);

#[derive(Type)]
struct OldEventField(String);

#[derive(Type, Event)]
struct ExtraMergedEvent(bool);

/// Resolves to `CurrentEvent`'s name to exercise a conflicting merge.
#[derive(Type, Event)]
#[tauri_specta(event_name = "current-event")]
struct MergedEvent(bool);

/// Both resolve to `CurrentEvent`'s name, so a merge of the two is internally a duplicate.
#[derive(Type, Event)]
#[tauri_specta(event_name = "current-event")]
struct MergedDuplicateA(bool);

#[derive(Type, Event)]
#[tauri_specta(event_name = "current-event")]
struct MergedDuplicateB(bool);

#[derive(Type, Event)]
struct ExtraEvent(bool);

struct Inspect<F>(F);

impl<F: FnOnce(&BuilderConfiguration)> LanguageExt for Inspect<F> {
    type Error = io::Error;

    fn export(self, cfg: &BuilderConfiguration, _: &Path) -> Result<(), Self::Error> {
        (self.0)(cfg);
        Ok(())
    }
}

fn names(cfg: &BuilderConfiguration) -> BTreeSet<&str> {
    cfg.types
        .iter_unsorted()
        .filter(|ty| ty.module_path == module_path!())
        .map(|ty| ty.name.as_ref())
        .collect()
}

#[derive(Debug)]
struct Unserializable;

impl Serialize for Unserializable {
    fn serialize<S: serde::Serializer>(&self, _: S) -> Result<S::Ok, S::Error> {
        Err(<S::Error as serde::ser::Error>::custom(
            "value cannot be serialized",
        ))
    }
}

#[test]
fn replacing_commands_drops_only_the_old_command_types() {
    let mut explicit = Types::default().register::<SharedPayload>();
    explicit.for_each_named_mut(|ty| {
        if ty.name == "SharedPayload" {
            ty.name = "ExplicitSharedPayload".into();
        }
    });

    let original = Builder::<MockRuntime>::new()
        .commands(collect_commands![old_command])
        .types(&explicit)
        .events(collect_events![CurrentEvent])
        .typ::<ExplicitType>();
    let replaced = original
        .clone()
        .commands(collect_commands![current_command]);

    original
        .export(
            Inspect(|cfg: &BuilderConfiguration| {
                assert_eq!(cfg.commands[0].name, "old_command");
                assert!(names(cfg).contains("OldCommandPayload"));
                assert!(names(cfg).contains("SharedPayload"));
            }),
            "",
        )
        .unwrap();

    replaced
        .export(
            Inspect(|cfg: &BuilderConfiguration| {
                assert_eq!(cfg.commands[0].name, "current_command");
                assert!(cfg.events.contains_key(CurrentEvent::NAME));
                assert_eq!(cfg.types.roots().len(), 2);
                assert_eq!(
                    names(cfg),
                    BTreeSet::from(["CurrentEvent", "ExplicitSharedPayload", "ExplicitType"])
                );
            }),
            "",
        )
        .unwrap();
}

#[test]
fn replacing_a_constant_clears_its_earlier_serialization_error() {
    // The second call sets the same key successfully, so the failure of the first value
    // no longer describes anything in the builder and must not fail export.
    let builder = Builder::<MockRuntime>::new()
        .constant("VALUE", Unserializable)
        .constant("VALUE", 1);

    builder
        .export(
            Inspect(|cfg: &BuilderConfiguration| {
                assert_eq!(cfg.constants["VALUE"].as_i64(), Some(1));
            }),
            "",
        )
        .unwrap();
}

#[test]
fn replacing_events_keeps_commands_and_honors_event_merge() {
    let builder = Builder::<MockRuntime>::new()
        .events(collect_events![OldEvent])
        .commands(collect_commands![current_command])
        .events(collect_events![CurrentEvent, ExtraEvent].merge(collect_events![ExtraMergedEvent]));

    builder
        .export(
            Inspect(|cfg: &BuilderConfiguration| {
                assert_eq!(cfg.commands[0].name, "current_command");
                assert_eq!(cfg.events.len(), 3);
                assert_eq!(
                    cfg.events[CurrentEvent::NAME].0,
                    TypeId::of::<CurrentEvent>()
                );
                assert_eq!(
                    cfg.events[ExtraMergedEvent::NAME].0,
                    TypeId::of::<ExtraMergedEvent>()
                );
                assert_eq!(
                    names(cfg),
                    BTreeSet::from([
                        "CurrentEvent",
                        "ExtraEvent",
                        "ExtraMergedEvent",
                        "SharedPayload"
                    ])
                );
            }),
            "",
        )
        .unwrap();
}

#[test]
fn merging_the_same_event_twice_is_idempotent() {
    let builder = Builder::<MockRuntime>::new()
        .events(collect_events![CurrentEvent].merge(collect_events![CurrentEvent]));

    builder
        .export(
            Inspect(|cfg: &BuilderConfiguration| {
                assert_eq!(cfg.events.len(), 1);
                assert_eq!(
                    cfg.events[CurrentEvent::NAME].0,
                    TypeId::of::<CurrentEvent>()
                );
            }),
            "",
        )
        .unwrap();
}

#[test]
fn merging_a_conflicting_name_keeps_the_first_type_and_records_a_duplicate() {
    // Collecting and merging follow one rule: the earlier registration wins and the
    // conflict is reported at export/mount instead of silently changing the wire type.
    let builder = Builder::<MockRuntime>::new()
        .events(collect_events![CurrentEvent].merge(collect_events![MergedEvent]));

    let error = builder
        .export(Inspect(|_: &BuilderConfiguration| {}), "")
        .expect_err("two types cannot share one event name after a merge");
    let message = error.to_string();
    assert!(message.contains("'current-event'"), "{message}");
    assert!(message.contains("CurrentEvent"), "{message}");
    assert!(message.contains("MergedEvent"), "{message}");
}

#[test]
fn merging_does_not_report_a_duplicate_pair_from_the_merged_in_collection() {
    // `MergedDuplicateA` and `MergedDuplicateB` conflict with each other in their own
    // collection, but neither wins the merged name: `CurrentEvent` was already registered.
    // The reported pair must name the type that actually kept the name.
    let builder = Builder::<MockRuntime>::new().events(
        collect_events![CurrentEvent].merge(collect_events![MergedDuplicateA, MergedDuplicateB]),
    );

    let error = builder
        .export(Inspect(|_: &BuilderConfiguration| {}), "")
        .expect_err("the merged-in duplicate is still a conflict");
    let message = error.to_string();
    assert!(message.contains("'current-event'"), "{message}");
    assert!(message.contains("CurrentEvent"), "{message}");
    assert!(message.contains("MergedDuplicateA"), "{message}");
}
