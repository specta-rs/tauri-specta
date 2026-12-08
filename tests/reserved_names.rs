//! Regression coverage for names the generated runtime declares.
//!
//! The TypeScript runtime declares `EventEmit`/`EventEmitTo`; the JSDoc runtime
//! does not, so the reserved-name check has to stay emitter-aware.
//!
//! https://github.com/specta-rs/tauri-specta/issues/187

#![cfg(all(feature = "typescript", feature = "derive"))]
#![allow(missing_docs, clippy::unwrap_used)]

use std::fs;

use serde::{Deserialize, Serialize};
use specta::Type;
use specta_typescript::{JSDoc, Typescript};
use tauri::test::MockRuntime;
use tauri_specta::{Builder, LanguageExt};

#[derive(Debug, Clone, Serialize, Deserialize, Type)]
struct EventEmit {
    value: String,
}

#[allow(non_camel_case_types)]
#[derive(Debug, Clone, Serialize, Deserialize, Type)]
struct __TAURI_MAP_CHANNEL {
    value: String,
}

/// The renderer emits `Record<string, never>` for an empty struct, so a user type named
/// `Record` would shadow the utility type the bindings rely on.
#[derive(Debug, Clone, Serialize, Deserialize, Type)]
struct Record {}

/// An untagged enum's fallback is rendered with `Exclude<string, ...>`.
#[derive(Debug, Clone, Serialize, Deserialize, Type)]
struct Exclude {}

fn export<L: LanguageExt>(
    builder: &Builder<MockRuntime>,
    language: L,
    file_name: &str,
) -> Result<(), String> {
    let dir = std::env::temp_dir().join(format!(
        "tauri_specta_reserved_names_{}_{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    fs::create_dir_all(&dir).unwrap();
    builder
        .export(language, dir.join(file_name))
        .map_err(|err| err.to_string())
}

#[test]
fn jsdoc_allows_types_named_after_typescript_only_runtime_helpers() {
    let builder = Builder::<MockRuntime>::new().typ::<EventEmit>();
    export(&builder, JSDoc::default(), "bindings.js")
        .expect("the JSDoc runtime has no `EventEmit` typedef for this name to collide with");
}

#[test]
fn types_named_after_the_channel_helper_are_rejected() {
    let builder = Builder::<MockRuntime>::new().typ::<__TAURI_MAP_CHANNEL>();
    let err = export(&builder, Typescript::default(), "bindings.ts")
        .expect_err("the runtime declares `__TAURI_MAP_CHANNEL`");
    assert!(err.contains("must be renamed"), "unexpected error: {err}");
}

#[test]
fn types_named_after_typescript_utility_types_are_rejected() {
    for (name, builder) in [
        ("Record", Builder::<MockRuntime>::new().typ::<Record>()),
        ("Exclude", Builder::<MockRuntime>::new().typ::<Exclude>()),
    ] {
        let err = export(&builder, Typescript::default(), "bindings.ts")
            .expect_err("a type shadowing a utility type the renderer emits must be rejected");
        assert!(
            err.contains(&format!("User defined type '{name}'")) && err.contains("must be renamed"),
            "unexpected error for {name}: {err}"
        );
    }
}

#[test]
fn jsdoc_rejects_types_named_after_typescript_utility_types() {
    let err = export(
        &Builder::<MockRuntime>::new().typ::<Record>(),
        JSDoc::default(),
        "bindings.js",
    )
    .expect_err("the JSDoc types also use `Record<string, never>`");
    assert!(err.contains("must be renamed"), "unexpected error: {err}");
}

#[test]
fn typescript_rejects_types_named_after_its_runtime_helpers() {
    let builder = Builder::<MockRuntime>::new().typ::<EventEmit>();
    let err = export(&builder, Typescript::default(), "bindings.ts")
        .expect_err("the TypeScript runtime declares `EventEmit`");
    assert!(err.contains("must be renamed"), "unexpected error: {err}");
}
