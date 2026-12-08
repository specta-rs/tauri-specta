//! Regression coverage for the hygiene of `collect_commands!`.

use specta::Types;
use tauri::test::MockRuntime;
use tauri_specta::{Commands, collect_commands, internal};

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

/// Tauri's handler has no argument limit, so the collector must accept the same
/// wide signatures. Sixteen is the conventional serde/std tuple bound.
#[tauri::command]
#[allow(clippy::too_many_arguments)]
fn sixteen_args(
    a: u32,
    b: u32,
    c: u32,
    d: u32,
    e: u32,
    f: u32,
    g: u32,
    h: u32,
    i: u32,
    j: u32,
    k: u32,
    l: u32,
    m: u32,
    n: u32,
    o: u32,
    p: u32,
) -> u32 {
    a + b + c + d + e + f + g + h + i + j + k + l + m + n + o + p
}

#[test]
fn collects_a_sixteen_argument_command() {
    let commands: Commands<MockRuntime> = collect_commands![sixteen_args];
    let metadata = internal::collect(&commands, &mut Types::default());
    let command = &metadata[0];

    assert_eq!(
        command
            .args
            .iter()
            .map(|arg| arg.name.as_ref())
            .collect::<Vec<_>>(),
        [
            "a", "b", "c", "d", "e", "f", "g", "h", "i", "j", "k", "l", "m", "n", "o", "p"
        ]
    );
}

#[test]
fn collector_does_not_shadow_command_names() {
    let commands: Commands<MockRuntime> = collect_commands![export, types, collected];
    let metadata = internal::collect(&commands, &mut Types::default());
    let signatures: Vec<_> = metadata
        .iter()
        .map(|command| (command.name.as_ref(), command.args.len()))
        .collect();

    assert_eq!(signatures, [("export", 0), ("types", 1), ("collected", 2)]);
}

/// The handler returned by `invoke_handler` captures the commands registered at that
/// point, so registering commands afterwards would leave it silently empty. That is
/// rejected in debug builds.
#[cfg(debug_assertions)]
#[test]
#[should_panic(expected = "called after Builder::invoke_handler")]
fn registering_commands_after_invoke_handler_is_rejected() {
    let builder = tauri_specta::Builder::<MockRuntime>::new();
    let _handler = builder.invoke_handler();
    let _ = builder.commands(collect_commands![export]);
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
    let metadata = internal::collect(&commands, &mut Types::default());
    let names: Vec<_> = metadata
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
