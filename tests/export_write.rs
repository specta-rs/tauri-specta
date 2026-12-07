//! The export only rewrites bindings that actually changed.
#![cfg(all(feature = "typescript", feature = "derive"))]
#![allow(missing_docs, clippy::unwrap_used)]

use std::{
    fs,
    path::{Path, PathBuf},
};

use specta_typescript::Typescript;
use tauri::test::MockRuntime;
use tauri_specta::{Builder, collect_commands};

#[tauri::command]
fn hello(my_name: String) -> String {
    my_name
}

#[tauri::command]
fn goodbye(my_name: String) -> String {
    my_name
}

fn temp_path(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "tauri_specta_export_write_{}_{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir.join(name)
}

fn set_readonly(path: &Path, readonly: bool) {
    let mut permissions = fs::metadata(path).unwrap().permissions();
    permissions.set_readonly(readonly);
    fs::set_permissions(path, permissions).unwrap();
}

#[test]
fn an_unchanged_export_leaves_the_file_alone() {
    let path = temp_path("unchanged.ts");
    let builder = Builder::<MockRuntime>::new().commands(collect_commands![hello]);

    builder.export(Typescript::default(), &path).unwrap();
    let first = fs::read(&path).unwrap();

    // Denying writes makes a rewrite fail, so a successful second export proves the file
    // was left untouched - which is what keeps a watcher on the bindings from reloading.
    set_readonly(&path, true);
    builder.export(Typescript::default(), &path).unwrap();
    assert_eq!(first, fs::read(&path).unwrap());

    // Different bindings do have to be written.
    set_readonly(&path, false);
    Builder::<MockRuntime>::new()
        .commands(collect_commands![goodbye])
        .export(Typescript::default(), &path)
        .unwrap();
    assert_ne!(first, fs::read(&path).unwrap());
}

#[test]
fn an_export_creates_a_missing_parent_directory() {
    let path = temp_path("nested/deeper/bindings.ts");
    let _ = fs::remove_dir_all(path.parent().unwrap());

    Builder::<MockRuntime>::new()
        .commands(collect_commands![hello])
        .export(Typescript::default(), &path)
        .unwrap();

    assert!(fs::read_to_string(&path).unwrap().contains("hello"));
}
