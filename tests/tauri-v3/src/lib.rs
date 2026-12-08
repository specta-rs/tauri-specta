//! Consumer tests for the published Tauri v3 prerelease, without the workspace's v2 override.

#[cfg(test)]
#[path = "../../support/semantic_channels.rs"]
mod semantic_channels;

#[cfg(test)]
#[path = "../../support/version_parity.rs"]
mod version_parity;

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use specta_typescript::{JSDoc, Typescript};
    use tauri::test::MockRuntime;
    use tauri_specta::{Builder, Event, collect_commands};

    use super::version_parity::{self, Progress, builder};

    fn app(builder: &Builder<MockRuntime>) -> tauri::App<MockRuntime> {
        let app = tauri::test::mock_builder()
            .manage(7_u32)
            .invoke_handler(builder.invoke_handler())
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .unwrap();
        builder.mount_events(&app).unwrap();
        app
    }

    fn invoke(
        webview: &tauri::WebviewWindow<MockRuntime>,
        command: &str,
        body: serde_json::Value,
    ) -> Result<serde_json::Value, serde_json::Value> {
        tauri::test::get_ipc_response(
            webview,
            tauri::webview::InvokeRequest {
                cmd: command.into(),
                callback: tauri::ipc::CallbackFn(0),
                error: tauri::ipc::CallbackFn(1),
                // V3's mock runtime uses this origin on every platform.
                url: "tauri://localhost".parse().unwrap(),
                body: tauri::ipc::InvokeBody::Json(body),
                headers: Default::default(),
                invoke_key: tauri::test::INVOKE_KEY.into(),
            },
        )
        .map(|body| body.deserialize().unwrap())
    }

    #[test]
    fn dispatches_renamed_async_and_failing_commands() {
        let app = app(&builder());
        let webview = tauri::WebviewWindowBuilder::new(&app, "main", Default::default())
            .build()
            .unwrap();

        assert_eq!(
            invoke(&webview, "greet-v3", serde_json::json!({ "name": "Tauri" })),
            Ok(serde_json::json!("Hello, Tauri: 7"))
        );
        assert_eq!(
            invoke(&webview, "double", serde_json::json!({ "value": 21 })),
            Ok(serde_json::json!(42))
        );
        assert_eq!(
            invoke(&webview, "fail", serde_json::json!({})),
            Err(serde_json::json!("failed"))
        );
        assert_eq!(
            invoke(&webview, "handle", serde_json::json!({})),
            Ok(serde_json::Value::Null)
        );
        assert!(invoke(&webview, "greet", serde_json::json!({ "name": "Tauri" })).is_err());
    }

    #[test]
    fn mounts_listens_emits_and_unlistens_to_typed_events() {
        let app = app(&builder());
        let values = Arc::new(Mutex::new(Vec::new()));
        let received = values.clone();
        let id = Progress::listen(&app, move |event| {
            received.lock().unwrap().push(event.payload.completed);
        });
        Progress { completed: 42 }.emit(&app).unwrap();
        tauri::Listener::unlisten(&app, id);
        Progress { completed: 99 }.emit(&app).unwrap();
        assert_eq!(*values.lock().unwrap(), [42]);

        let received = values.clone();
        Progress::once(&app, move |event| {
            received.lock().unwrap().push(event.payload.completed);
        });
        Progress { completed: 1 }.emit(&app).unwrap();
        Progress { completed: 2 }.emit(&app).unwrap();
        assert_eq!(*values.lock().unwrap(), [42, 1]);
    }

    #[test]
    fn accepts_the_default_type_erased_runtime() {
        let builder = Builder::<tauri::DynRuntime>::new().commands(collect_commands![
            version_parity::greet,
            version_parity::handle::<tauri::DynRuntime>
        ]);
        // No concrete webview runtime is needed to collect commands or attach a handler.
        let _ = tauri::Builder::default().invoke_handler(builder.invoke_handler());
    }

    #[test]
    fn exports_bindings_for_frontend_checks() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("target/bindings");
        version_parity::export(&dir);
    }

    #[tauri::command]
    fn raw_request(request: tauri::ipc::Request<'_>) -> tauri::ipc::Response {
        let _ = request;
        tauri::ipc::Response::new(Vec::<u8>::new())
    }

    #[tauri::command]
    fn channel_arg(channel: tauri::ipc::Channel<u32>) {
        let _ = channel;
    }

    /// Tauri's derives register stand-ins for its IPC types, and v3 gives them opaque
    /// bodies no exporter can render. Their definitions must never reach the bindings:
    /// `Channel<T>` comes from the reference's generic arguments, while `Request` and
    /// `Response` render as `InvokeArgs` and `unknown`.
    ///
    /// This passes against the pinned prerelease, which still gives the stand-ins
    /// renderable bodies; it becomes a regression test once that pin is bumped to a v3
    /// build with the opaque definitions.
    #[test]
    fn opaque_ipc_standins_are_hidden() {
        let dir =
            std::env::temp_dir().join(format!("tauri-specta-v3-standins-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let builder =
            Builder::<MockRuntime>::new().commands(collect_commands![raw_request, channel_arg]);
        builder
            .export(Typescript::default(), dir.join("bindings.ts"))
            .unwrap();
        builder
            .export(JSDoc::default(), dir.join("bindings.js"))
            .unwrap();

        for file in ["bindings.ts", "bindings.js"] {
            let bindings = std::fs::read_to_string(dir.join(file)).unwrap();
            assert!(bindings.contains("Channel<number>"), "{file}: {bindings}");
            assert!(!bindings.contains("TAURI_CHANNEL"), "{file}: {bindings}");
            assert!(!bindings.contains("TAURI_REQUEST"), "{file}: {bindings}");
            assert!(!bindings.contains("TAURI_RESPONSE"), "{file}: {bindings}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
