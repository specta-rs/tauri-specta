//! Regression coverage for the hygiene of `collect_commands!`.

use specta::Types;
use tauri::test::MockRuntime;
use tauri_specta::{Commands, collect_commands};

#[tauri::command]
fn export() {}

#[tauri::command]
fn types(first: String) -> String {
    first
}

#[tauri::command]
fn collected(first: String, second: String) -> String {
    first + &second
}

#[test]
fn collector_does_not_shadow_command_names() {
    let commands: Commands<MockRuntime> = collect_commands![export, types, collected];
    let metadata = (commands.1)(&mut Types::default());
    let signatures: Vec<_> = metadata
        .commands
        .iter()
        .map(|command| (command.name.as_ref(), command.args.len()))
        .collect();

    assert_eq!(signatures, [("export", 0), ("types", 1), ("collected", 2)]);
}

#[tauri::command]
fn always() -> &'static str {
    "always"
}

// Only named inside a `cfg(any())` entry, so it is never compiled into the collector.
#[allow(dead_code)]
#[tauri::command]
fn never() -> &'static str {
    "never"
}

/// `collect_commands!` has to apply an entry's attributes to the metadata call as well as
/// the Tauri handler. If it only did the handler, a platform-gated command could still
/// appear in the bindings, or the metadata could be collected without its handler.
#[test]
fn attributes_gate_the_metadata_and_the_invoke_handler() {
    let commands: Commands<MockRuntime> = collect_commands![
        #[cfg(all())]
        always,
        #[cfg(any())]
        never,
    ];
    let metadata = (commands.1)(&mut Types::default());
    let names: Vec<_> = metadata
        .commands
        .iter()
        .map(|command| command.name.as_ref())
        .collect();
    assert_eq!(names, ["always"]);

    let app = tauri::test::mock_builder()
        .invoke_handler(
            tauri_specta::Builder::<MockRuntime>::new()
                .commands(commands)
                .invoke_handler(),
        )
        .build(tauri::test::mock_context(tauri::test::noop_assets()))
        .expect("failed to build the mock app");
    let webview = tauri::WebviewWindowBuilder::new(&app, "main", Default::default())
        .build()
        .expect("failed to build the view");

    let invoke = |cmd: &str| {
        tauri::test::get_ipc_response(
            &webview,
            tauri::webview::InvokeRequest {
                cmd: cmd.into(),
                callback: tauri::ipc::CallbackFn(0),
                error: tauri::ipc::CallbackFn(1),
                url: if cfg!(any(windows, target_os = "android")) {
                    "http://tauri.localhost"
                } else {
                    "tauri://localhost"
                }
                .parse()
                .expect("failed to parse the webview URL"),
                body: tauri::ipc::InvokeBody::default(),
                headers: Default::default(),
                invoke_key: tauri::test::INVOKE_KEY.to_string(),
            },
        )
    };

    assert_eq!(
        invoke("always")
            .expect("the live command is registered")
            .deserialize::<String>()
            .expect("the live command returns a string"),
        "always"
    );
    assert!(
        invoke("never").is_err(),
        "the gated command must not be registered"
    );
}
