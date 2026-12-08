use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet},
    path::Path,
    sync::OnceLock,
};

use heck::ToLowerCamelCase;
use specta::{
    Format, Type, Types,
    datatype::{
        DataType, Deprecated, Fields, NamedDataType, NamedReferenceType, Primitive, Reference,
    },
};
use specta_serde::Phase;
use specta_typescript::{Error, Exporter, FrameworkExporter, Layout, semantic};

use crate::name::{resolve_tauri_command_name, resolve_tauri_event_name};
use crate::{BuilderConfiguration, ErrorHandlingMode, LanguageExt};

impl LanguageExt for specta_typescript::Typescript {
    type Error = Error;

    fn export(self, cfg: &BuilderConfiguration, path: &Path) -> Result<(), Self::Error> {
        export_bindings(Exporter::from(self), cfg, path, false)
    }
}

impl LanguageExt for specta_typescript::JSDoc {
    type Error = Error;

    fn export(self, cfg: &BuilderConfiguration, path: &Path) -> Result<(), Self::Error> {
        export_bindings(Exporter::from(self), cfg, path, true)
    }
}

fn export_bindings(
    language: Exporter,
    cfg: &BuilderConfiguration,
    path: &Path,
    jsdoc: bool,
) -> Result<(), Error> {
    let format = SpectaFormat::new(cfg);

    // The runtime closure must be `'static`, so it owns a copy of the configuration.
    // `runtime` reads `cfg.types` only to re-derive the semantic runtime types, and only
    // when semantic types are configured, so the type graph - the bulk of the
    // configuration - is cloned only for that case.
    let owned = if cfg.semantic_types.is_some() {
        cfg.clone()
    } else {
        cfg.clone_without_types()
    };

    let exporter = language
        .framework_prelude(FRAMEWORK_HEADER)
        .framework_runtime(move |exporter| {
            runtime(
                exporter,
                &owned,
                jsdoc,
                typed_error_impl(&owned, jsdoc),
                if jsdoc { "" } else { TYPED_ERROR_ASSERTION_TS },
                if jsdoc {
                    MAKE_EVENT_IMPL_JS
                } else {
                    MAKE_EVENT_IMPL_TS
                },
            )
        });

    write_bindings(exporter, &cfg.types, format, path)
}

/// The typed-error helper the generated runtime re-exports for the configured mode.
fn typed_error_impl(cfg: &BuilderConfiguration, jsdoc: bool) -> &str {
    if !cfg.typed_error_impl.is_empty() {
        return &cfg.typed_error_impl;
    }

    match (jsdoc, cfg.error_handling) {
        (true, ErrorHandlingMode::DataError) => DATA_ERROR_IMPL_JS,
        (true, ErrorHandlingMode::ResultUnknown) => TYPED_ERROR_UNKNOWN_IMPL_JS,
        (true, ErrorHandlingMode::Throw | ErrorHandlingMode::Result) => TYPED_ERROR_IMPL_JS,
        (false, ErrorHandlingMode::DataError) => DATA_ERROR_IMPL_TS,
        (false, ErrorHandlingMode::ResultUnknown) => TYPED_ERROR_UNKNOWN_IMPL_TS,
        (false, ErrorHandlingMode::Throw | ErrorHandlingMode::Result) => TYPED_ERROR_IMPL_TS,
    }
}

/// Render the bindings and write them to `path`.
///
/// A single-file layout is rendered into a string first and only written when the file
/// does not already hold that exact content, so an unchanged export leaves the file - and
/// its mtime - alone. A multi-file layout is still written by the exporter itself, which
/// also prunes the files it did not produce.
fn write_bindings(
    exporter: Exporter,
    types: &Types,
    format: SpectaFormat,
    path: &Path,
) -> Result<(), Error> {
    if exporter.layout == Layout::Files {
        return exporter.export_to(path, types, format);
    }

    let rendered = exporter.export(types, format)?;
    if file_matches(path, rendered.as_bytes()) {
        return Ok(());
    }

    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)
            .map_err(|source| io_error("create directory", parent, source))?;
    }

    std::fs::write(path, rendered).map_err(|source| io_error("write file", path, source))
}

/// Whether `path` already holds exactly `contents`.
///
/// The file is compared in place rather than read into a copy: a length mismatch or the
/// first differing chunk decides almost every rewrite, and an unchanged file is cheaper to
/// read than to truncate and write again.
fn file_matches(path: &Path, contents: &[u8]) -> bool {
    use std::io::Read;

    let Ok(mut file) = std::fs::File::open(path) else {
        return false;
    };
    if file.metadata().map(|meta| meta.len()).ok() != Some(contents.len() as u64) {
        return false;
    }

    let mut buffer = [0; 4 * 1024];
    let mut read = 0;
    while read < contents.len() {
        let Ok(count) = file.read(&mut buffer) else {
            return false;
        };
        // A file that grew between the length check and this read is not the same file
        // any more, and must not be mistaken for one that matches.
        if count == 0
            || read + count > contents.len()
            || buffer[..count] != contents[read..read + count]
        {
            return false;
        }
        read += count;
    }

    true
}

/// Report a filesystem failure with the path and the operation that failed.
///
/// `specta_typescript::Error` has no public constructor for its own IO variants, so the
/// message reuses the wording of its `From<io::Error>` conversion.
fn io_error(operation: &str, path: &Path, source: std::io::Error) -> Error {
    Error::from(std::io::Error::new(
        source.kind(),
        format!("Failed to {operation} '{}': {source}", path.display()),
    ))
}

fn runtime(
    mut exporter: FrameworkExporter,
    cfg: &BuilderConfiguration,
    jsdoc: bool,
    typed_error_impl: &str,
    typed_error_assertion: &str,
    make_event_impl: &str,
) -> Result<Cow<'static, str>, Error> {
    let standins = IpcStandins::find(exporter.types);
    let enabled_commands = !cfg.commands.is_empty();
    let has_user_events = !cfg.events.is_empty();
    let is_raw_request_used = cfg
        .commands
        .iter()
        .any(|command| command.args.iter().any(|arg| standins.is_request(&arg.ty)));
    // `mockCommands` is not only a command stub: the `mockIPC` it installs is also what
    // enables Tauri's event mock, so it has something to do even when there are no
    // commands and no user events. The accessors for Tauri's own events are always
    // emitted and need that mock under test.
    let enabled_mocks = cfg.mocks;
    let semantic_types_runtime_types = semantic_types_runtime_types(cfg)?;
    let semantic_types_runtime_types = semantic_types_runtime_types
        .as_ref()
        .unwrap_or(exporter.types);

    // Imports, `tauriEvents` and `makeEvent` are appended first, then the rendered commands,
    // events and user types. The always-emitted runtime is about 4 KB on its own; each
    // command adds its accessor, and a JSDoc export adds the signature again in
    // `@param`/`@returns` documentation. Sizing the buffer from those counts keeps the
    // common export from doubling its way up to the final length.
    let mut out = String::with_capacity(
        4096 + cfg.commands.len() * 192 + cfg.events.len() * 128 + exporter.types.named_len() * 96,
    );
    let mut needs_channel_mapping = false;
    // Command types are rendered again for the mock handler signature, so the commands'
    // renders are kept around until the mocks are written.
    let mut rendered_types = RenderedReferences::new(&standins);

    if let Some((ndt, name)) = exporter
        .types
        .iter_unsorted()
        .filter(|ndt| ndt.ty.is_some())
        .find_map(|ndt| {
            runtime_scope_name(jsdoc, exporter.layout, ndt)
                .filter(|name| {
                    is_reserved_ndt_name(name, jsdoc, enabled_mocks)
                        || (is_raw_request_used && name == "InvokeArgs")
                        || (enabled_commands && name == "InvokeOptions")
                })
                .map(|name| (ndt, name))
        })
    {
        return Err(Error::framework(
            format!(
                "User defined type '{}' defined in {} must be renamed so it doesn't conflict with Tauri Specta runtime.",
                name, ndt.location
            ),
            "",
        ));
    }

    // `Casing::apply` allocates an accessor per command, and the same accessor is
    // needed by the duplicate check below, the `commands` object and the mock handlers.
    let accessors: Vec<Cow<'_, str>> = cfg
        .commands
        .iter()
        .map(|command| {
            cfg.function_casing
                .apply(cfg.command_accessor_name(command))
        })
        .collect();

    {
        // Two differently named commands can still produce one accessor (e.g. `my_cmd` and
        // `MyCmd`), which silently keeps only the last. This has to run at export because
        // the accessor depends on the final `function_casing`, which can be set after the
        // commands were registered. Literal duplicates are rejected earlier, when they are
        // registered (see `Builder::commands`).
        let mut seen: BTreeMap<&str, &str> = BTreeMap::new();
        for (accessor, command) in accessors.iter().zip(cfg.commands.iter()) {
            if let Some(first) = seen.get(accessor.as_ref()) {
                return Err(Error::framework(
                    format!(
                        "Commands '{first}' and '{}' would both export as '{accessor}'. Rename one of them so the generated bindings don't conflict.",
                        command.name.as_ref()
                    ),
                    "",
                ));
            }
            seen.insert(accessor, command.name.as_ref());
        }
    }

    // Every channel reference resolves through the stand-in `NamedDataType` Tauri's derives
    // register for `tauri::ipc::Channel`, so a graph without one cannot contain a channel
    // anywhere. That makes the walks below no-ops for most exports, which is worth checking
    // for once rather than traversing every type and signature to discover.
    let has_channel_standin = standins.channel.is_some();

    // A `Channel` is only usable as a whole command argument or result. Anywhere else it
    // renders as a bare reference name with no definition, so fail the export rather than
    // emitting bindings that don't type-check. This runs for both the TypeScript and JSDoc
    // exporters because it is part of the shared runtime path.
    if has_channel_standin {
        validate_channel_placement(cfg, &standins, exporter.types)?;
    }

    let is_channel_used = has_channel_standin
        && cfg.commands.iter().any(|command| {
            // Check if any argument is a Channel
            command
                .args
                .iter()
                .any(|arg| standins.is_channel(&arg.ty))
                // Check if result contains a Channel
                || command.result.as_ref().is_some_and(|dt| standins.is_channel(dt))
        });
    let has_typed_error = enabled_commands
        && cfg.error_handling != ErrorHandlingMode::Throw
        && cfg.commands.iter().any(|command| {
            command
                .result
                .as_ref()
                .and_then(|dt| extract_std_result(dt, exporter.types))
                .is_some()
        });

    if enabled_commands || is_channel_used {
        out.push_str("import { ");

        let imports = [
            enabled_commands.then_some("invoke as __TAURI_INVOKE"),
            is_channel_used.then_some("Channel"),
        ];

        let mut first = true;
        for import in imports.iter().flatten() {
            if !first {
                out.push_str(", ");
            }
            out.push_str(import);
            first = false;
        }

        out.push_str(" } from \"@tauri-apps/api/core\";\n");
    }
    if enabled_commands {
        if jsdoc {
            if is_raw_request_used {
                out.push_str(
                    "/** @typedef {import(\"@tauri-apps/api/core\").InvokeArgs} InvokeArgs */\n",
                );
            }
            out.push_str(
                "/** @typedef {import(\"@tauri-apps/api/core\").InvokeOptions} InvokeOptions */\n",
            );
        } else {
            if is_raw_request_used {
                out.push_str(
                    "import type { InvokeArgs, InvokeOptions } from \"@tauri-apps/api/core\";\n",
                );
            } else {
                out.push_str("import type { InvokeOptions } from \"@tauri-apps/api/core\";\n");
            }
        }
    }

    // `tauriEvents` is always emitted, so the event namespace is always imported.
    out.push_str("import * as __TAURI_EVENT from \"@tauri-apps/api/event\";\n");
    if enabled_mocks {
        out.push_str("import { mockIPC as __TAURI_MOCK_IPC } from \"@tauri-apps/api/mocks\";\n");
    }

    // Commands
    if enabled_commands {
        // Written straight into the output: the values are raw TypeScript built below, so
        // a synthetic `Struct` of `define()` fields would only be formatted and rendered
        // again to reproduce this text. `enabled_commands` guarantees a field, which is
        // what keeps the literal from being the empty struct's `Record<string, never>`.
        out.push_str("\n/** Commands */");
        out.push_str("\nexport const commands = {");
        // Reused across commands so the per-command bookkeeping doesn't allocate.
        let mut seen_keys: Vec<&str> = Vec::new();
        let mut reserved_names: Vec<&str> = Vec::with_capacity(3);
        for (command, accessor) in cfg.commands.iter().zip(&accessors) {
            let named_args = command
                .args
                .iter()
                .filter(|arg| !standins.is_request(&arg.ty))
                .collect::<Vec<_>>();
            let raw_request = named_args.len() != command.args.len();
            // A payload object cannot carry two independent values under the same key.
            // Check Tauri's normalized keys, not the generated parameter names.
            seen_keys.clear();
            for arg in &named_args {
                if seen_keys.contains(&arg.name.as_ref()) {
                    return Err(Error::framework(
                        format!(
                            "Command '{}' uses the IPC payload key '{}' more than once. Rename one of the parameters or change `rename_all` so their keys are distinct.",
                            command.name, arg.name
                        ),
                        "",
                    ));
                }
                seen_keys.push(arg.name.as_ref());
            }
            if raw_request && cfg.mocks {
                return Err(Error::framework(
                    command.name.as_ref().to_string(),
                    "raw IPC request commands are not supported by generated mocks",
                ));
            }
            let command_name = resolve_tauri_command_name(cfg.plugin_name, command.name.as_ref());

            let result = command
                .result
                .as_ref()
                .and_then(|dt| extract_std_result(dt, exporter.types));
            let typed_result = result.filter(|_| cfg.error_handling != ErrorHandlingMode::Throw);
            reserved_names.clear();
            reserved_names.push("__TAURI_INVOKE");
            if typed_result.is_some() {
                reserved_names.push("typedError");
            }
            if cfg.semantic_types.is_some()
                && command.args.iter().any(|arg| standins.is_channel(&arg.ty))
            {
                reserved_names.push("__TAURI_MAP_CHANNEL");
            }
            let mut arguments = command_arguments(
                command,
                &exporter,
                cfg,
                semantic_types_runtime_types,
                &reserved_names,
                &mut rendered_types,
            )?;
            let mixed_request = raw_request && !named_args.is_empty();
            if mixed_request {
                let mut fields = String::new();
                for ((_, ty), arg) in arguments
                    .iter()
                    .zip(&command.args)
                    .filter(|(_, arg)| !standins.is_request(&arg.ty))
                {
                    if !fields.is_empty() {
                        fields.push_str("; ");
                    }
                    // `value` is the IPC payload object, so its keys are Tauri's keys.
                    fields.push_str(&js_object_key(&arg.name));
                    fields.push_str(": ");
                    fields.push_str(ty);
                }
                arguments = vec![("value".into(), format!("{{ {fields} }}"))];
            } else if raw_request {
                arguments.truncate(1);
            }
            let options_name = {
                let mut options_name: Cow<'_, str> = Cow::Borrowed("options");
                while arguments
                    .iter()
                    .any(|(name, _)| name == options_name.as_ref())
                {
                    options_name = Cow::Owned(format!("_{options_name}"));
                }
                options_name
            };
            arguments.push((
                {
                    let mut name = String::with_capacity(options_name.len() + 1);
                    name.push_str(&options_name);
                    name.push('?');
                    name
                },
                "InvokeOptions".to_string(),
            ));

            let mut fn_arguments = String::with_capacity(
                arguments
                    .iter()
                    .map(|(name, dt)| name.len() + dt.len() + 4)
                    .sum(),
            );
            for (index, (name, dt)) in arguments.iter().enumerate() {
                if index > 0 {
                    fn_arguments.push_str(", ");
                }
                if jsdoc {
                    fn_arguments.push_str(name.trim_end_matches('?'));
                } else {
                    fn_arguments.push_str(name);
                    fn_arguments.push_str(": ");
                    fn_arguments.push_str(dt);
                }
            }

            // The `(name, …)` payload object Tauri's `invoke` receives, written straight
            // into the call instead of being assembled separately.
            let mut invoke_args =
                String::with_capacity(command_name.len() + command.args.len() * 32 + 16);
            invoke_args.push('(');
            write_js_string_literal(&mut invoke_args, &command_name);
            invoke_args.push_str(", ");

            if mixed_request {
                let mut fields = String::new();
                for arg in named_args {
                    // Read the original IPC key, not a generated parameter name.
                    let input = js_member_access("value", &arg.name);
                    if let Some(transform) = invoke_argument(
                        &input,
                        &arg.ty,
                        &exporter,
                        &standins,
                        cfg,
                        semantic_types_runtime_types,
                        jsdoc,
                    ) {
                        needs_channel_mapping |= standins.is_channel(&arg.ty);
                        if !fields.is_empty() {
                            fields.push_str(", ");
                        }
                        fields.push_str(&js_object_key(&arg.name));
                        fields.push_str(": ");
                        fields.push_str(&transform);
                    }
                }
                if fields.is_empty() {
                    invoke_args.push_str("value");
                } else {
                    invoke_args.push_str("{ ...value, ");
                    invoke_args.push_str(&fields);
                    invoke_args.push_str(" }");
                }
            } else if raw_request {
                let name = &arguments[0].0;
                invoke_args.push_str("Array.isArray(");
                invoke_args.push_str(name);
                invoke_args.push_str(") ? new Uint8Array(");
                invoke_args.push_str(name);
                invoke_args.push_str(") : ");
                invoke_args.push_str(name);
            } else if command.args.is_empty() {
                invoke_args.push_str("undefined");
            } else {
                invoke_args.push_str("{ ");
                for (index, (arg, (param, _))) in command.args.iter().zip(&arguments).enumerate() {
                    if index > 0 {
                        invoke_args.push_str(", ");
                    }
                    let key = arg.name.as_ref();
                    let value = invoke_argument(
                        param,
                        &arg.ty,
                        &exporter,
                        &standins,
                        cfg,
                        semantic_types_runtime_types,
                        jsdoc,
                    );
                    needs_channel_mapping |= value.is_some() && standins.is_channel(&arg.ty);

                    match value {
                        None if key == param => invoke_args.push_str(param),
                        value => {
                            invoke_args.push_str(&js_object_key(key));
                            invoke_args.push_str(": ");
                            invoke_args.push_str(value.as_deref().unwrap_or(param));
                        }
                    }
                }
                invoke_args.push_str(" }");
            }

            invoke_args.push_str(", ");
            invoke_args.push_str(&options_name);
            invoke_args.push(')');

            let body = if let Some((dt_ok, dt_err)) = typed_result {
                let semantic_err_type = apply_semantic_type_for_phase(
                    dt_err,
                    Phase::Deserialize,
                    "v.error",
                    semantic_types_runtime_types,
                    cfg,
                )
                .and_then(|(dt, _)| dt);
                if cfg.error_handling == ErrorHandlingMode::DataError
                    && (datatype_can_be_null(dt_err, exporter.types)
                        || semantic_err_type.as_ref().is_some_and(|dt| {
                            datatype_can_be_null(dt, semantic_types_runtime_types)
                        }))
                {
                    return Err(Error::framework(
                        command.name.as_ref().to_string(),
                        "DataError mode requires a non-nullable command error type because null marks a successful result",
                    ));
                }

                let ok_semantic_type = has_semantic_type_for_phase(
                    dt_ok,
                    Phase::Deserialize,
                    "v.data",
                    &exporter,
                    cfg,
                    semantic_types_runtime_types,
                );
                let err_semantic_type = has_semantic_type_for_phase(
                    dt_err,
                    Phase::Deserialize,
                    "v.error",
                    &exporter,
                    cfg,
                    semantic_types_runtime_types,
                );
                let ok_transform = render_result_transform_for_phase(
                    dt_ok,
                    Phase::Deserialize,
                    "v.data",
                    &exporter,
                    cfg,
                    semantic_types_runtime_types,
                )
                .map(|transform| jsdoc_transform(transform, "v.data", jsdoc));
                // An invoke rejection can also be a framework error. In ResultUnknown
                // pass it through as-is rather than assuming the command's error type.
                let err_transform = match cfg.error_handling {
                    ErrorHandlingMode::ResultUnknown => None,
                    _ => render_result_transform_for_phase(
                        dt_err,
                        Phase::Deserialize,
                        "v.error",
                        &exporter,
                        cfg,
                        semantic_types_runtime_types,
                    )
                    .map(|transform| jsdoc_transform(transform, "v.error", jsdoc)),
                };

                let mut invoke_ts = "typedError".to_string();
                // DataError uses null in both arms, which can leak into both
                // type arguments through contextual inference in JavaScript.
                let specialize_jsdoc = jsdoc
                    && cfg.error_handling == ErrorHandlingMode::DataError
                    && cfg.typed_error_impl.is_empty();
                if !jsdoc || specialize_jsdoc {
                    let ok = rendered_types.render(
                        dt_ok,
                        if ok_semantic_type {
                            Phase::Deserialize
                        } else {
                            Phase::Serialize
                        },
                        Phase::Deserialize,
                        &exporter,
                        cfg,
                        semantic_types_runtime_types,
                    )?;
                    // ResultUnknown types the error as `unknown`, so rendering the
                    // declared error here would require a type the bindings never use
                    // (and could fail for one they cannot render).
                    let err = if cfg.error_handling == ErrorHandlingMode::ResultUnknown {
                        "unknown".to_string()
                    } else {
                        rendered_types.render(
                            dt_err,
                            if err_semantic_type {
                                Phase::Deserialize
                            } else {
                                Phase::Serialize
                            },
                            Phase::Deserialize,
                            &exporter,
                            cfg,
                            semantic_types_runtime_types,
                        )?
                    };
                    invoke_ts = if specialize_jsdoc {
                        format!("/** @type {{typeof typedError<{ok}, {err}>}} */ (typedError)")
                    } else {
                        format!("typedError<{ok}, {err}>")
                    };
                }
                invoke_ts.push_str("(__TAURI_INVOKE");
                invoke_ts.push_str(&invoke_args);
                invoke_ts.push(')');

                if ok_transform.is_none() && err_transform.is_none() {
                    invoke_ts
                } else {
                    let mapper = result_mapper(cfg.error_handling, ok_transform, err_transform);

                    if jsdoc {
                        format!("{invoke_ts}.then((v) => {mapper})")
                    } else {
                        format!("{invoke_ts}.then((v) => ({mapper} as typeof v))")
                    }
                }
            } else {
                let mut invoke_ts = "__TAURI_INVOKE".to_string();
                let output_dt = result.map(|(ok, _)| ok).or(command.result.as_ref());

                if !jsdoc {
                    let output_semantic_type = output_dt.is_some_and(|dt| {
                        has_semantic_type_for_phase(
                            dt,
                            Phase::Deserialize,
                            "v",
                            &exporter,
                            cfg,
                            semantic_types_runtime_types,
                        )
                    });
                    invoke_ts.push('<');
                    invoke_ts.push_str(&match output_dt {
                        Some(dt) => Cow::Owned(rendered_types.render(
                            dt,
                            if output_semantic_type {
                                Phase::Deserialize
                            } else {
                                Phase::Serialize
                            },
                            Phase::Deserialize,
                            &exporter,
                            cfg,
                            semantic_types_runtime_types,
                        )?),
                        None => Cow::Borrowed("void"),
                    });
                    invoke_ts.push('>');
                }
                invoke_ts.push_str(&invoke_args);

                if let Some(dt) = output_dt
                    && let Some(mapped) = render_result_transform_for_phase(
                        dt,
                        Phase::Deserialize,
                        "v",
                        &exporter,
                        cfg,
                        semantic_types_runtime_types,
                    )
                    .map(|transform| jsdoc_transform(transform, "v", jsdoc))
                {
                    if jsdoc {
                        format!("{invoke_ts}.then((v) => {mapped})")
                    } else {
                        format!("{invoke_ts}.then((v) => ({mapped} as typeof v))")
                    }
                } else {
                    invoke_ts
                }
            };

            let mut field_ts = String::with_capacity(fn_arguments.len() + body.len() + 8);
            field_ts.push('(');
            field_ts.push_str(&fn_arguments);
            field_ts.push_str(") => ");
            field_ts.push_str(&body);

            let docs: Cow<'static, str> = if jsdoc {
                let mut docs =
                    String::with_capacity(command.docs.len() + arguments.len() * 32 + 32);
                docs.push_str(&command.docs);
                if !docs.is_empty() {
                    docs.push('\n');
                }

                for (index, (name, dt)) in arguments.iter().enumerate() {
                    if index > 0 {
                        docs.push('\n');
                    }
                    if let Some(name) = name.strip_suffix('?') {
                        docs.push_str("@param {");
                        docs.push_str(dt);
                        docs.push_str("} [");
                        docs.push_str(name);
                        docs.push(']');
                    } else {
                        docs.push_str("@param {");
                        docs.push_str(dt);
                        docs.push_str("} ");
                        docs.push_str(name);
                    }
                }

                if !arguments.is_empty() {
                    docs.push('\n');
                }

                let returns = if let Some((dt_ok, dt_err)) = typed_result {
                    let ok_semantic_type = has_semantic_type_for_phase(
                        dt_ok,
                        Phase::Deserialize,
                        "v.data",
                        &exporter,
                        cfg,
                        semantic_types_runtime_types,
                    );
                    let err_semantic_type = has_semantic_type_for_phase(
                        dt_err,
                        Phase::Deserialize,
                        "v.error",
                        &exporter,
                        cfg,
                        semantic_types_runtime_types,
                    );
                    let ok = rendered_types.render(
                        dt_ok,
                        if ok_semantic_type {
                            Phase::Deserialize
                        } else {
                            Phase::Serialize
                        },
                        Phase::Deserialize,
                        &exporter,
                        cfg,
                        semantic_types_runtime_types,
                    )?;
                    // ResultUnknown types the error as `unknown`, so the declared error
                    // is not rendered for the JSDoc return type either.
                    let err = if cfg.error_handling == ErrorHandlingMode::ResultUnknown {
                        "unknown".to_string()
                    } else {
                        rendered_types.render(
                            dt_err,
                            if err_semantic_type {
                                Phase::Deserialize
                            } else {
                                Phase::Serialize
                            },
                            Phase::Deserialize,
                            &exporter,
                            cfg,
                            semantic_types_runtime_types,
                        )?
                    };

                    result_type(cfg.error_handling, &ok, &err)
                } else {
                    let output_dt = result.map(|(ok, _)| ok).or(command.result.as_ref());
                    let output_semantic_type = output_dt.is_some_and(|dt| {
                        has_semantic_type_for_phase(
                            dt,
                            Phase::Deserialize,
                            "v",
                            &exporter,
                            cfg,
                            semantic_types_runtime_types,
                        )
                    });

                    match output_dt {
                        Some(dt) => rendered_types.render(
                            dt,
                            if output_semantic_type {
                                Phase::Deserialize
                            } else {
                                Phase::Serialize
                            },
                            Phase::Deserialize,
                            &exporter,
                            cfg,
                            semantic_types_runtime_types,
                        )?,
                        None => "void".to_string(),
                    }
                };

                docs.push_str("@returns {Promise<");
                docs.push_str(&returns);
                docs.push_str(">}");

                docs.into()
            } else {
                command.docs.clone()
            };

            out.push('\n');
            write_object_literal_field(
                &mut out,
                accessor,
                &docs,
                command.deprecated.as_ref(),
                &field_ts,
            );
            out.push(',');
        }

        out.push_str("\n};\n");
    }

    // Events
    if has_user_events {
        // Written directly, like `commands`; `has_user_events` guarantees a field.
        out.push_str("\n/** Events */");
        out.push_str("\nexport const events = {");
        let mut event_accessors = BTreeMap::new();
        for (name, (_, r)) in &cfg.events {
            let accessor = cfg.function_casing.apply(name);
            if let Some(first) = event_accessors.insert(accessor.clone(), name) {
                return Err(Error::framework(
                    format!(
                        "Events '{first}' and '{name}' would both export as '{accessor}'. Rename one of them so the generated bindings don't conflict."
                    ),
                    "",
                ));
            }
            let event_name = resolve_tauri_event_name(cfg.plugin_name, name);

            let event_dt = DataType::Reference(r.clone());
            let listen_ty = render_reference_dt_for_phase(
                &event_dt,
                Phase::Serialize,
                Phase::Deserialize,
                &exporter,
                &standins,
                cfg,
                semantic_types_runtime_types,
            )?;
            let emit_ty = render_reference_dt_for_phase(
                &event_dt,
                Phase::Deserialize,
                Phase::Serialize,
                &exporter,
                &standins,
                cfg,
                semantic_types_runtime_types,
            )?;
            let mut field_ts = "makeEvent".to_string();
            if !jsdoc {
                field_ts.push('<');
                field_ts.push_str(&listen_ty);
                field_ts.push_str(", ");
                field_ts.push_str(&emit_ty);
                field_ts.push('>');
            }
            field_ts.push('(');
            write_js_string_literal(&mut field_ts, &event_name);
            let serialize_transform = render_result_transform_for_phase(
                &event_dt,
                Phase::Serialize,
                "v",
                &exporter,
                cfg,
                semantic_types_runtime_types,
            )
            .map(|transform| jsdoc_transform(transform, "v", jsdoc));
            let deserialize_transform = render_result_transform_for_phase(
                &event_dt,
                Phase::Deserialize,
                "v",
                &exporter,
                cfg,
                semantic_types_runtime_types,
            )
            .map(|transform| jsdoc_transform(transform, "v", jsdoc));

            if serialize_transform.is_some() || deserialize_transform.is_some() {
                field_ts.push_str(", ");
                field_ts.push_str(
                    &serialize_transform
                        .map(|transform| format!("(v) => {transform}"))
                        .unwrap_or_else(|| "undefined".to_string()),
                );
                field_ts.push_str(", ");
                field_ts.push_str(
                    &deserialize_transform
                        .map(|transform| format!("(v) => {transform}"))
                        .unwrap_or_else(|| "undefined".to_string()),
                );
            }
            field_ts.push(')');

            let docs = if jsdoc {
                let type_args = if listen_ty == emit_ty {
                    listen_ty
                } else {
                    format!("{listen_ty}, {emit_ty}")
                };
                Cow::Owned(format!(
                    "@type {{ReturnType<typeof makeEvent<{type_args}>>}}"
                ))
            } else {
                Cow::Borrowed("")
            };

            out.push('\n');
            write_object_literal_field(&mut out, &accessor, &docs, None, &field_ts);
            out.push(',');
        }

        out.push_str("\n};\n");
    }

    // Built-in events. These are always emitted: Tauri sends them whether or not
    // the user registered any of their own.
    out.push_str("\n/** Built-in Tauri events */");
    out.push_str("\nexport const tauriEvents = {");
    // Two buffers, reused per event, so this fixed block costs no per-field allocation
    // beyond growing them once.
    let mut accessor = String::with_capacity(64);
    let mut docs = String::with_capacity(160);
    for event in BUILTIN_EVENTS {
        // A unit payload is `null` in both emitters, which is the same shape a user's
        // `null` event payload gets. In TypeScript, `EventEmit` then types `emit` as
        // taking no argument.
        let payload = event.payload.unwrap_or("null");

        accessor.clear();
        if jsdoc {
            accessor.push_str("makeEvent(");
        } else {
            accessor.push_str("makeEvent<");
            accessor.push_str(payload);
            accessor.push_str(">(");
        }
        accessor.push('"');
        accessor.push_str(event.name);
        accessor.push_str("\")");

        docs.clear();
        docs.push_str(event.docs);
        if jsdoc {
            docs.push_str("\n@type {ReturnType<typeof makeEvent<");
            docs.push_str(payload);
            docs.push_str(">>}");
        }

        out.push('\n');
        write_object_literal_field(&mut out, event.accessor, &docs, None, &accessor);
        out.push(',');
    }
    out.push_str("\n};\n");

    // Constants
    if !cfg.constants.is_empty() {
        out.push_str("\n/* Constants */");

        // The names this configuration's runtime declares. A constant key is emitted as
        // `export const <key> = ...`, so declaring one of these would either be a
        // duplicate declaration or silently shadow the runtime's own binding.
        let mut runtime_names: Vec<Cow<'_, str>> = Vec::with_capacity(20);
        runtime_names.extend(["__TAURI_EVENT", "makeEvent", "tauriEvents"].map(Cow::Borrowed));
        if enabled_commands {
            runtime_names.extend(["__TAURI_INVOKE", "commands"].map(Cow::Borrowed));
            // TypeScript imports these as types, which still occupy the module scope.
            // JSDoc declares the same names as `@typedef` comments, which create no
            // binding, so a constant may use them there.
            if !jsdoc {
                runtime_names.push(Cow::Borrowed("InvokeOptions"));
                if is_raw_request_used {
                    runtime_names.push(Cow::Borrowed("InvokeArgs"));
                }
            }
        }
        if has_user_events {
            runtime_names.push(Cow::Borrowed("events"));
        }
        if is_channel_used {
            runtime_names.push(Cow::Borrowed("Channel"));
        }
        if has_typed_error {
            runtime_names.push(Cow::Borrowed("typedError"));
            if !cfg.typed_error_impl.is_empty() && !jsdoc {
                runtime_names.push(Cow::Borrowed("_assertTypedErrorFollowsContract"));
            }
        }
        if needs_channel_mapping {
            runtime_names.push(Cow::Borrowed("__TAURI_MAP_CHANNEL"));
        }
        if enabled_mocks {
            runtime_names.extend(["__TAURI_MOCK_IPC", "mockCommands"].map(Cow::Borrowed));
            if enabled_commands {
                runtime_names.push(Cow::Borrowed("mockCommandHandler"));
            }
        }
        // TypeScript's `Namespaces` layout declares `namespace $s$` and re-exports every
        // top-level module and root-module type as a value, and its `Files` layout imports
        // each referenced module into the file that holds the constants. Those bindings
        // share the module scope with the constants. JSDoc uses `@typedef` comments for the
        // same information (and rejects `Namespaces` outright), so it has no conflict.
        if !jsdoc && matches!(exporter.layout, Layout::Namespaces | Layout::Files) {
            let rendered = exporter
                .types
                .iter_unsorted()
                .filter(|ndt| ndt.ty.is_some())
                .collect::<Vec<_>>();
            if exporter.layout == Layout::Namespaces && !rendered.is_empty() {
                runtime_names.push(Cow::Borrowed("$s$"));
            }
            for ndt in rendered {
                if ndt.module_path.is_empty() {
                    // `export import <name> = $s$.<name>` for a root-module type.
                    if exporter.layout == Layout::Namespaces {
                        runtime_names.push(Cow::Borrowed(ndt.name.as_ref()));
                    }
                } else if exporter.layout == Layout::Namespaces {
                    // `export import <first segment> = $s$.<first segment>`.
                    if let Some(module) = ndt.module_path.split("::").next() {
                        runtime_names.push(Cow::Borrowed(module));
                    }
                } else {
                    // `import type * as <full path with $ separators> from "./...";`
                    runtime_names.push(Cow::Owned(ndt.module_path.replace("::", "$")));
                }
            }
        }

        // Globals the generated runtime refers to. A module-level `const` shadows a global
        // for the whole file, so a constant with one of these names either breaks the
        // runtime (TDZ on `Object`) or silently changes what emitted code reads.
        let shadows_global = |key: &str| {
            matches!(key, "Object" | "undefined")
                || ((has_typed_error || enabled_mocks) && key == "Error")
                || (needs_channel_mapping && key == "Reflect")
                || ((is_raw_request_used || cfg.semantic_types.is_some())
                    && matches!(key, "Array" | "Uint8Array"))
        };

        let mut constants = cfg.constants.iter().collect::<Vec<_>>();
        constants.sort_by_key(|(a, _)| *a);
        for (name, value) in constants.iter() {
            validate_constant_name(name, &runtime_names, shadows_global)?;

            let mut as_constt = None;
            // `as const` isn't supported in JS so are conditional on that.
            if !jsdoc {
                match &value {
                    serde_json::Value::Null => {}
                    serde_json::Value::Bool(_)
                    | serde_json::Value::Number(_)
                    | serde_json::Value::String(_)
                    | serde_json::Value::Array(_)
                    | serde_json::Value::Object(_) => as_constt = Some(" as const"),
                }
            }

            out.push_str("\nexport const ");
            out.push_str(name);
            out.push_str(" = ");
            out.push_str(
                &serde_json::to_string(&value)
                    .map_err(|err| Error::framework("failed to serialize a constant", err))?,
            );
            out.push_str(as_constt.unwrap_or(""));
            out.push_str(";\n");
        }
    }

    // User types
    let types = exporter.render_types()?;
    if !types.is_empty() {
        out.push_str("\n/* Types */");
        if !types.starts_with('\n') {
            out.push('\n');
        }
        out.push_str(&types);
    }

    // Runtime
    // `tauriEvents` always needs `makeEvent`, so this block is always emitted.
    out.push_str("\n/* Tauri Specta runtime */\n");

    if needs_channel_mapping {
        out.push_str(if jsdoc {
            MAP_CHANNEL_IMPL_JS
        } else {
            MAP_CHANNEL_IMPL_TS
        });
        out.push('\n');
    }

    if has_typed_error {
        out.push_str(typed_error_impl);
        out.push('\n');
        // We check against `cfg` not `typed_error_assertion` as we only include the assertion if the user-provides an impl.
        // It's assumed the internal one is correct.
        if !cfg.typed_error_impl.is_empty() {
            out.push('\n');
            out.push_str(typed_error_assertion);
            out.push('\n');
        }
        out.push('\n');
    }
    out.push_str(make_event_impl);
    out.push('\n');

    // Mocks
    if enabled_mocks {
        out.push_str("\n/* Tauri Specta mocks */\n\n");
        out.push_str(&mock_handlers_declaration(
            cfg,
            &accessors,
            &exporter,
            &standins,
            semantic_types_runtime_types,
            jsdoc,
            &mut rendered_types,
        )?);
        out.push('\n');
        out.push_str(&mock_commands_impl(cfg, &accessors, jsdoc)?);
        if enabled_commands {
            out.push('\n');
            out.push_str(if jsdoc {
                MOCK_COMMAND_HANDLER_IMPL_JS
            } else {
                MOCK_COMMAND_HANDLER_IMPL_TS
            });
            out.push('\n');
        }
    }

    // Single-file layouts get one newline appended after the framework runtime by the
    // exporter, so ending our body with a newline too would leave a blank line at the end
    // of the file. The `Files` layout writes this runtime into its own file without that
    // appended newline, so it keeps ours.
    if exporter.layout != Layout::Files {
        while out.ends_with('\n') {
            out.pop();
        }
    }

    Ok(Cow::Owned(out))
}

/// One of Tauri's own events, as it is serialized by the Tauri runtime.
struct BuiltinEvent {
    /// The accessor name under `tauriEvents`, matching the event's `TauriEvent` variant.
    accessor: &'static str,
    /// The Tauri event name.
    name: &'static str,
    /// The TypeScript payload type. `None` for a unit payload, which Tauri sends as `null`.
    payload: Option<&'static str>,
    /// One-line description of the event for the generated docs.
    docs: &'static str,
}

/// Tauri's built-in events, with the payload each emitter serializes.
///
/// Verified against tauri 2.12.5: window and drag-and-drop events in
/// `src/manager/window.rs` (`on_window_event`), `tauri://window-created` in
/// `src/window/mod.rs` (`WindowBuilder::build_internal`), `tauri://webview-created` in
/// `src/manager/webview.rs` (`prepare_webview`), and `Theme`'s bare-string
/// serialization in `tauri-utils`' `src/lib.rs`.
///
/// Keep this in step with `TauriEvent` in `@tauri-apps/api/event`; the accessor names here
/// are that enum's variants in camel case.
const BUILTIN_EVENTS: &[BuiltinEvent] = &[
    BuiltinEvent {
        accessor: "windowResized",
        name: "tauri://resize",
        payload: Some("{ width: number; height: number }"),
        docs: "A window was resized. Payload: the new inner size, in physical pixels.",
    },
    BuiltinEvent {
        accessor: "windowMoved",
        name: "tauri://move",
        payload: Some("{ x: number; y: number }"),
        docs: "A window moved. Payload: the new outer position, in physical pixels.",
    },
    BuiltinEvent {
        accessor: "windowCloseRequested",
        name: "tauri://close-requested",
        payload: None,
        docs: "The user requested that a window close.",
    },
    BuiltinEvent {
        accessor: "windowDestroyed",
        name: "tauri://destroyed",
        payload: None,
        docs: "A window was destroyed.",
    },
    BuiltinEvent {
        accessor: "windowFocus",
        name: "tauri://focus",
        payload: None,
        docs: "A window gained focus.",
    },
    BuiltinEvent {
        accessor: "windowBlur",
        name: "tauri://blur",
        payload: None,
        docs: "A window lost focus.",
    },
    BuiltinEvent {
        accessor: "windowScaleFactorChanged",
        name: "tauri://scale-change",
        payload: Some("{ scaleFactor: number; size: { width: number; height: number } }"),
        docs: "The scale factor of the monitor a window is on changed. Payload: the new scale factor and inner size, in physical pixels.",
    },
    BuiltinEvent {
        accessor: "windowThemeChanged",
        name: "tauri://theme-changed",
        // `Theme` serializes through `Display` to a bare string, not an object.
        payload: Some("\"light\" | \"dark\""),
        docs: "The system or window theme changed.",
    },
    BuiltinEvent {
        accessor: "windowCreated",
        name: "tauri://window-created",
        payload: Some("{ label: string }"),
        docs: "A window was created.",
    },
    BuiltinEvent {
        accessor: "windowSuspended",
        name: "tauri://suspended",
        payload: None,
        docs: "A window's event loop was suspended. Mobile only.",
    },
    BuiltinEvent {
        accessor: "windowResumed",
        name: "tauri://resumed",
        payload: None,
        docs: "A window's event loop was resumed. Mobile only.",
    },
    BuiltinEvent {
        accessor: "webviewCreated",
        name: "tauri://webview-created",
        payload: Some("{ label: string }"),
        docs: "A webview was created.",
    },
    BuiltinEvent {
        accessor: "dragEnter",
        name: "tauri://drag-enter",
        payload: Some("{ paths: string[]; position: { x: number; y: number } }"),
        docs: "The user dragged files onto a window. Payload: the dragged paths and the pointer position.",
    },
    BuiltinEvent {
        accessor: "dragOver",
        name: "tauri://drag-over",
        // Tauri skips serializing `paths` when the payload comes from an `Over` event.
        payload: Some("{ position: { x: number; y: number } }"),
        docs: "The user is moving dragged files over a window. Payload: the pointer position.",
    },
    BuiltinEvent {
        accessor: "dragDrop",
        name: "tauri://drag-drop",
        payload: Some("{ paths: string[]; position: { x: number; y: number } }"),
        docs: "The user dropped files onto a window. Payload: the dropped paths and the pointer position.",
    },
    BuiltinEvent {
        accessor: "dragLeave",
        name: "tauri://drag-leave",
        payload: None,
        docs: "The drag operation left a window or was cancelled.",
    },
];

/// Append `value` to `out` as a JavaScript string literal.
///
/// The result is what `serde_json::to_string` produces for the same string: only `"`, `\`
/// and control characters are escaped, and non-ASCII text is written verbatim. Names are
/// usually ASCII, so this is almost always a pair of quotes around the original bytes, but
/// the event derive accepts non-ASCII letters and command renames accept anything.
fn write_js_string_literal(out: &mut String, value: &str) {
    out.push('"');

    // Every byte that needs escaping is ASCII, so slicing on its index stays on a char
    // boundary.
    let mut start = 0;
    for (index, byte) in value.bytes().enumerate() {
        let escaped = match byte {
            0x08 => 'b',
            b'\t' => 't',
            b'\n' => 'n',
            0x0c => 'f',
            b'\r' => 'r',
            b'"' => '"',
            b'\\' => '\\',
            byte if byte < 0x20 => {
                out.push_str(&value[start..index]);
                out.push('\\');
                out.push('u');
                out.push('0');
                out.push('0');
                out.push(char::from_digit(u32::from(byte >> 4), 16).unwrap_or('0'));
                out.push(char::from_digit(u32::from(byte & 0xf), 16).unwrap_or('0'));
                start = index + 1;
                continue;
            }
            _ => continue,
        };

        out.push_str(&value[start..index]);
        out.push('\\');
        out.push(escaped);
        start = index + 1;
    }

    out.push_str(&value[start..]);
    out.push('"');
}

/// Append one field of a generated object literal.
///
/// `runtime` writes the values of `commands`, `events` and `tauriEvents` as raw
/// TypeScript, so it prints those literals itself instead of building a synthetic
/// `Struct` of `define()` fields and paying for a format and render pass over strings that
/// are already final. An opaque `define()` value renders verbatim and references no named
/// type, so nothing that pass or the renderer does can change the result.
///
/// The layout is `specta_typescript`'s named-struct rendering: the doc comment one level
/// in, then `key: value`. The caller supplies the braces, the separating newlines and the
/// trailing commas.
fn write_object_literal_field(
    out: &mut String,
    key: &str,
    docs: &str,
    deprecated: Option<&Deprecated>,
    value: &str,
) {
    // A field with nothing to say gets no comment at all.
    if !docs.is_empty() || deprecated.is_some() {
        let mut lines = docs.lines();
        let (first, second) = (lines.next(), lines.next());
        // One line with no deprecation fits on the `/**` line itself.
        if deprecated.is_none() && first.is_some() && second.is_none() {
            out.push_str("\t/** ");
            write_jsdoc_text(out, first.unwrap_or_default());
            out.push_str(" */\n");
        } else {
            out.push_str("\t/**\n");
            for line in docs.lines() {
                out.push_str("\t * ");
                write_jsdoc_text(out, line);
                out.push('\n');
            }

            if let Some(deprecated) = deprecated {
                out.push_str("\t * @deprecated");
                // A note of only whitespace is dropped rather than left dangling, which is
                // what `specta_typescript` does.
                if let Some(note) = deprecated
                    .note
                    .as_deref()
                    .map(str::trim)
                    .filter(|note| !note.is_empty())
                {
                    out.push(' ');
                    // The note is user text too, so a `*/` in it would end the comment
                    // early and leave the rest of the note as invalid code.
                    write_jsdoc_text(out, note);
                }
                out.push('\n');
            }

            out.push_str("\t */\n");
        }
    }

    out.push('\t');
    write_object_literal_key(out, key);
    out.push_str(": ");
    out.push_str(value);
}

/// Append JSDoc text, escaping a `*/` that would close the comment early.
fn write_jsdoc_text(out: &mut String, text: &str) {
    if text.contains("*/") {
        out.push_str(&text.replace("*/", "*\\/"));
    } else {
        out.push_str(text);
    }
}

/// Append `key` as an object literal property name, quoted when it is not an identifier.
///
/// This matches `sanitise_key` in `specta_typescript`, including how it escapes the quoted
/// form. Accessors and event names come from user input via `Casing`, so the quoting rules
/// have to be the renderer's rather than `write_js_string_literal`'s JSON ones.
fn write_object_literal_key(out: &mut String, key: &str) {
    // `{ __proto__: value }` runs the legacy prototype setter instead of defining a
    // property, and quoting the key does not help; only a computed key defines one.
    if key == "__proto__" {
        out.push_str("[\"__proto__\"]");
        return;
    }

    if is_js_identifier(key) {
        out.push_str(key);
        return;
    }

    out.push('"');
    for ch in key.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{2028}' => out.push_str("\\u2028"),
            '\u{2029}' => out.push_str("\\u2029"),
            ch if ch.is_control() => {
                const HEX: &[u8; 16] = b"0123456789ABCDEF";
                let value = ch as u32;
                out.push_str("\\u");
                for shift in [12, 8, 4, 0] {
                    out.push(HEX[((value >> shift) & 0xf) as usize] as char);
                }
            }
            ch => out.push(ch),
        }
    }
    out.push('"');
}

/// An accessor or IPC payload key as it should appear in an object literal or type.
///
/// Accessors are usually plain identifiers, but [`Casing::KebabCase`](crate::Casing)
/// produces keys like `hello-world`, which have to be quoted. This is the same rule
/// `specta_typescript` applies to struct field names.
fn js_object_key(accessor: &str) -> Cow<'_, str> {
    // `{ __proto__: value }` runs the legacy prototype setter instead of defining a
    // property, and quoting the key does not help; only a computed key defines one.
    if accessor == "__proto__" {
        Cow::Borrowed("[\"__proto__\"]")
    } else if is_js_identifier(accessor) {
        Cow::Borrowed(accessor)
    } else {
        let mut key = String::with_capacity(accessor.len() + 2);
        write_js_string_literal(&mut key, accessor);
        Cow::Owned(key)
    }
}

/// A read of `object`'s [`js_object_key`] property named `accessor`.
fn js_member_access<'a>(object: &str, accessor: &'a str) -> Cow<'a, str> {
    if is_js_identifier(accessor) {
        Cow::Owned(format!("{object}.{accessor}"))
    } else {
        let mut access = String::with_capacity(object.len() + accessor.len() + 4);
        access.push_str(object);
        access.push('[');
        write_js_string_literal(&mut access, accessor);
        access.push(']');
        Cow::Owned(access)
    }
}

fn is_js_identifier(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };

    (first.is_ascii_alphabetic() || first == '_' || first == '$')
        && chars.all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '$')
}

/// The `MockCommandHandlers` type, listing one handler per generated command.
///
/// Handlers are keyed by command accessor (the name under `commands.*`) rather than the
/// Tauri command name, so `#[tauri::command(rename = "...")]` doesn't leak into the
/// frontend-facing API here any more than it does for `commands` itself.
fn mock_handlers_declaration(
    cfg: &BuilderConfiguration,
    accessors: &[Cow<'_, str>],
    exporter: &FrameworkExporter,
    standins: &IpcStandins,
    semantic_types_runtime_types: &Types,
    jsdoc: bool,
    rendered_types: &mut RenderedReferences<'_>,
) -> Result<String, Error> {
    let mut handlers = Vec::new();

    for (command, accessor) in cfg.commands.iter().zip(accessors) {
        let key = js_object_key(accessor);
        let (arguments, result) = mock_handler_signature(
            command,
            exporter,
            standins,
            cfg,
            semantic_types_runtime_types,
            rendered_types,
        )?;
        let mut handler = String::with_capacity(
            key.len() + arguments.len() + result.len() * 2 + " =>  | Promise<>,".len(),
        );
        handler.push_str(&key);
        handler.push_str(": ");
        handler.push_str(&arguments);
        handler.push_str(" => ");
        handler.push_str(&result);
        handler.push_str(" | Promise<");
        handler.push_str(&result);
        handler.push_str(">,");
        handlers.push(handler);
    }

    let mut out = String::new();

    // JSDoc gets one object literal rather than an `@property` per command: an
    // `@property` name has to be an identifier, which `Casing::KebabCase` accessors
    // aren't.
    if jsdoc {
        out.push_str("/**\n * @typedef {{\n");
        for handler in &handlers {
            out.push_str(" *     ");
            out.push_str(handler);
            out.push('\n');
        }
        out.push_str(" * }} MockCommandHandlers\n */\n");
    } else {
        out.push_str(
            "/** A handler for each generated command, keyed by its `commands` accessor. */\n",
        );
        out.push_str("export type MockCommandHandlers = {\n");
        for handler in &handlers {
            out.push_str("    ");
            out.push_str(handler);
            out.push('\n');
        }
        out.push_str("};\n");
    }

    Ok(out)
}

/// The generated parameter name and type for each argument, in declaration order.
/// Payload keys are kept separately in `CommandArg::name`.
fn command_arguments(
    command: &crate::Command,
    exporter: &FrameworkExporter,
    cfg: &BuilderConfiguration,
    semantic_types_runtime_types: &Types,
    reserved_names: &[&str],
    rendered_types: &mut RenderedReferences<'_>,
) -> Result<Vec<(String, String)>, Error> {
    let mut arguments = Vec::with_capacity(command.args.len());
    for arg in &command.args {
        // A name is taken if an earlier argument or a runtime helper already uses it. The
        // trailing `options` parameter is renamed instead (see the caller), so an argument
        // may keep that name.
        let name = command_parameter_name(&arg.name, |name| {
            reserved_names.contains(&name) || arguments.iter().any(|(used, _)| used == name)
        });
        arguments.push((
            name,
            rendered_types.render(
                &arg.ty,
                Phase::Deserialize,
                Phase::Serialize,
                exporter,
                cfg,
                semantic_types_runtime_types,
            )?,
        ));
    }
    Ok(arguments)
}

fn command_parameter_name(key: &str, is_taken: impl Fn(&str) -> bool) -> String {
    let mut name = key.to_lower_camel_case();
    if !is_js_identifier(&name) {
        name.insert(0, '_');
        if !is_js_identifier(&name) {
            // Be conservative for non-ASCII names; the original key remains in the payload.
            name = "_arg".into();
        }
    }
    while is_reserved_parameter_name(&name) || is_taken(&name) {
        name.insert(0, '_');
    }
    name
}

fn is_reserved_parameter_name(name: &str) -> bool {
    // The generated bindings are modules: strict-mode restrictions apply to parameters.
    matches!(
        name,
        "arguments"
            | "await"
            | "break"
            | "case"
            | "catch"
            | "class"
            | "const"
            | "continue"
            | "debugger"
            | "default"
            | "delete"
            | "do"
            | "else"
            | "enum"
            | "eval"
            | "export"
            | "extends"
            | "false"
            | "finally"
            | "for"
            | "function"
            | "if"
            | "implements"
            | "import"
            | "in"
            | "instanceof"
            | "interface"
            | "let"
            | "new"
            | "null"
            | "package"
            | "private"
            | "protected"
            | "public"
            | "return"
            | "static"
            | "super"
            | "switch"
            | "this"
            | "throw"
            | "true"
            | "try"
            | "typeof"
            | "var"
            | "void"
            | "while"
            | "with"
            | "yield"
    )
}

/// The `(arguments, result)` signature of one command's mock handler.
///
/// This mirrors how `commands` types the same command, so a handler is written in the
/// same terms as the call it stands in for, rather than in terms of the IPC payload.
fn mock_handler_signature(
    command: &crate::Command,
    exporter: &FrameworkExporter,
    standins: &IpcStandins,
    cfg: &BuilderConfiguration,
    semantic_types_runtime_types: &Types,
    rendered_types: &mut RenderedReferences<'_>,
) -> Result<(String, String), Error> {
    validate_mock_transforms(
        command,
        exporter,
        standins,
        cfg,
        semantic_types_runtime_types,
    )?;

    // A handler is called with the invoke payload, so its keys are the payload keys
    // rather than the camelCased names the generated accessor uses.
    let arguments = command
        .args
        .iter()
        .map(|arg| {
            Ok((
                arg.name.to_string(),
                rendered_types.render(
                    &arg.ty,
                    Phase::Deserialize,
                    Phase::Serialize,
                    exporter,
                    cfg,
                    semantic_types_runtime_types,
                )?,
            ))
        })
        .collect::<Result<Vec<_>, Error>>()?;

    let arguments = if arguments.is_empty() {
        "()".to_string()
    } else {
        let mut rendered = String::from("(args: { ");
        for (index, (name, dt)) in arguments.iter().enumerate() {
            if index > 0 {
                rendered.push_str("; ");
            }
            rendered.push_str(&js_object_key(name));
            rendered.push_str(": ");
            rendered.push_str(dt);
        }
        rendered.push_str(" })");
        rendered
    };

    // A handler returns the command's success value: for a `Result`, that is the `Ok`
    // side, since a mock fails a command by throwing rather than by returning `Err`.
    let result = match command
        .result
        .as_ref()
        .and_then(|dt| extract_std_result(dt, exporter.types).map(|(ok, _)| ok))
        .or(command.result.as_ref())
    {
        Some(dt) => {
            let result_semantic_type = has_semantic_type_for_phase(
                dt,
                Phase::Deserialize,
                "v",
                exporter,
                cfg,
                semantic_types_runtime_types,
            );
            rendered_types.render(
                dt,
                if result_semantic_type {
                    Phase::Deserialize
                } else {
                    Phase::Serialize
                },
                Phase::Deserialize,
                exporter,
                cfg,
                semantic_types_runtime_types,
            )?
        }
        None => "void".to_string(),
    };

    Ok((arguments, result))
}

/// Rejects a command whose mock handler could not be typed honestly.
///
/// A [`semantic`](specta_typescript::semantic) rule can give a value one type in the
/// generated bindings and another on the wire, applying a transform in between (a struct
/// field of a rule-backed type is enough — a bare argument does not get one). A mock
/// handler sits on the wire side of that transform, so the type it declares would be a
/// lie, and the transform's output type can't be recovered from the rule. Fail the export
/// rather than emit a binding that lies, like the other export-time validations do.
fn validate_mock_transforms(
    command: &crate::Command,
    exporter: &FrameworkExporter,
    standins: &IpcStandins,
    cfg: &BuilderConfiguration,
    semantic_types_runtime_types: &Types,
) -> Result<(), Error> {
    let reject = |dt: &DataType, phase: Phase, subject: &str| {
        if render_result_transform_for_phase(
            dt,
            phase,
            "v",
            exporter,
            cfg,
            semantic_types_runtime_types,
        )
        .is_some()
        {
            return Err(Error::framework(
                format!(
                    "`Builder::mocks` can't type a mock for command '{}': {subject} is reshaped by a semantic type transform, so the handler wouldn't receive or return the type it declares. Export the mocks without `Builder::semantic_types`, or drop `Builder::mocks`.",
                    command.name.as_ref()
                ),
                "",
            ));
        }

        Ok(())
    };

    for arg in &command.args {
        // A channel's payload is transformed as messages arrive, so either way the handler
        // sees the `Channel<T>` it declares.
        if standins.channel_payload(&arg.ty).is_some() {
            continue;
        }

        reject(
            &arg.ty,
            Phase::Serialize,
            &format!("argument '{}'", arg.name),
        )?;
    }

    if let Some(result) = command.result.as_ref() {
        let (ok, err) = extract_std_result(result, exporter.types)
            .map_or((result, None), |(ok, err)| (ok, Some(err)));

        reject(ok, Phase::Deserialize, "the result")?;

        // Only modes that assume the rejection has the declared error type transform it.
        if let Some(err) = err
            && matches!(
                cfg.error_handling,
                ErrorHandlingMode::Result | ErrorHandlingMode::DataError
            )
        {
            reject(err, Phase::Deserialize, "the error")?;
        }
    }

    Ok(())
}

/// The `mockCommands` installer, which routes each registered Tauri command name to its
/// handler.
fn mock_commands_impl(
    cfg: &BuilderConfiguration,
    accessors: &[Cow<'_, str>],
    jsdoc: bool,
) -> Result<String, Error> {
    let mut out = String::new();
    out.push_str(if jsdoc {
        MOCK_CALL_TYPES_JS
    } else {
        MOCK_CALL_TYPES_TS
    });
    out.push('\n');
    out.push_str(MOCK_COMMANDS_DOC);
    if jsdoc {
        out.push_str("\n *\n * @param {Partial<MockCommandHandlers>} [handlers]");
        out.push_str("\n * @returns {MockCommandsHandle}");
    }
    out.push_str("\n */\n");

    if jsdoc {
        out.push_str("export function mockCommands(handlers = {}) {\n");
    } else {
        out.push_str(
            "export function mockCommands(handlers: Partial<MockCommandHandlers> = {}): MockCommandsHandle {\n",
        );
    }
    out.push_str(if jsdoc {
        MOCK_HANDLER_REGISTRY_IMPL_JS
    } else {
        MOCK_HANDLER_REGISTRY_IMPL_TS
    });
    out.push_str(if jsdoc {
        "    /** @type {MockCall[]} */\n    const calls = [];\n"
    } else {
        "    const calls: MockCall[] = [];\n"
    });
    out.push_str("    __TAURI_MOCK_IPC((cmd, args) => {\n");
    out.push_str("        switch (cmd) {\n");

    for (command, accessor) in cfg.commands.iter().zip(accessors) {
        let access = js_member_access("mockHandlers", accessor);
        // The recorded name is the accessor, not the Tauri command name, so a test can
        // assert against the same name it uses for `commands`.
        let command_name = resolve_tauri_command_name(cfg.plugin_name, command.name.as_ref());
        out.push_str("            case ");
        write_js_string_literal(&mut out, &command_name);
        out.push_str(": calls.push({ command: ");
        write_js_string_literal(&mut out, accessor);
        out.push_str(", args }); return mockCommandHandler(");
        out.push_str(&access);
        out.push_str(", ");
        write_js_string_literal(&mut out, &command_name);
        out.push_str(", args);\n");
    }

    // Record before dispatching, so a call that fails is still part of the history. A
    // command the bindings don't generate has no accessor to record, so it keeps the raw
    // Tauri command name the frontend passed to `invoke`.
    out.push_str("            default:\n");
    out.push_str("                calls.push({ command: cmd, args });\n");
    out.push_str(
        "                throw new Error(`No mock handler registered for command '${cmd}'`);\n",
    );
    out.push_str("        }\n");
    out.push_str("    }, { shouldMockEvents: true });\n");
    // Frozen so `handle.calls = []` can't silently orphan the array the installed
    // callback keeps appending to. The array itself stays mutable: it is the history.
    out.push_str(
        "    return Object.freeze({\n        calls,\n        clear: () => {\n            calls.length = 0;\n        },\n    });\n",
    );
    out.push_str("}\n");

    Ok(out)
}

fn runtime_scope_name(
    jsdoc: bool,
    layout: Layout,
    ndt: &NamedDataType,
) -> Option<Cow<'static, str>> {
    match (jsdoc, layout) {
        (_, Layout::FlatFile) | (true, Layout::ModulePrefixedName) => Some(ndt.name.clone()),
        (false, Layout::ModulePrefixedName) => Some(Cow::Owned(format!(
            "{}_{}",
            ndt.module_path.replace("::", "_"),
            ndt.name
        ))),
        (_, Layout::Namespaces) => Some(
            ndt.module_path
                .split("::")
                .next()
                .filter(|module| !module.is_empty())
                .map_or_else(|| ndt.name.clone(), |module| Cow::Owned(module.to_owned())),
        ),
        (_, Layout::Files) => ndt.module_path.is_empty().then(|| ndt.name.clone()),
    }
}

/// Applies `specta_serde` format + also remaps `DataType`'s and does other transformations!
#[derive(Debug, Clone)]
struct SpectaFormat {
    disable_serde_phases: bool,
    semantic_types: Option<semantic::Configuration>,
    /// Whether the unused `std` `Result` definition has to be dropped from the graph.
    hide_std_result: bool,
    /// `None` unless bigints are cast to `number`. Walking the type graph with no rule to
    /// apply only costs time, so leaving it out keeps the default export from paying for it.
    bigint_rules: Option<&'static BigintRules>,
}

impl SpectaFormat {
    fn new(cfg: &BuilderConfiguration) -> Self {
        Self {
            disable_serde_phases: cfg.disable_serde_phases,
            semantic_types: cfg.semantic_types.clone(),
            hide_std_result: !std_result_is_used(cfg, &cfg.types),
            bigint_rules: cfg.dangerously_cast_bigints_to_number.then(bigint_rules),
        }
    }
}

impl Format for SpectaFormat {
    fn map_types<'a>(&'a self, types: &'a Types) -> Result<Cow<'a, Types>, specta::FormatError> {
        let mut types = if self.disable_serde_phases {
            specta_serde::Format.map_types(types)
        } else {
            specta_serde::PhasesFormat.map_types(types)
        }?;

        // The stand-ins are dropped from the formatted graph rather than from a copy of
        // the input graph, which keeps an export from cloning the whole `Types`
        // collection. Both serde passes hand back an owned graph (so this never clones),
        // and neither rewrites these definitions - they carry no serde attributes -, so
        // hiding them afterwards renders the same output.
        let hide_std_result = self.hide_std_result;
        types.to_mut().for_each_named_mut(|ndt| {
            if is_ipc_standin(ndt) || (hide_std_result && is_result_ndt(ndt)) {
                ndt.ty = None;
            }
        });

        Ok(match (&self.semantic_types, self.bigint_rules) {
            (Some(semantic_types), Some(rules)) => {
                let mut types = semantic_types.apply_types(&types).into_owned();
                cast_bigints(&mut types, rules);
                Cow::Owned(types)
            }
            (Some(semantic_types), None) => {
                Cow::Owned(semantic_types.apply_types(&types).into_owned())
            }
            (None, Some(rules)) => {
                cast_bigints(types.to_mut(), rules);
                types
            }
            (None, None) => types,
        })
    }

    fn map_type<'a>(
        &'a self,
        types: &'a Types,
        dt: &'a DataType,
    ) -> Result<Cow<'a, DataType>, specta::FormatError> {
        // `specta_serde` only rewrites and validates what serde attributes describe, and
        // those live on structs, enums and the named types they reference. A datatype
        // built from primitives, lists, maps, tuples and nullables therefore cannot be
        // affected, and the exporter asks for one of these per field and per command
        // argument, so skipping the pass keeps that walk off the hot path. A remap rule
        // can still match inside, so the remapper is applied on its own when one does.
        if is_serde_inert(dt) {
            return Ok(match self.bigint_rules {
                Some(rules) if contains_bigint(dt, rules) => {
                    let mut dt = dt.clone();
                    cast_bigint(&mut dt, rules);
                    Cow::Owned(dt)
                }
                _ => Cow::Borrowed(dt),
            });
        }

        // The phase pass rewrites an inline reference by selecting a phase wrapper out of
        // its payload, and clones the payload to do it. A payload built only from
        // primitives (the inlined `String`, `Vec<T>` and `HashMap<K, V>` definitions)
        // cannot hold a wrapper, so the pass would return it unchanged. Skipping it for
        // those keeps the clone and the comparison that follows off the hot path; the
        // bigint remap below still applies.
        let dt = if self.disable_serde_phases {
            specta_serde::Format.map_type(types, dt)?
        } else if is_inlined_serde_inert(dt) {
            Cow::Borrowed(dt)
        } else {
            specta_serde::PhasesFormat.map_type(types, dt)?
        };

        // `cast_bigint` rewrites a node in place, so the clone it needs is only paid
        // for a datatype that actually contains a bigint. Without the check, every
        // non-inert field would copy its whole subtree for a walk that changes
        // nothing, which is most of the render's allocations.
        Ok(match self.bigint_rules {
            Some(rules) if contains_bigint(&dt, rules) => {
                let mut dt = dt.into_owned();
                cast_bigint(&mut dt, rules);
                Cow::Owned(dt)
            }
            _ => dt,
        })
    }

    /// `map_types` finishes every declaration: both serde passes do, and the
    /// stand-in removal and bigint cast above cover every declaration too. The
    /// per-node walk would only repeat the serde rewrite on each field.
    fn map_types_formats_declarations(&self) -> bool {
        if self.disable_serde_phases {
            specta_serde::Format.map_types_formats_declarations()
        } else {
            specta_serde::PhasesFormat.map_types_formats_declarations()
        }
    }
}

/// The definitions the BigInt-style integers are matched against and replaced with.
///
/// They are the same for every export, and building them resolves two type definitions
/// into a throwaway `Types` collection, so they are built once per process.
#[derive(Debug)]
struct BigintRules {
    /// The `specta_typescript::Number` definition every integer is replaced with.
    number: DataType,
    /// The `specta_typescript::BigInt` definition, matched like the primitives.
    bigint: DataType,
}

fn bigint_rules() -> &'static BigintRules {
    static RULES: OnceLock<BigintRules> = OnceLock::new();

    RULES.get_or_init(|| {
        // Creating a virtual `Types` here is a bad pattern but given we know Specta doesn't use it, it's safe.
        let mut types = Types::default();
        BigintRules {
            number: <specta_typescript::Number as Type>::definition(&mut types),
            bigint: <specta_typescript::BigInt as Type>::definition(&mut types),
        }
    })
}

/// Whether `dt` is one of the integers a TypeScript `number` is rendered for.
fn is_bigint(dt: &DataType, rules: &BigintRules) -> bool {
    match dt {
        DataType::Primitive(primitive) => matches!(
            primitive,
            Primitive::usize
                | Primitive::isize
                | Primitive::u64
                | Primitive::i64
                | Primitive::u128
                | Primitive::i128
        ),
        DataType::Reference(Reference::Opaque(_)) => dt == &rules.bigint,
        _ => false,
    }
}

/// Replace every BigInt-style integer in `dt` with the `number` definition, in place.
///
/// This is `specta_util::Remapper`'s crawl with its rules baked in: a node is matched
/// before its children are visited, and a replacement is an opaque reference with nothing
/// below it, so a match ends the walk down that branch. Doing the substitution directly
/// avoids the remapper's per-node rule bookkeeping and its copy of the whole graph.
fn cast_bigint(dt: &mut DataType, rules: &BigintRules) {
    if is_bigint(dt, rules) {
        *dt = rules.number.clone();
        return;
    }

    match dt {
        DataType::Primitive(_)
        | DataType::Generic(_)
        | DataType::Reference(Reference::Opaque(_)) => {}
        DataType::List(list) => cast_bigint(&mut list.ty, rules),
        DataType::Map(map) => {
            cast_bigint(map.key_ty_mut(), rules);
            cast_bigint(map.value_ty_mut(), rules);
        }
        DataType::Struct(s) => cast_bigint_fields(&mut s.fields, rules),
        DataType::Enum(e) => {
            for (_, variant) in &mut e.variants {
                cast_bigint_fields(&mut variant.fields, rules);
            }
        }
        DataType::Tuple(tuple) => {
            for dt in &mut tuple.elements {
                cast_bigint(dt, rules);
            }
        }
        DataType::Nullable(dt) => cast_bigint(dt, rules),
        DataType::Intersection(types) => {
            for dt in types {
                cast_bigint(dt, rules);
            }
        }
        DataType::Reference(Reference::Named(reference)) => match &mut reference.inner {
            NamedReferenceType::Recursive(_) => {}
            NamedReferenceType::Inline { dt, .. } => cast_bigint(dt, rules),
            NamedReferenceType::Reference { generics, .. } => {
                for (_, dt) in generics {
                    cast_bigint(dt, rules);
                }
            }
        },
    }
}

fn cast_bigint_fields(fields: &mut Fields, rules: &BigintRules) {
    match fields {
        Fields::Unit => {}
        Fields::Unnamed(fields) => {
            for field in &mut fields.fields {
                if let Some(dt) = &mut field.ty {
                    cast_bigint(dt, rules);
                }
            }
        }
        Fields::Named(fields) => {
            for (_, field) in &mut fields.fields {
                if let Some(dt) = &mut field.ty {
                    cast_bigint(dt, rules);
                }
            }
        }
    }
}

/// Replace the bigints in every definition in `types`, including generic defaults, in place.
fn cast_bigints(types: &mut Types, rules: &BigintRules) {
    types.for_each_named_mut(|ndt| {
        // `to_mut` copies the parameter list, so only a type that declares a default pays
        // for it; a definition of a bare `T` or `U` has no type to remap.
        if ndt.generics.iter().any(|generic| generic.default.is_some()) {
            for generic in ndt.generics.to_mut() {
                if let Some(default) = &mut generic.default {
                    cast_bigint(default, rules);
                }
            }
        }
        if let Some(dt) = &mut ndt.ty {
            cast_bigint(dt, rules);
        }
    });
}

/// Whether a bigint appears anywhere inside `dt`.
///
/// Rules match nodes structurally, so a subtree no rule matches would be walked and
/// cloned for nothing. This follows the same shapes as [`cast_bigint`].
fn contains_bigint(dt: &DataType, rules: &BigintRules) -> bool {
    if is_bigint(dt, rules) {
        return true;
    }

    match dt {
        DataType::Primitive(_)
        | DataType::Generic(_)
        | DataType::Reference(Reference::Opaque(_)) => false,
        DataType::List(list) => contains_bigint(&list.ty, rules),
        DataType::Map(map) => {
            contains_bigint(map.key_ty(), rules) || contains_bigint(map.value_ty(), rules)
        }
        DataType::Struct(s) => fields_contain_bigint(&s.fields, rules),
        DataType::Enum(e) => e
            .variants
            .iter()
            .any(|(_, variant)| fields_contain_bigint(&variant.fields, rules)),
        DataType::Tuple(tuple) => tuple.elements.iter().any(|dt| contains_bigint(dt, rules)),
        DataType::Nullable(dt) => contains_bigint(dt, rules),
        DataType::Intersection(types) => types.iter().any(|dt| contains_bigint(dt, rules)),
        DataType::Reference(Reference::Named(reference)) => match &reference.inner {
            NamedReferenceType::Recursive(_) => false,
            NamedReferenceType::Inline { dt, .. } => contains_bigint(dt, rules),
            NamedReferenceType::Reference { generics, .. } => {
                generics.iter().any(|(_, dt)| contains_bigint(dt, rules))
            }
        },
    }
}

fn fields_contain_bigint(fields: &Fields, rules: &BigintRules) -> bool {
    match fields {
        Fields::Unit => false,
        Fields::Unnamed(fields) => fields
            .fields
            .iter()
            .filter_map(|field| field.ty.as_ref())
            .any(|dt| contains_bigint(dt, rules)),
        Fields::Named(fields) => fields
            .fields
            .iter()
            .filter_map(|(_, field)| field.ty.as_ref())
            .any(|dt| contains_bigint(dt, rules)),
    }
}

/// Whether `specta_serde` can neither rewrite nor reject `dt`.
///
/// The serde passes read attributes off structs and enums, so they only have work to do
/// where such a datatype appears. Everything below recurses into shapes that cannot carry
/// attributes themselves; named and inline references are left out because resolving them
/// is exactly what the pass does.
fn is_serde_inert(dt: &DataType) -> bool {
    match dt {
        DataType::Primitive(_) => true,
        DataType::List(list) => is_serde_inert(&list.ty),
        DataType::Map(map) => is_serde_inert(map.key_ty()) && is_serde_inert(map.value_ty()),
        DataType::Nullable(inner) => is_serde_inert(inner),
        DataType::Tuple(tuple) => tuple.elements.iter().all(is_serde_inert),
        DataType::Intersection(types) => types.iter().all(is_serde_inert),
        DataType::Struct(_) | DataType::Enum(_) | DataType::Generic(_) | DataType::Reference(_) => {
            false
        }
    }
}

/// Whether `dt` is an inline reference whose payload serde cannot rewrite.
///
/// The phase pass exists for a payload that holds a phase wrapper, so an inline payload
/// made only of primitives and containers of primitives has nothing for it to select.
fn is_inlined_serde_inert(dt: &DataType) -> bool {
    match dt {
        DataType::Reference(Reference::Named(reference)) => match &reference.inner {
            NamedReferenceType::Inline { dt, .. } => is_serde_inert(dt),
            NamedReferenceType::Reference { .. } | NamedReferenceType::Recursive(_) => false,
        },
        _ => false,
    }
}

fn extract_std_result<'a>(
    dt: &'a DataType,
    types: &'a Types,
) -> Option<(&'a DataType, &'a DataType)> {
    if let DataType::Reference(Reference::Named(r)) = dt
        && let Some(ndt) = types.get(r)
        && is_result_ndt(ndt)
        && let NamedReferenceType::Reference { generics, .. } = &r.inner
        && let [(_, ok), (_, err), ..] = generics.as_slice()
    {
        return Some((ok, err));
    }

    None
}

/// Whether anything still references the `std` `Result` definition once command results
/// are flattened into their `Ok`/`Err` arms.
///
/// Tauri's derives register the definition for every command result, but the bindings keep
/// only the two arms, so an unreferenced `Result` would be exported as a type the frontend
/// never sees. `SpectaFormat` drops the definition when this is `false`.
fn std_result_is_used(cfg: &BuilderConfiguration, types: &Types) -> bool {
    cfg.commands.iter().any(|command| {
        command
            .args
            .iter()
            .any(|arg| datatype_contains_std_result(&arg.ty, types))
            || command.result.as_ref().is_some_and(|dt| {
                if let Some((ok, err)) = extract_std_result(dt, types) {
                    datatype_contains_std_result(ok, types)
                        || datatype_contains_std_result(err, types)
                } else {
                    datatype_contains_std_result(dt, types)
                }
            })
    }) || cfg
        .events
        .values()
        .any(|(_, r)| datatype_contains_std_result(&DataType::Reference(r.clone()), types))
        || types.iter_unsorted().any(|ndt| {
            if is_result_ndt(ndt) {
                false
            } else {
                ndt.ty
                    .as_ref()
                    .is_some_and(|dt| datatype_contains_std_result(dt, types))
            }
        })
}

fn datatype_contains_std_result(dt: &DataType, types: &Types) -> bool {
    match dt {
        DataType::Primitive(_) | DataType::Generic(_) => false,
        DataType::List(list) => datatype_contains_std_result(&list.ty, types),
        DataType::Map(map) => {
            datatype_contains_std_result(map.key_ty(), types)
                || datatype_contains_std_result(map.value_ty(), types)
        }
        DataType::Struct(s) => fields_contain_std_result(&s.fields, types),
        DataType::Enum(e) => e
            .variants
            .iter()
            .any(|(_, variant)| fields_contain_std_result(&variant.fields, types)),
        DataType::Tuple(tuple) => tuple
            .elements
            .iter()
            .any(|dt| datatype_contains_std_result(dt, types)),
        DataType::Nullable(dt) => datatype_contains_std_result(dt, types),
        DataType::Intersection(dts) => dts.iter().any(|dt| datatype_contains_std_result(dt, types)),
        DataType::Reference(Reference::Named(r)) => {
            let generic_contains_result = match &r.inner {
                NamedReferenceType::Reference { generics, .. } => generics
                    .iter()
                    .any(|(_, dt)| datatype_contains_std_result(dt, types)),
                NamedReferenceType::Inline { dt, .. } => datatype_contains_std_result(dt, types),
                NamedReferenceType::Recursive(_) => false,
            };

            generic_contains_result || types.get(r).is_some_and(is_result_ndt)
        }
        DataType::Reference(Reference::Opaque(_)) => false,
    }
}

fn datatype_can_be_null(dt: &DataType, types: &Types) -> bool {
    datatype_can_be_null_with_generics(dt, types, &[])
}

fn datatype_can_be_null_with_generics(
    dt: &DataType,
    types: &Types,
    generic_scopes: &[&[(specta::datatype::Generic, DataType)]],
) -> bool {
    match dt {
        DataType::Nullable(_) => true,
        DataType::Tuple(tuple) => tuple.elements.is_empty(),
        DataType::Struct(s) => fields_can_be_null(&s.fields, types, generic_scopes),
        DataType::Enum(e) => {
            let all_variants_untagged = e.attributes.contains_key("serde:container:untagged");
            e.variants.iter().any(|(_, variant)| {
                !variant.skip
                    && (all_variants_untagged
                        || variant.attributes.contains_key("serde:variant:untagged"))
                    && fields_can_be_null(&variant.fields, types, generic_scopes)
            })
        }
        DataType::Generic(generic) => generic_scopes
            .iter()
            .enumerate()
            .rev()
            .find_map(|(scope_index, scope)| {
                scope
                    .iter()
                    .find(|(candidate, _)| candidate == generic)
                    .map(|(_, dt)| (scope_index, dt))
            })
            .is_none_or(|(scope_index, dt)| {
                datatype_can_be_null_with_generics(dt, types, &generic_scopes[..scope_index])
            }),
        DataType::Reference(Reference::Named(r)) => match &r.inner {
            NamedReferenceType::Inline { dt, .. } => {
                datatype_can_be_null_with_generics(dt, types, generic_scopes)
            }
            NamedReferenceType::Reference { generics, .. } => types
                .get(r)
                .and_then(|ndt| ndt.ty.as_ref())
                .is_some_and(|dt| {
                    let mut scopes = generic_scopes.to_vec();
                    scopes.push(generics);
                    datatype_can_be_null_with_generics(dt, types, &scopes)
                }),
            NamedReferenceType::Recursive(_) => false,
        },
        DataType::Primitive(Primitive::f16 | Primitive::f32 | Primitive::f64 | Primitive::f128) => {
            true
        }
        DataType::Intersection(dts) => {
            dts.is_empty()
                || dts
                    .iter()
                    .all(|dt| datatype_can_be_null_with_generics(dt, types, generic_scopes))
        }
        DataType::Primitive(_) | DataType::List(_) | DataType::Map(_) => false,
        DataType::Reference(Reference::Opaque(_)) => true,
    }
}

fn fields_can_be_null(
    fields: &Fields,
    types: &Types,
    generic_scopes: &[&[(specta::datatype::Generic, DataType)]],
) -> bool {
    match fields {
        Fields::Unit => true,
        Fields::Unnamed(fields) if fields.fields.len() == 1 => fields.fields[0]
            .ty
            .as_ref()
            .is_none_or(|dt| datatype_can_be_null_with_generics(dt, types, generic_scopes)),
        Fields::Unnamed(_) | Fields::Named(_) => false,
    }
}

fn fields_contain_std_result(fields: &Fields, types: &Types) -> bool {
    match fields {
        Fields::Unit => false,
        Fields::Unnamed(fields) => fields
            .fields
            .iter()
            .filter_map(|field| field.ty.as_ref())
            .any(|dt| datatype_contains_std_result(dt, types)),
        Fields::Named(fields) => fields
            .fields
            .iter()
            .filter_map(|(_, field)| field.ty.as_ref())
            .any(|dt| datatype_contains_std_result(dt, types)),
    }
}

fn is_result_ndt(ndt: &NamedDataType) -> bool {
    ndt.name == "Result" && matches!(&*ndt.module_path, "std::result" | "core::result")
}

/// Whether `ndt` is the stand-in Tauri derives for `tauri::ipc::Channel`.
fn is_channel_ndt(ndt: &NamedDataType) -> bool {
    ndt.name == "TAURI_CHANNEL" && ndt.module_path.starts_with("tauri::")
}

/// The stand-in definitions Tauri's derives register for its IPC types, resolved once per
/// export.
///
/// Every command argument and result is checked against them several times, and going
/// through `Types::get` hashes the reference and compares its name and module path on
/// each check. Resolving the definitions up front turns a check into a comparison of the
/// reference's identity, and a graph without them short-circuits on `None` before it even
/// looks at the datatype.
#[derive(Debug, Default)]
struct IpcStandins {
    request: Option<Reference>,
    response: Option<Reference>,
    channel: Option<Reference>,
}

impl IpcStandins {
    /// Find the stand-ins in an already formatted graph.
    ///
    /// The definitions are hidden by [`SpectaFormat::map_types`] - their `ty` is dropped so
    /// they are never exported - but they stay in the collection, which is where the
    /// reference to each one comes from. Their identity is what the checks below compare.
    fn find(types: &Types) -> Self {
        let mut standins = Self::default();
        for (reference, ndt) in types.iter_references() {
            let slot = match ndt.name.as_ref() {
                "TAURI_REQUEST" => &mut standins.request,
                "TAURI_RESPONSE" => &mut standins.response,
                _ if is_channel_ndt(ndt) => &mut standins.channel,
                _ => continue,
            };
            if slot.is_none() && ndt.module_path.starts_with("tauri::") {
                *slot = Some(Reference::Named(reference));
            }
        }
        standins
    }

    /// Whether `dt` is the raw IPC request stand-in.
    fn is_request(&self, dt: &DataType) -> bool {
        is_reference_to(dt, self.request.as_ref())
    }

    /// Whether `dt` is the raw IPC response stand-in.
    fn is_response(&self, dt: &DataType) -> bool {
        is_reference_to(dt, self.response.as_ref())
    }

    /// Whether `dt` is a `Channel`.
    fn is_channel(&self, dt: &DataType) -> bool {
        is_reference_to(dt, self.channel.as_ref())
    }

    /// The payload type of the `Channel` `dt` is, if it names one.
    fn channel_payload<'a>(&self, dt: &'a DataType) -> Option<&'a DataType> {
        if !self.is_channel(dt) {
            return None;
        }
        let DataType::Reference(Reference::Named(reference)) = dt else {
            return None;
        };
        match &reference.inner {
            NamedReferenceType::Reference { generics, .. } => generics.first().map(|(_, dt)| dt),
            NamedReferenceType::Inline { .. } | NamedReferenceType::Recursive(_) => None,
        }
    }
}

/// Whether `dt` refers to the named type `standin` points at.
///
/// Generic arguments are deliberately ignored: they change what the type holds, not which
/// type it is, so a `Channel<i32>` and a `Channel<String>` both match the `Channel`
/// stand-in.
fn is_reference_to(dt: &DataType, standin: Option<&Reference>) -> bool {
    match (dt, standin) {
        (DataType::Reference(reference), Some(standin)) => reference.ty_eq(standin),
        _ => false,
    }
}

/// Whether `ndt` is one of the stand-in definitions Tauri's derives register for its IPC
/// types.
///
/// They describe how Tauri passes a whole request in, serializes a bare response, or hands
/// out a channel, not a type the frontend sees, so the bindings render them as
/// `InvokeArgs`/`unknown`/`Channel<T>` instead. Tauri v3 gives them opaque bodies, which
/// no exporter can render, so they are dropped here rather than exported. `TAURI_CHANNEL`
/// keeps `TSend` in the named reference's generics, so hiding only its body still lets
/// `Channel<T>` be rendered from the use site.
fn is_ipc_standin(ndt: &NamedDataType) -> bool {
    matches!(
        ndt.name.as_ref(),
        "TAURI_CHANNEL" | "TAURI_REQUEST" | "TAURI_RESPONSE"
    ) && ndt.module_path.starts_with("tauri::")
}

/// Where a `Channel` was found in a position Tauri can't use it.
enum ChannelSite<'a> {
    /// The channel is nested in this named type's definition.
    NamedType(&'a NamedDataType),
    /// The channel is nested in a command or event signature without an intervening
    /// named type.
    Signature,
}

/// Walk `dt` looking for a `Channel` reference that is not the root datatype.
///
/// Named references are resolved through `types` so a channel reached through another
/// struct or alias is caught. `owner` is the named type whose body is being walked, so the
/// error can point at it. `visited` holds the addresses of named type bodies that were
/// already walked, which keeps recursive type definitions finite.
fn find_nested_channel<'a>(
    dt: &DataType,
    types: &'a Types,
    owner: Option<&'a NamedDataType>,
    visited: &mut BTreeSet<usize>,
) -> Option<ChannelSite<'a>> {
    match dt {
        DataType::Primitive(_) | DataType::Generic(_) => None,
        DataType::List(list) => find_nested_channel(&list.ty, types, owner, visited),
        DataType::Map(map) => find_nested_channel(map.key_ty(), types, owner, visited)
            .or_else(|| find_nested_channel(map.value_ty(), types, owner, visited)),
        DataType::Struct(s) => fields_nested_channel(&s.fields, types, owner, visited),
        DataType::Enum(e) => e
            .variants
            .iter()
            .find_map(|(_, variant)| fields_nested_channel(&variant.fields, types, owner, visited)),
        DataType::Tuple(tuple) => tuple
            .elements
            .iter()
            .find_map(|dt| find_nested_channel(dt, types, owner, visited)),
        DataType::Nullable(dt) => find_nested_channel(dt, types, owner, visited),
        DataType::Intersection(parts) => parts
            .iter()
            .find_map(|dt| find_nested_channel(dt, types, owner, visited)),
        DataType::Reference(Reference::Opaque(_)) => None,
        DataType::Reference(Reference::Named(r)) => {
            let ndt = types.get(r)?;
            if is_channel_ndt(ndt) {
                return Some(owner.map_or(ChannelSite::Signature, ChannelSite::NamedType));
            }

            match &r.inner {
                NamedReferenceType::Recursive(_) => None,
                NamedReferenceType::Inline { dt, .. } => {
                    find_nested_channel(dt, types, owner, visited)
                }
                NamedReferenceType::Reference { generics, .. } => generics
                    .iter()
                    .find_map(|(_, dt)| find_nested_channel(dt, types, owner, visited))
                    .or_else(|| nested_channel_in_named_type(ndt, types, visited)),
            }
        }
    }
}

/// Walk a named type's body for a nested channel, skipping bodies that were already seen.
fn nested_channel_in_named_type<'a>(
    ndt: &'a NamedDataType,
    types: &'a Types,
    visited: &mut BTreeSet<usize>,
) -> Option<ChannelSite<'a>> {
    let body = ndt.ty.as_ref()?;
    if !visited.insert(std::ptr::from_ref(ndt).addr()) {
        return None;
    }
    find_nested_channel(body, types, Some(ndt), visited)
}

fn fields_nested_channel<'a>(
    fields: &Fields,
    types: &'a Types,
    owner: Option<&'a NamedDataType>,
    visited: &mut BTreeSet<usize>,
) -> Option<ChannelSite<'a>> {
    match fields {
        Fields::Unit => None,
        Fields::Unnamed(fields) => fields
            .fields
            .iter()
            .filter_map(|field| field.ty.as_ref())
            .find_map(|dt| find_nested_channel(dt, types, owner, visited)),
        Fields::Named(fields) => fields
            .fields
            .iter()
            .filter_map(|(_, field)| field.ty.as_ref())
            .find_map(|dt| find_nested_channel(dt, types, owner, visited)),
    }
}

/// Reject `Channel`s that aren't the whole command argument or result.
fn validate_channel_placement(
    cfg: &BuilderConfiguration,
    standins: &IpcStandins,
    types: &Types,
) -> Result<(), Error> {
    // Covers events, `Builder::typ`, and command results that are named types: a channel
    // anywhere in a definition renders as an undefined reference name.
    for ndt in types.iter_unsorted() {
        let mut visited = BTreeSet::new();
        if let Some(site) = nested_channel_in_named_type(ndt, types, &mut visited) {
            return Err(channel_nested_error(site, ""));
        }
    }

    for command in cfg.commands.iter() {
        for arg in &command.args {
            validate_channel_signature_datatype(
                &arg.ty,
                standins,
                types,
                &format!(
                    "argument '{}' of command '{}'",
                    arg.name,
                    command.name.as_ref()
                ),
            )?;
        }
        if let Some(dt) = command.result.as_ref() {
            validate_channel_signature_datatype(
                dt,
                standins,
                types,
                &format!("the result of command '{}'", command.name.as_ref()),
            )?;
        }
    }

    // Event payloads are exported as plain types, so a channel at their root is just as
    // invalid as a channel nested in one.
    for (name, (_, reference)) in cfg.events.iter() {
        validate_channel_signature_datatype(
            &DataType::Reference(reference.clone()),
            standins,
            types,
            &format!("event '{name}'"),
        )?;
    }

    Ok(())
}

fn validate_channel_signature_datatype(
    dt: &DataType,
    standins: &IpcStandins,
    types: &Types,
    subject: &str,
) -> Result<(), Error> {
    // A channel is allowed as the whole argument or result, but its payload is plain
    // serialized data so a channel can't hide in there either.
    if let Some(payload) = standins.channel_payload(dt) {
        let mut visited = BTreeSet::new();
        if let Some(site) = find_nested_channel(payload, types, None, &mut visited) {
            return Err(channel_nested_error(site, subject));
        }
        return Ok(());
    }

    let mut visited = BTreeSet::new();
    match find_nested_channel(dt, types, None, &mut visited) {
        Some(site) => Err(channel_nested_error(site, subject)),
        None => Ok(()),
    }
}

fn channel_nested_error(site: ChannelSite<'_>, signature_subject: &str) -> Error {
    let subject = match site {
        ChannelSite::NamedType(ndt) => {
            format!("type '{}' defined in {}", ndt.name, ndt.location)
        }
        ChannelSite::Signature => signature_subject.to_string(),
    };

    Error::framework(
        format!(
            "`tauri::ipc::Channel` is nested inside {subject}. A channel must be a direct command argument (or the whole command result), so move it to the top level. To send a channel id inside a payload, use `tauri::ipc::JavaScriptChannelId` and resolve it with `channel_on` instead."
        ),
        "",
    )
}

/// The JavaScript expression that adapts one command argument for the IPC.
///
/// A `Channel` payload is decoded as messages arrive, so the transform is
/// registered on the channel itself: `__TAURI_MAP_CHANNEL` keeps the channel the caller
/// passed (and the callback id Rust addresses) intact on released APIs too. Every other
/// argument is transformed before it is sent.
fn invoke_argument(
    input: &str,
    dt: &DataType,
    exporter: &FrameworkExporter,
    standins: &IpcStandins,
    cfg: &BuilderConfiguration,
    semantic_types_runtime_types: &Types,
    jsdoc: bool,
) -> Option<String> {
    if let Some(payload) = standins.channel_payload(dt) {
        render_result_transform_for_phase(
            payload,
            Phase::Deserialize,
            "v",
            exporter,
            cfg,
            semantic_types_runtime_types,
        )
        .map(|transform| jsdoc_transform(transform, "v", jsdoc))
        .map(|transform| format!("__TAURI_MAP_CHANNEL({input}, (v) => {transform})"))
    } else {
        render_result_transform_for_phase(
            dt,
            Phase::Serialize,
            input,
            exporter,
            cfg,
            semantic_types_runtime_types,
        )
        .map(|transform| jsdoc_transform(transform, input, jsdoc))
    }
}

fn render_result_transform_for_phase(
    dt: &DataType,
    phase: Phase,
    input: &str,
    _exporter: &FrameworkExporter,
    cfg: &BuilderConfiguration,
    semantic_types_runtime_types: &Types,
) -> Option<String> {
    // Only a semantic rule can produce a transform, and the phase selection below exists
    // to feed that rule lookup -- so without semantic types there is nothing to render.
    cfg.semantic_types.as_ref()?;

    // Keep named references so Specta can match registered semantic rules before
    // descending into the type's fields.
    let dt = specta_serde::select_phase_datatype(dt, semantic_types_runtime_types, phase);
    apply_semantic_type_for_phase(&dt, phase, input, semantic_types_runtime_types, cfg)
        .map(|(_, mapped)| mapped)
        .filter(|mapped| mapped != input)
}

fn jsdoc_transform(transform: String, input: &str, jsdoc: bool) -> String {
    if jsdoc {
        transform.replace(&format!(" as typeof {input}"), "")
    } else {
        transform
    }
}

fn result_mapper(
    mode: ErrorHandlingMode,
    ok_transform: Option<String>,
    err_transform: Option<String>,
) -> String {
    match (mode, ok_transform, err_transform) {
        (ErrorHandlingMode::Result | ErrorHandlingMode::ResultUnknown, Some(ok), Some(err)) => {
            format!(
                "(v.status === \"ok\" ? {{ ...v, data: {ok} }} : v.status === \"error\" ? {{ ...v, error: {err} }} : v)"
            )
        }
        (ErrorHandlingMode::Result | ErrorHandlingMode::ResultUnknown, Some(ok), None) => {
            format!("(v.status === \"ok\" ? {{ ...v, data: {ok} }} : v)")
        }
        (ErrorHandlingMode::Result | ErrorHandlingMode::ResultUnknown, None, Some(err)) => {
            format!("(v.status === \"error\" ? {{ ...v, error: {err} }} : v)")
        }
        (ErrorHandlingMode::DataError, Some(ok), Some(err)) => {
            format!("(v.error === null ? {{ ...v, data: {ok} }} : {{ ...v, error: {err} }})")
        }
        (ErrorHandlingMode::DataError, Some(ok), None) => {
            format!("(v.error === null ? {{ ...v, data: {ok} }} : v)")
        }
        (ErrorHandlingMode::DataError, None, Some(err)) => {
            format!("(v.error !== null ? {{ ...v, error: {err} }} : v)")
        }
        (ErrorHandlingMode::Throw, _, _) | (_, None, None) => "v".to_string(),
    }
}

fn result_type(mode: ErrorHandlingMode, ok: &str, err: &str) -> String {
    match mode {
        ErrorHandlingMode::Throw => ok.to_string(),
        ErrorHandlingMode::Result => {
            format!("{{ status: \"ok\"; data: {ok} }} | {{ status: \"error\"; error: {err} }}")
        }
        ErrorHandlingMode::ResultUnknown => {
            format!("{{ status: \"ok\"; data: {ok} }} | {{ status: \"error\"; error: unknown }}")
        }
        ErrorHandlingMode::DataError => {
            format!("{{ data: {ok}; error: null }} | {{ data: null; error: {err} }}")
        }
    }
}

fn has_semantic_type_for_phase(
    dt: &DataType,
    phase: Phase,
    input: &str,
    _exporter: &FrameworkExporter,
    cfg: &BuilderConfiguration,
    semantic_types_runtime_types: &Types,
) -> bool {
    apply_semantic_type_for_phase(dt, phase, input, semantic_types_runtime_types, cfg).is_some()
}

/// Memoises [`render_reference_dt_for_phase`] for one runtime build.
///
/// The same types are rendered several times: an argument for the accessor and again for
/// the mock handler's signature, a result for the call, the JSDoc `@returns` and the mock.
/// Without semantic types the text depends only on the datatype and the serde phase, so
/// earlier renders can be reused. A semantic rule can reshape a type at its use site, which
/// is why that configuration keeps rendering from scratch.
struct RenderedReferences<'a> {
    /// The stand-ins of the graph being rendered, which decide when a reference renders
    /// as something other than its name.
    standins: &'a IpcStandins,
    /// One entry per distinct datatype and phase. Looked up linearly because an export has
    /// few distinct types, and a hit costs a string copy instead of a render. The key is
    /// copied once when inserted rather than once per lookup.
    entries: Vec<(DataType, Phase, String)>,
}

impl<'a> RenderedReferences<'a> {
    fn new(standins: &'a IpcStandins) -> Self {
        Self {
            standins,
            entries: Vec::new(),
        }
    }

    fn render(
        &mut self,
        dt: &DataType,
        serde_phase: Phase,
        semantic_type_phase: Phase,
        exporter: &FrameworkExporter,
        cfg: &BuilderConfiguration,
        semantic_types_runtime_types: &Types,
    ) -> Result<String, Error> {
        let cacheable = cfg.semantic_types.is_none();

        if cacheable
            && let Some((_, _, rendered)) = self
                .entries
                .iter()
                .find(|(cached, phase, _)| *phase == serde_phase && cached == dt)
        {
            return Ok(rendered.clone());
        }

        let rendered = render_reference_dt_for_phase(
            dt,
            serde_phase,
            semantic_type_phase,
            exporter,
            self.standins,
            cfg,
            semantic_types_runtime_types,
        )?;

        if cacheable {
            self.entries
                .push((dt.clone(), serde_phase, rendered.clone()));
        }

        Ok(rendered)
    }
}

fn render_reference_dt_for_phase(
    dt: &DataType,
    serde_phase: Phase,
    semantic_type_phase: Phase,
    exporter: &FrameworkExporter,
    standins: &IpcStandins,
    cfg: &BuilderConfiguration,
    semantic_types_runtime_types: &Types,
) -> Result<String, Error> {
    // A channel is not a value on the wire: everything it carries is serialized by Rust
    // and read by the frontend, like an event's listen side. So its payload takes the
    // serialize phase even on a command argument, whose own value is deserialized by
    // Rust. Otherwise the payload is typed with its deserialize-only serde shape.
    let (serde_phase, semantic_type_phase) = if standins.channel_payload(dt).is_some() {
        (Phase::Serialize, Phase::Deserialize)
    } else {
        (serde_phase, semantic_type_phase)
    };

    let dt = specta_serde::select_phase_datatype(dt, exporter.types, serde_phase);
    let dt = apply_semantic_type_for_phase(
        &dt,
        semantic_type_phase,
        "v",
        semantic_types_runtime_types,
        cfg,
    )
    .and_then(|(dt, _)| dt)
    .unwrap_or(dt);

    render_reference_dt(&dt, exporter, standins)
}

fn apply_semantic_type_for_phase(
    dt: &DataType,
    phase: Phase,
    input: &str,
    types: &Types,
    cfg: &BuilderConfiguration,
) -> Option<(Option<DataType>, String)> {
    let semantic_types = cfg.semantic_types.as_ref()?;
    match phase {
        Phase::Serialize => semantic_types.apply_serialize(types, dt, input),
        Phase::Deserialize => semantic_types.apply_deserialize(types, dt, input),
    }
}

fn semantic_types_runtime_types(cfg: &BuilderConfiguration) -> Result<Option<Types>, Error> {
    if cfg.semantic_types.is_none() {
        return Ok(None);
    }

    let mut types = cfg.types.clone();
    // This graph is the one semantic rules resolve references through, so it drops the
    // same bodies the exported graph does. Tauri v3 gives the stand-ins opaque bodies,
    // which are never rendered and are meaningless to a rule.
    let hide_std_result = !std_result_is_used(cfg, &types);
    types.for_each_named_mut(|ndt| {
        if is_ipc_standin(ndt) || (hide_std_result && is_result_ndt(ndt)) {
            ndt.ty = None;
        }
    });

    let types = if cfg.disable_serde_phases {
        specta_serde::Format.map_types(&types)
    } else {
        specta_serde::PhasesFormat.map_types(&types)
    }
    .map_err(|err| Error::framework("failed to format semantic types runtime types", err))?;

    Ok(Some(types.into_owned()))
}

// Render a `DataType` as a reference (or fallback to inline).
// Also handles Tauri channel references.
fn render_reference_dt(
    dt: &DataType,
    exporter: &FrameworkExporter,
    standins: &IpcStandins,
) -> Result<String, Error> {
    if standins.is_request(dt) {
        return Ok("InvokeArgs".into());
    }
    if standins.is_response(dt) {
        return Ok("unknown".into());
    }
    if standins.is_channel(dt) {
        let generic = match standins.channel_payload(dt) {
            Some(payload) => exporter.reference(payload)?.into(),
            None => Cow::Borrowed("never"),
        };
        return Ok(format!("Channel<{generic}>"));
    }
    exporter.reference(dt)
}

const RESERVED_NDT_NAMES: &[&str] = &[
    "Channel",
    // A type alias shadows the global of the same name for the whole module, and the
    // runtime's types use `Promise` in both exporters.
    "Promise",
    // The renderer emits `Record<string, never>` for an empty struct and
    // `Exclude<string, ...>` for an untagged enum's fallback, so a user type with either
    // name shadows the utility type and the bindings stop compiling (TS2315).
    "Record",
    "Exclude",
    "__TAURI_EVENT",
    "__TAURI_INVOKE",
    "tauriEvents",
    "typedError",
    "makeEvent",
    "__TAURI_MAP_CHANNEL",
];

/// Names only the mocks runtime declares, and so only reserved on an export that
/// [`Builder::mocks`](crate::Builder::mocks) actually emits them for.
const RESERVED_NDT_NAMES_MOCKS_ONLY: &[&str] = &[
    "__TAURI_MOCK_IPC",
    "MockCall",
    "MockCommandHandlers",
    "MockCommandsHandle",
    "mockCommandHandler",
    "mockCommands",
];

/// Names only the TypeScript runtime declares. The JSDoc runtime has no
/// corresponding typedefs, so user types may use them there (and a JSDoc export
/// must not fail over a name it never emits).
const RESERVED_NDT_NAMES_TS_ONLY: &[&str] = &["EventEmit", "EventEmitTo"];

/// Names only the JSDoc runtime's type annotations use. A TypeScript type alias does not
/// shadow a bare generic from `@type {ReturnType<...>}`, and the TypeScript runtime never
/// names `ReturnType`.
const RESERVED_NDT_NAMES_JSDOC_ONLY: &[&str] = &["ReturnType"];

fn is_reserved_ndt_name(name: &str, jsdoc: bool, mocks: bool) -> bool {
    RESERVED_NDT_NAMES.contains(&name)
        || (!jsdoc && RESERVED_NDT_NAMES_TS_ONLY.contains(&name))
        || (jsdoc && RESERVED_NDT_NAMES_JSDOC_ONLY.contains(&name))
        || (mocks && RESERVED_NDT_NAMES_MOCKS_ONLY.contains(&name))
}

/// Rejects a [`Builder::constant`](crate::Builder::constant) key the bindings could not
/// declare.
///
/// The key is part of the public export -- it is what the frontend imports -- so it is
/// emitted verbatim and is neither renamed nor quoted. That means it has to be a valid
/// JavaScript binding name, it must not be one of the runtime names in `emitted`, which are
/// exactly the ones this export declares for its configuration, and it must not shadow a
/// global that emitted runtime code reads, as reported by `shadows_global`.
fn validate_constant_name(
    key: &str,
    emitted: &[Cow<'_, str>],
    shadows_global: impl Fn(&str) -> bool,
) -> Result<(), Error> {
    if !is_js_identifier(key) {
        return Err(Error::framework(
            format!(
                "Constant '{key}' is not a valid JavaScript identifier, so the bindings can't declare it. Rename it to a valid identifier."
            ),
            "",
        ));
    }

    // The same strict-mode set that generated parameter names avoid. A reserved word is a
    // legal object key but not a legal binding, so it cannot follow `export const`.
    if is_reserved_parameter_name(key) {
        return Err(Error::framework(
            format!(
                "Constant '{key}' is a JavaScript reserved word, so the bindings can't declare it. Rename the constant."
            ),
            "",
        ));
    }

    if emitted.iter().any(|name| name.as_ref() == key) {
        return Err(Error::framework(
            format!(
                "Constant '{key}' would collide with the '{key}' the generated runtime declares. Rename the constant so the bindings don't redeclare it."
            ),
            "",
        ));
    }

    if shadows_global(key) {
        return Err(Error::framework(
            format!(
                "Constant '{key}' would shadow the '{key}' global that the generated runtime uses. Rename the constant."
            ),
            "",
        ));
    }

    Ok(())
}

const FRAMEWORK_HEADER: &str =
    "// This file has been generated by Tauri Specta. Do not edit this file manually.";

const TYPED_ERROR_IMPL_TS: &str = r#"async function typedError<T, E>(result: Promise<T>): Promise<{ status: "ok"; data: T } | { status: "error"; error: E }> {
    try {
        return { status: "ok", data: await result };
    } catch (e) {
        if (e instanceof Error) throw e;
        return { status: "error", error: e as any };
    }
}"#;

const TYPED_ERROR_UNKNOWN_IMPL_TS: &str = r#"async function typedError<T, E>(result: Promise<T>): Promise<{ status: "ok"; data: T } | { status: "error"; error: unknown }> {
    try {
        return { status: "ok", data: await result };
    } catch (e) {
        return { status: "error", error: e };
    }
}"#;

const DATA_ERROR_IMPL_TS: &str = r#"async function typedError<T, E>(result: Promise<T>): Promise<{ data: T; error: null } | { data: null; error: E }> {
    try {
        return { data: await result, error: null };
    } catch (e) {
        if (e instanceof Error) throw e;
        return { data: null, error: e as any };
    }
}"#;

const TYPED_ERROR_IMPL_JS: &str = r#"/**
  * @template T
  * @template E
  * @param {Promise<T>} result
  * @returns {Promise<{ status: "ok"; data: T } | { status: "error"; error: E }>}
  */
async function typedError(result) {
    try {
        return { status: "ok", data: await result };
    } catch (e) {
        if (e instanceof Error) throw e;
        return { status: "error", error: /** @type {E} */ (e) };
    }
}"#;

const TYPED_ERROR_UNKNOWN_IMPL_JS: &str = r#"/**
  * @template T
  * @template E
  * @param {Promise<T>} result
  * @returns {Promise<{ status: "ok"; data: T } | { status: "error"; error: unknown }>}
  */
async function typedError(result) {
    try {
        return { status: "ok", data: await result };
    } catch (e) {
        return { status: "error", error: e };
    }
}"#;

const DATA_ERROR_IMPL_JS: &str = r#"/**
  * @template T
  * @template E
  * @param {Promise<T>} result
  * @returns {Promise<{ data: T; error: null } | { data: null; error: E }>}
  */
async function typedError(result) {
    try {
        return { data: await result, error: null };
    } catch (e) {
        if (e instanceof Error) throw e;
        return { data: null, error: /** @type {E} */ (e) };
    }
}"#;

const TYPED_ERROR_ASSERTION_TS: &str = "const _assertTypedErrorFollowsContract: <T, E>(result: Promise<T>) => Promise<any> = typedError;";

const MOCK_CALL_TYPES_TS: &str = r#"/**
 * One command invocation observed by a set of mock handlers.
 *
 * `command` is the `commands` accessor that was called, e.g. `greet`. A command the
 * bindings do not generate has no accessor to record, so it keeps the raw Tauri command
 * name the frontend passed to `invoke` — which is not cased like an accessor. That is why
 * it is `string` rather than a union of accessor names: such a union would be a lie for
 * those calls.
 */
export type MockCall = {
    /**
     * The generated command accessor, e.g. `greet`, or, for a command the bindings don't
     * generate, its raw Tauri command name.
     */
    readonly command: string;
    /**
     * The arguments `invoke` received, not a copy, so it is `unknown`: the generated
     * `commands` accessor passes `{}` for a command with no arguments, and a raw `invoke`
     * can also pass Tauri's array and buffer payload shapes.
     */
    readonly args: unknown;
};

/** The handle `mockCommands` returns for the handlers it installed. */
export type MockCommandsHandle = {
    /**
     * Every call observed since this handle's handlers were installed, oldest first. The
     * array is live, so it keeps growing for as long as those handlers stay installed.
     */
    readonly calls: readonly MockCall[];
    /** Drop the recorded calls. The handlers stay installed. */
    clear(): void;
};
"#;

const MOCK_CALL_TYPES_JS: &str = r#"/**
 * One command invocation observed by a set of mock handlers.
 *
 * `command` is the `commands` accessor that was called, e.g. `greet`. A command the
 * bindings do not generate has no accessor to record, so it keeps the raw Tauri command
 * name the frontend passed to `invoke` — which is not cased like an accessor.
 *
 * @typedef {object} MockCall
 * @property {string} command The generated command accessor, e.g. `greet`, or, for a
 * command the bindings don't generate, its raw Tauri command name.
 * @property {unknown} args The arguments `invoke` received, not a copy; `{}` when the
 * generated `commands` accessor was called without arguments.
 */

/**
 * The handle `mockCommands` returns for the handlers it installed.
 *
 * @typedef {object} MockCommandsHandle
 * @property {readonly MockCall[]} calls Every call observed since this handle's handlers
 * were installed, oldest first. The array is live, so it keeps growing for as long as
 * those handlers stay installed.
 * @property {() => void} clear Drop the recorded calls. The handlers stay installed.
 */
"#;

// Keep the original channel and its IPC callback. One command call gets one mapping,
// so nothing needs to survive the call or be shared between generated modules.
// `handler.call(channel, …)` keeps `this` bound to the channel, as Tauri's `#deliver` does.
// The accessor is non-enumerable (the default) so keys, spread, and JSON are unchanged, and
// configurable like the prototype accessor it shadows, so spies and redefinition still work.
const MAP_CHANNEL_IMPL_TS: &str = r#"function __TAURI_MAP_CHANNEL<T>(channel: Channel<T>, transform: (value: any) => T): Channel<T> {
    let handler = channel.onmessage;
    channel.onmessage = (value: any) => handler.call(channel, transform(value));
    // Expose the caller's handler. A frozen or sealed channel refuses this and keeps the wrapper.
    Reflect.defineProperty(channel, "onmessage", { configurable: true, get: () => handler, set: (h) => { handler = h; } });
    return channel;
}
"#;

const MAP_CHANNEL_IMPL_JS: &str = r#"/**
 * @template T
 * @param {Channel<T>} channel
 * @param {(value: any) => T} transform
 * @returns {Channel<T>}
 */
function __TAURI_MAP_CHANNEL(channel, transform) {
    let handler = channel.onmessage;
    channel.onmessage = (value) => handler.call(channel, transform(value));
    // Expose the caller's handler. A frozen or sealed channel refuses this and keeps the wrapper.
    Reflect.defineProperty(channel, "onmessage", { configurable: true, get: () => handler, set: (h) => { handler = h; } });
    return channel;
}
"#;

const MOCK_COMMANDS_DOC: &str = r#"/**
 * Install typed mock handlers for the generated commands.
 *
 * Handlers are installed through `@tauri-apps/api/mocks`'s `mockIPC`, so the application
 * under test keeps importing the real `commands` object and still runs the result transform
 * and channel mapping the bindings wrap around each call.
 *
 * A handler receives the command's arguments and returns its success value; throw (or
 * return a rejected promise) to make the command fail. A command with no handler rejects
 * with an error rather than resolving `undefined`, so a test can't pass by accident.
 *
 * The returned handle records every call these handlers observe, so a test can assert
 * what was invoked:
 *
 * ```ts
 * const calls = mockCommands({ greet: ({ myName }) => `Hello, ${myName}!` });
 * await commands.greet("Brendan");
 * expect(calls.calls).toEqual([{ command: "greet", args: { myName: "Brendan" } }]);
 * ```
 *
 * `calls` is the live history, oldest first, and grows for as long as these handlers stay
 * installed. Each entry holds the `commands` accessor that was called and the arguments
 * `invoke` received — not a copy, and not narrowed to an object, since a raw `invoke` may
 * pass Tauri's array or buffer payload shapes. `clear()` empties it without uninstalling
 * anything. Every call is recorded before it is dispatched, including one that fails
 * because it has no handler or because its handler throws. A command the bindings do not
 * generate is recorded under its raw Tauri command name, since it has no `commands`
 * accessor.
 *
 * Calling `mockCommands` again installs a fresh set of handlers and returns a fresh handle
 * with an empty history; the previous handle keeps its calls but stops growing.
 *
 * Tauri's event mocking is enabled as part of the install (`shouldMockEvents`), so
 * `events` and `tauriEvents` keep working under test without a second installer fighting
 * this one, and the event plugin's internal invokes never reach the record. Note that
 * Tauri's own mock does not implement `emitTo`, which resolves without reaching any
 * listener. Call `clearMocks` from `@tauri-apps/api/mocks` between tests; it uninstalls
 * the handlers but leaves a handle's history alone."#;

const MOCK_HANDLER_REGISTRY_IMPL_TS: &str = r#"    // A copy with no prototype, so a command named after an `Object.prototype` member
    // (`toString`, `constructor`, …) reports that it is unregistered instead of calling
    // whatever the prototype happens to provide.
    const mockHandlers: Partial<MockCommandHandlers> = Object.create(null);
    Object.assign(mockHandlers, handlers);
"#;

const MOCK_HANDLER_REGISTRY_IMPL_JS: &str = r#"    // A copy with no prototype, so a command named after an `Object.prototype` member
    // (`toString`, `constructor`, …) reports that it is unregistered instead of calling
    // whatever the prototype happens to provide.
    /** @type {Partial<MockCommandHandlers>} */
    const mockHandlers = Object.create(null);
    Object.assign(mockHandlers, handlers);
"#;

const MOCK_COMMAND_HANDLER_IMPL_TS: &str = r#"function mockCommandHandler(handler: ((args: any) => unknown) | undefined, name: string, args: unknown): unknown {
    if (handler === undefined) throw new Error(`No mock handler registered for command '${name}'`);
    return handler(args);
}"#;

const MOCK_COMMAND_HANDLER_IMPL_JS: &str = r#"/**
 * @param {((args: any) => unknown) | undefined} handler
 * @param {string} name
 * @param {unknown} args
 * @returns {unknown}
 */
function mockCommandHandler(handler, name, args) {
    if (handler === undefined) throw new Error(`No mock handler registered for command '${name}'`);
    return handler(args);
}"#;

const MAKE_EVENT_IMPL_TS: &str = r#"type EventEmit<T> = [T] extends [null] ? () => Promise<void> : (payload: T) => Promise<void>;

type EventEmitTo<T> = [T] extends [null] ? (target: __TAURI_EVENT.EventTarget | string) => Promise<void> : (target: __TAURI_EVENT.EventTarget | string, payload: T) => Promise<void>;

function makeEvent<TListen, TEmit = TListen>(name: string, serialize?: (payload: TEmit) => unknown, deserialize?: (payload: any) => TListen) {
    const mapEvent = (cb: __TAURI_EVENT.EventCallback<TListen>) => (event: __TAURI_EVENT.Event<any>) => cb({ ...event, payload: deserialize ? deserialize(event.payload) : event.payload });
    const mapPayload = (payload: TEmit) => serialize ? serialize(payload) : payload;

    const base = {
        listen: (cb: __TAURI_EVENT.EventCallback<TListen>) => __TAURI_EVENT.listen(name, mapEvent(cb)),
        once: (cb: __TAURI_EVENT.EventCallback<TListen>) => __TAURI_EVENT.once(name, mapEvent(cb)),
        emit: ((payload: TEmit) => __TAURI_EVENT.emit(name, mapPayload(payload)) as unknown) as EventEmit<TEmit>,
        emitTo: ((to: __TAURI_EVENT.EventTarget | string, payload: TEmit) => __TAURI_EVENT.emitTo(to, name, mapPayload(payload)) as unknown) as EventEmitTo<TEmit>
    };

    const fn = (target: import("@tauri-apps/api/webview").Webview | import("@tauri-apps/api/window").Window) => ({
        listen: (cb: __TAURI_EVENT.EventCallback<TListen>) => target.listen(name, mapEvent(cb)),
        once: (cb: __TAURI_EVENT.EventCallback<TListen>) => target.once(name, mapEvent(cb)),
        emit: ((payload: TEmit) => target.emit(name, mapPayload(payload)) as unknown) as EventEmit<TEmit>,
        emitTo: ((to: __TAURI_EVENT.EventTarget | string, payload: TEmit) => target.emitTo(to, name, mapPayload(payload)) as unknown) as EventEmitTo<TEmit>
    });

    return Object.assign(fn, base);
}"#;

const MAKE_EVENT_IMPL_JS: &str = r#"/**
 * @template TListen
 * @template [TEmit=TListen]
 * @param {string} name
 * @param {(payload: TEmit) => unknown} [serialize]
 * @param {(payload: any) => TListen} [deserialize]
 */
function makeEvent(name, serialize, deserialize) {
    /**
     * @param {__TAURI_EVENT.EventCallback<TListen>} cb
     * @returns {(event: __TAURI_EVENT.Event<any>) => void}
     */
    const mapEvent = (cb) => (event) => cb({ ...event, payload: deserialize ? deserialize(event.payload) : event.payload });
    /** @param {TEmit} payload */
    const mapPayload = (payload) => serialize ? serialize(payload) : payload;

    const base = {
        /** @param {__TAURI_EVENT.EventCallback<TListen>} cb */
        listen: (cb) => __TAURI_EVENT.listen(name, mapEvent(cb)),
        /** @param {__TAURI_EVENT.EventCallback<TListen>} cb */
        once: (cb) => __TAURI_EVENT.once(name, mapEvent(cb)),
        /**
         * A unit payload takes no argument, matching `EventEmit`, while the optional
         * payload keeps `emit(null)` calls working.
         * @type {TEmit extends null ? (payload?: TEmit) => Promise<void> : (payload: TEmit) => Promise<void>}
         */
        emit: /** @type {any} */ ((/** @type {TEmit} */ payload) => __TAURI_EVENT.emit(name, mapPayload(payload))),
        /**
         * The same null special case applies to `emitTo`'s payload.
         * @type {TEmit extends null ? (target: __TAURI_EVENT.EventTarget | string, payload?: TEmit) => Promise<void> : (target: __TAURI_EVENT.EventTarget | string, payload: TEmit) => Promise<void>}
         */
        emitTo: /** @type {any} */ ((/** @type {__TAURI_EVENT.EventTarget | string} */ to, /** @type {TEmit} */ payload) => __TAURI_EVENT.emitTo(to, name, mapPayload(payload))),
    };

    /** @param {import("@tauri-apps/api/webview").Webview | import("@tauri-apps/api/window").Window} target */
    const fn = (target) => ({
        /** @param {__TAURI_EVENT.EventCallback<TListen>} cb */
        listen: (cb) => target.listen(name, mapEvent(cb)),
        /** @param {__TAURI_EVENT.EventCallback<TListen>} cb */
        once: (cb) => target.once(name, mapEvent(cb)),
        /**
         * A unit payload takes no argument, matching `EventEmit`, while the optional
         * payload keeps `emit(null)` calls working.
         * @type {TEmit extends null ? (payload?: TEmit) => Promise<void> : (payload: TEmit) => Promise<void>}
         */
        emit: /** @type {any} */ ((/** @type {TEmit} */ payload) => target.emit(name, mapPayload(payload))),
        /**
         * The same null special case applies to `emitTo`'s payload.
         * @type {TEmit extends null ? (target: __TAURI_EVENT.EventTarget | string, payload?: TEmit) => Promise<void> : (target: __TAURI_EVENT.EventTarget | string, payload: TEmit) => Promise<void>}
         */
        emitTo: /** @type {any} */ ((/** @type {__TAURI_EVENT.EventTarget | string} */ to, /** @type {TEmit} */ payload) => target.emitTo(to, name, mapPayload(payload))),
    });

    return Object.assign(fn, base);
}"#;

#[cfg(test)]
mod tests {
    use std::fs;

    use serde::{Deserialize, Serialize};
    use specta::{
        Type,
        datatype::{DataType, Primitive},
    };
    use specta_typescript::{JSDoc, Layout, Typescript, define, semantic};

    use super::{js_object_key, write_js_string_literal, write_object_literal_field};
    use crate::{Builder, ErrorHandlingMode, collect_commands};

    #[tauri::command]
    fn nullable_result() -> Result<Option<String>, String> {
        Ok(None)
    }

    #[tauri::command]
    fn nullable_error() -> Result<String, ()> {
        Ok(String::new())
    }

    #[derive(Serialize, Type)]
    struct UnitError;

    #[derive(Serialize, Type)]
    struct GenericError<T>(T);

    #[derive(Serialize, Type)]
    struct SemanticError(String);

    #[derive(Serialize, Deserialize, Type)]
    #[serde(rename = "BuildChannel")]
    #[allow(dead_code)]
    enum Channel {
        Production,
    }

    mod unrenamed {
        use super::*;

        #[derive(Serialize, Deserialize, Type)]
        #[allow(dead_code)]
        pub enum Channel {
            Production,
        }
    }

    /// A user type named after something the mocks runtime declares.
    mod mock_names {
        use super::*;

        #[derive(Serialize, Deserialize, Type)]
        #[allow(dead_code)]
        pub struct MockCommandHandlers {
            value: String,
        }

        #[derive(Serialize, Deserialize, Type)]
        #[allow(dead_code)]
        pub struct MockCall {
            value: String,
        }

        #[derive(Serialize, Deserialize, Type)]
        #[allow(dead_code)]
        pub struct MockCommandsHandle {
            value: String,
        }
    }

    /// User types named after globals the generated runtime names in a type position.
    mod global_names {
        use super::*;

        #[derive(Serialize, Deserialize, Type)]
        #[allow(dead_code)]
        pub struct Promise {
            value: String,
        }

        #[derive(Serialize, Deserialize, Type)]
        #[allow(dead_code)]
        pub struct ReturnType {
            value: String,
        }
    }

    /// A user type named after something the built-in events runtime declares.
    mod builtin_event_names {
        use super::*;

        #[derive(Serialize, Deserialize, Type)]
        #[serde(rename = "tauriEvents")]
        #[allow(dead_code)]
        pub struct TauriEvents {
            value: String,
        }
    }

    /// Mirrors the built-in `bytes::Bytes` semantic rule, which transforms in both
    /// directions.
    #[derive(Serialize, Deserialize, Type)]
    struct SemanticBytes(Vec<u8>);

    #[derive(Serialize, Deserialize, Type)]
    struct NestedSemanticBytes {
        value: SemanticBytes,
    }

    #[tauri::command]
    fn nested_semantic_bytes(input: NestedSemanticBytes) -> NestedSemanticBytes {
        input
    }

    fn semantic_bytes() -> semantic::Configuration {
        semantic::Configuration::empty().define::<SemanticBytes>(
            |_| define("Uint8Array").into(),
            Some(semantic::Transform::new(|i| format!("[...{i}]"))),
            Some(semantic::Transform::new(|i| format!("new Uint8Array({i})"))),
        )
    }

    mod inline {
        use super::*;

        #[derive(Serialize, Deserialize, Type)]
        #[specta(inline)]
        pub struct Channel {
            value: String,
        }
    }

    #[derive(Serialize, Type)]
    #[serde(untagged)]
    #[allow(dead_code)]
    enum UntaggedError {
        Unit,
        Message(String),
    }

    #[tauri::command]
    fn unit_struct_error() -> Result<String, UnitError> {
        Ok(String::new())
    }

    #[tauri::command]
    fn generic_nullable_error() -> Result<String, GenericError<()>> {
        Ok(String::new())
    }

    #[tauri::command]
    fn untagged_nullable_error() -> Result<String, UntaggedError> {
        Ok(String::new())
    }

    #[tauri::command]
    fn floating_point_error() -> Result<String, f64> {
        Ok(String::new())
    }

    #[tauri::command]
    fn semantic_nullable_error() -> Result<String, SemanticError> {
        Ok(String::new())
    }

    #[tauri::command]
    fn bigint_error() -> Result<String, u64> {
        Ok(String::new())
    }

    #[tauri::command]
    fn semantic_channel(channel: tauri::ipc::Channel<SemanticBytes>) {
        let _ = channel;
    }

    #[deprecated(note = "use `other` */ instead")]
    #[tauri::command]
    fn deprecated_note_that_closes_the_comment() {}

    #[test]
    fn reserved_runtime_names_use_exported_type_names() {
        let output_dir = std::path::Path::new("target/tests/reserved-runtime-names");
        let _ = fs::remove_dir_all(output_dir);

        let renamed = Builder::<tauri::Wry>::new().typ::<Channel>();
        for (name, layout) in [
            ("flat", Layout::FlatFile),
            ("namespaces", Layout::Namespaces),
            ("module-prefixed", Layout::ModulePrefixedName),
            ("files", Layout::Files),
        ] {
            renamed
                .export(Typescript::default().layout(layout), output_dir.join(name))
                .expect("serde-renamed Channel should export as TypeScript");
        }
        assert!(
            fs::read_to_string(output_dir.join("flat"))
                .expect("failed to read TypeScript bindings")
                .contains("export type BuildChannel")
        );

        for (name, layout) in [
            ("jsdoc-flat", Layout::FlatFile),
            ("jsdoc-module-prefixed", Layout::ModulePrefixedName),
            ("jsdoc-files", Layout::Files),
        ] {
            renamed
                .export(JSDoc::default().layout(layout), output_dir.join(name))
                .expect("serde-renamed Channel should export as JSDoc");
        }
        assert!(
            fs::read_to_string(output_dir.join("jsdoc-flat"))
                .expect("failed to read JSDoc bindings")
                .contains("BuildChannel")
        );

        let inline_path = output_dir.join("inline.ts");
        Builder::<tauri::Wry>::new()
            .typ::<inline::Channel>()
            .export(Typescript::default(), &inline_path)
            .expect("an inline type named Channel should not conflict with the runtime");
        assert!(
            !fs::read_to_string(inline_path)
                .expect("failed to read inline TypeScript bindings")
                .contains("export type Channel")
        );

        let err = Builder::<tauri::Wry>::new()
            .typ::<unrenamed::Channel>()
            .export(Typescript::default(), output_dir.join("unrenamed.ts"))
            .expect_err("a flat export named Channel should conflict with the runtime");
        assert!(err.to_string().contains("User defined type 'Channel'"));

        Builder::<tauri::Wry>::new()
            .typ::<unrenamed::Channel>()
            .export(JSDoc::default(), output_dir.join("unrenamed.js"))
            .expect_err("a flat JSDoc export named Channel should conflict with the runtime");

        for (name, layout) in [
            ("unrenamed-namespaces", Layout::Namespaces),
            ("unrenamed-module-prefixed", Layout::ModulePrefixedName),
            ("unrenamed-files", Layout::Files),
        ] {
            Builder::<tauri::Wry>::new()
                .typ::<unrenamed::Channel>()
                .export(Typescript::default().layout(layout), output_dir.join(name))
                .expect("a scoped Channel should not conflict with the runtime");
        }

        Builder::<tauri::Wry>::new()
            .typ::<unrenamed::Channel>()
            .export(
                JSDoc::default().layout(Layout::ModulePrefixedName),
                output_dir.join("unrenamed-jsdoc-module-prefixed"),
            )
            .expect_err("JSDoc module-prefixed typedefs should retain their bare names");

        Builder::<tauri::Wry>::new()
            .typ::<unrenamed::Channel>()
            .export(
                JSDoc::default().layout(Layout::Files),
                output_dir.join("unrenamed-jsdoc-files"),
            )
            .expect("a Channel in a separate JSDoc file should not conflict with the runtime");

        fs::remove_dir_all(output_dir).expect("failed to remove test output directory");
    }

    #[test]
    fn data_error_mode_exports_discriminated_results() {
        let output_dir = std::env::temp_dir().join(format!(
            "tauri-specta-data-error-test-{}",
            std::process::id()
        ));
        fs::create_dir_all(&output_dir).expect("failed to create test output directory");

        let builder = Builder::<tauri::Wry>::new()
            .commands(collect_commands![nullable_result])
            .error_handling(ErrorHandlingMode::DataError);

        let ts_path = output_dir.join("bindings.ts");
        builder
            .clone()
            .export(Typescript::default(), &ts_path)
            .expect("failed to export TypeScript bindings");
        let ts = fs::read_to_string(ts_path).expect("failed to read TypeScript bindings");
        assert!(ts.contains("typedError<string | null, string>"));
        assert!(ts.contains("Promise<{ data: T; error: null } | { data: null; error: E }>"));
        assert!(ts.contains("return { data: await result, error: null };"));
        assert!(ts.contains("return { data: null, error: e as any };"));

        let js_path = output_dir.join("bindings.js");
        builder
            .clone()
            .export(JSDoc::default(), &js_path)
            .expect("failed to export JSDoc bindings");
        let js = fs::read_to_string(js_path).expect("failed to read JSDoc bindings");
        assert!(js.contains(
            "@returns {Promise<{ data: string | null; error: null } | { data: null; error: string }>}"
        ));
        assert!(
            js.contains("@returns {Promise<{ data: T; error: null } | { data: null; error: E }>}")
        );

        // A user-supplied JavaScript helper need not declare generic type parameters.
        let custom = r#"async function typedError(result) {
    return result.then((data) => ({ data, error: null }), (error) => ({ data: null, error }));
}"#;
        let custom_js_path = output_dir.join("custom.js");
        builder
            .typed_error_impl(custom)
            .export(JSDoc::default(), &custom_js_path)
            .expect("failed to export JSDoc with custom typedError");
        let custom_js = fs::read_to_string(custom_js_path).expect("failed to read custom bindings");
        assert!(custom_js.contains(custom));
        assert!(custom_js.contains("=> typedError(__TAURI_INVOKE("));

        fs::remove_dir_all(output_dir).expect("failed to remove test output directory");
    }

    #[test]
    fn result_unknown_mode_types_error_as_unknown_without_rethrow() {
        let output_dir = std::env::temp_dir().join(format!(
            "tauri-specta-result-unknown-test-{}",
            std::process::id()
        ));
        fs::create_dir_all(&output_dir).expect("failed to create test output directory");

        let builder = Builder::<tauri::Wry>::new()
            .commands(collect_commands![nullable_result])
            .error_handling(ErrorHandlingMode::ResultUnknown);

        let ts_path = output_dir.join("bindings.ts");
        builder
            .clone()
            .export(Typescript::default(), &ts_path)
            .expect("failed to export TypeScript bindings");
        let ts = fs::read_to_string(ts_path).expect("failed to read TypeScript bindings");
        assert!(
            ts.contains(
                "Promise<{ status: \"ok\"; data: T } | { status: \"error\"; error: unknown }>"
            ),
            "TypeScript runtime should declare the error as `unknown`:\n{ts}"
        );
        assert!(
            ts.contains("return { status: \"error\", error: e };"),
            "TypeScript runtime should return the rejection in the result object:\n{ts}"
        );
        assert!(
            !ts.contains("instanceof Error"),
            "TypeScript runtime should not rethrow:\n{ts}"
        );
        // The error is typed `unknown`, so the declared `Err` type is not rendered as an
        // unused type argument.
        assert!(ts.contains("typedError<string | null, unknown>"));

        let js_path = output_dir.join("bindings.js");
        builder
            .export(JSDoc::default(), &js_path)
            .expect("failed to export JSDoc bindings");
        let js = fs::read_to_string(js_path).expect("failed to read JSDoc bindings");
        assert!(
            js.contains(
                "@returns {Promise<{ status: \"ok\"; data: string | null } | { status: \"error\"; error: unknown }>}"
            ),
            "JSDoc command typedef should declare the error as `unknown`:\n{js}"
        );
        assert!(
            js.contains(
                "@returns {Promise<{ status: \"ok\"; data: T } | { status: \"error\"; error: unknown }>}"
            ),
            "JSDoc runtime typedef should declare the error as `unknown`:\n{js}"
        );
        assert!(
            !js.contains("instanceof Error"),
            "JSDoc runtime should not rethrow:\n{js}"
        );

        fs::remove_dir_all(output_dir).expect("failed to remove test output directory");
    }

    #[test]
    fn result_unknown_does_not_render_the_declared_error_type() {
        // `u64` is forbidden by the default BigInt behavior, but ResultUnknown types the
        // error as `unknown`, so the declared error never reaches the bindings.
        let output_dir = std::env::temp_dir().join(format!(
            "tauri-specta-result-unknown-unrenderable-error-test-{}",
            std::process::id()
        ));
        fs::create_dir_all(&output_dir).expect("failed to create test output directory");

        for (name, export_ts) in [("bindings.ts", true), ("bindings.js", false)] {
            let path = output_dir.join(name);
            let builder = Builder::<tauri::Wry>::new()
                .commands(collect_commands![bigint_error])
                .error_handling(ErrorHandlingMode::ResultUnknown);
            if export_ts {
                builder
                    .export(Typescript::default(), &path)
                    .expect("ResultUnknown should not render the error type");
                let ts = fs::read_to_string(&path).expect("failed to read TypeScript bindings");
                assert!(ts.contains("typedError<string, unknown>"), "{ts}");
            } else {
                builder
                    .export(JSDoc::default(), &path)
                    .expect("ResultUnknown should not render the error type");
            }
        }

        fs::remove_dir_all(output_dir).expect("failed to remove test output directory");
    }

    #[test]
    fn data_error_mode_rejects_nullable_error_types() {
        for (name, builder) in [
            (
                "unit",
                Builder::<tauri::Wry>::new().commands(collect_commands![nullable_error]),
            ),
            (
                "unit-struct",
                Builder::<tauri::Wry>::new().commands(collect_commands![unit_struct_error]),
            ),
            (
                "generic-unit",
                Builder::<tauri::Wry>::new().commands(collect_commands![generic_nullable_error]),
            ),
            (
                "untagged-unit",
                Builder::<tauri::Wry>::new().commands(collect_commands![untagged_nullable_error]),
            ),
            (
                "floating-point",
                Builder::<tauri::Wry>::new().commands(collect_commands![floating_point_error]),
            ),
        ] {
            let output_path = std::env::temp_dir().join(format!(
                "tauri-specta-nullable-error-{name}-test-{}.ts",
                std::process::id()
            ));
            let err = builder
                .error_handling(ErrorHandlingMode::DataError)
                .export(Typescript::default(), output_path)
                .expect_err("nullable error type should fail to export");

            assert!(err.to_string().contains(
                "DataError mode requires a non-nullable command error type because null marks a successful result"
            ));
        }

        let semantic_types = specta_typescript::semantic::Configuration::empty()
            .define::<SemanticError>(
                |_| {
                    DataType::Intersection(vec![DataType::Nullable(Box::new(DataType::Primitive(
                        Primitive::str,
                    )))])
                },
                None,
                Some(specta_typescript::semantic::Transform::new(|_| {
                    "null".to_string()
                })),
            );
        let output_path = std::env::temp_dir().join(format!(
            "tauri-specta-nullable-semantic-error-test-{}.ts",
            std::process::id()
        ));
        let err = Builder::<tauri::Wry>::new()
            .commands(collect_commands![semantic_nullable_error])
            .semantic_types(semantic_types)
            .error_handling(ErrorHandlingMode::DataError)
            .export(Typescript::default(), output_path)
            .expect_err("nullable semantic error type should fail to export");
        assert!(err.to_string().contains(
            "DataError mode requires a non-nullable command error type because null marks a successful result"
        ));
    }

    #[test]
    fn builtin_event_runtime_names_are_reserved() {
        let output_dir = std::path::Path::new("target/tests/builtin-events-reserved-names");
        let _ = fs::remove_dir_all(output_dir);
        fs::create_dir_all(output_dir).expect("failed to create test output directory");

        // `tauriEvents` is always emitted, so a user type with that name can never be
        // exported, by either exporter.
        let ts_err = Builder::<tauri::Wry>::new()
            .typ::<builtin_event_names::TauriEvents>()
            .export(Typescript::default(), output_dir.join("bindings.ts"))
            .expect_err("`tauriEvents` should always be reserved");
        assert!(
            ts_err
                .to_string()
                .contains("User defined type 'tauriEvents'"),
            "{ts_err}"
        );

        let jsdoc_err = Builder::<tauri::Wry>::new()
            .typ::<builtin_event_names::TauriEvents>()
            .export(JSDoc::default(), output_dir.join("bindings.js"))
            .expect_err("`tauriEvents` should always be reserved");
        assert!(
            jsdoc_err
                .to_string()
                .contains("User defined type 'tauriEvents'"),
            "{jsdoc_err}"
        );

        fs::remove_dir_all(output_dir).expect("failed to remove test output directory");
    }

    #[test]
    fn builtin_event_names_are_not_plugin_prefixed() {
        // Built-in events are emitted by Tauri itself, so they must not pick up the
        // plugin name the user's own commands and events are prefixed with.
        let output_dir = std::path::Path::new("target/tests/builtin-events-plugin-name");
        let _ = fs::remove_dir_all(output_dir);
        fs::create_dir_all(output_dir).expect("failed to create test output directory");

        Builder::<tauri::Wry>::new()
            .plugin_name("my-plugin")
            .export(Typescript::default(), output_dir.join("bindings.ts"))
            .expect("failed to export TypeScript bindings");

        let ts = fs::read_to_string(output_dir.join("bindings.ts"))
            .expect("failed to read TypeScript bindings");
        assert!(
            ts.contains(r#"makeEvent<{ label: string }>("tauri://window-created")"#),
            "built-in event names should stay unprefixed:\n{ts}"
        );
        assert!(
            !ts.contains(r#""plugin:my-plugin|tauri://"#),
            "built-in event names must not be plugin-prefixed:\n{ts}"
        );

        fs::remove_dir_all(output_dir).expect("failed to remove test output directory");
    }

    #[test]
    fn types_named_after_globals_the_runtime_uses_are_rejected() {
        let dir = constant_test_dir("global-type-names");

        // Both runtimes return `Promise`s, so a type alias of that name shadows the
        // global and every return type in the file stops being generic.
        let error = Builder::<tauri::Wry>::new()
            .typ::<global_names::Promise>()
            .export(Typescript::default(), dir.join("promise.ts"))
            .expect_err("a type named Promise shadows the runtime's return type");
        assert!(
            error.to_string().contains("User defined type 'Promise'"),
            "{error}"
        );
        let error = Builder::<tauri::Wry>::new()
            .typ::<global_names::Promise>()
            .export(JSDoc::default(), dir.join("promise.js"))
            .expect_err("a type named Promise shadows the JSDoc return type");
        assert!(
            error.to_string().contains("User defined type 'Promise'"),
            "{error}"
        );

        // `ReturnType` is only named by the JSDoc event annotations, so the TypeScript
        // export can still declare a type with that name.
        Builder::<tauri::Wry>::new()
            .typ::<global_names::ReturnType>()
            .export(Typescript::default(), dir.join("return-type.ts"))
            .expect("the TypeScript runtime does not name ReturnType");
        let error = Builder::<tauri::Wry>::new()
            .typ::<global_names::ReturnType>()
            .export(JSDoc::default(), dir.join("return-type.js"))
            .expect_err("a type named ReturnType shadows the JSDoc event annotation");
        assert!(
            error.to_string().contains("User defined type 'ReturnType'"),
            "{error}"
        );

        fs::remove_dir_all(dir).expect("failed to remove test output directory");
    }

    #[allow(deprecated)]
    #[test]
    fn deprecation_notes_are_escaped_in_both_exports() {
        let output_dir = std::env::temp_dir().join(format!(
            "tauri-specta-deprecated-note-test-{}",
            std::process::id()
        ));
        fs::create_dir_all(&output_dir).expect("failed to create test output directory");

        let builder = Builder::<tauri::Wry>::new()
            .commands(collect_commands![deprecated_note_that_closes_the_comment]);

        let ts_path = output_dir.join("bindings.ts");
        builder
            .clone()
            .export(Typescript::default(), &ts_path)
            .expect("failed to export TypeScript bindings");
        let js_path = output_dir.join("bindings.js");
        builder
            .export(JSDoc::default(), &js_path)
            .expect("failed to export JSDoc bindings");

        for path in [ts_path, js_path] {
            let bindings = fs::read_to_string(path).expect("failed to read bindings");
            assert!(
                bindings.contains("@deprecated use `other` *\\/ instead"),
                "the note must not close the doc comment:\n{bindings}"
            );
        }

        fs::remove_dir_all(output_dir).expect("failed to remove test output directory");
    }

    #[test]
    fn mock_runtime_names_are_only_reserved_for_a_mocks_export() {
        let output_dir = std::path::Path::new("target/tests/mocks-reserved-names");
        let _ = fs::remove_dir_all(output_dir);
        fs::create_dir_all(output_dir).expect("failed to create test output directory");

        // The mocks runtime is opt-in, so its names must not stop a user type from
        // exporting on a build that never emits it.
        let builder = Builder::<tauri::Wry>::new().typ::<mock_names::MockCommandHandlers>();

        builder
            .export(Typescript::default(), output_dir.join("bindings.ts"))
            .expect("mocks runtime names should not be reserved without `Builder::mocks`");
        assert!(
            fs::read_to_string(output_dir.join("bindings.ts"))
                .expect("failed to read TypeScript bindings")
                .contains("export type MockCommandHandlers = {")
        );

        builder
            .export(JSDoc::default(), output_dir.join("bindings.js"))
            .expect("mocks runtime names should not be reserved without `Builder::mocks`");
        assert!(
            fs::read_to_string(output_dir.join("bindings.js"))
                .expect("failed to read JSDoc bindings")
                .contains("MockCommandHandlers")
        );

        let err = Builder::<tauri::Wry>::new()
            .commands(collect_commands![nullable_result])
            .mocks()
            .typ::<mock_names::MockCommandHandlers>()
            .export(Typescript::default(), output_dir.join("conflict.ts"))
            .expect_err("mocks runtime names should be reserved by `Builder::mocks`");
        assert!(
            err.to_string()
                .contains("User defined type 'MockCommandHandlers'"),
            "{err}"
        );

        // `MockCall` and `MockCommandsHandle` are declared by the mocks runtime too, so
        // they are reserved under the same rule.
        for (name, result) in [
            (
                "MockCall",
                Builder::<tauri::Wry>::new()
                    .commands(collect_commands![nullable_result])
                    .mocks()
                    .typ::<mock_names::MockCall>()
                    .export(Typescript::default(), output_dir.join("conflict-call.ts")),
            ),
            (
                "MockCommandsHandle",
                Builder::<tauri::Wry>::new()
                    .commands(collect_commands![nullable_result])
                    .mocks()
                    .typ::<mock_names::MockCommandsHandle>()
                    .export(Typescript::default(), output_dir.join("conflict-handle.ts")),
            ),
        ] {
            let err =
                result.expect_err("mocks runtime names should be reserved by `Builder::mocks`");
            assert!(
                err.to_string()
                    .contains(&format!("User defined type '{name}'")),
                "{err}"
            );
        }

        fs::remove_dir_all(output_dir).expect("failed to remove test output directory");
    }

    #[test]
    fn mocks_reject_semantic_type_transforms() {
        let output_dir = std::path::Path::new("target/tests/mocks-semantic-types");
        let _ = fs::remove_dir_all(output_dir);
        fs::create_dir_all(output_dir).expect("failed to create test output directory");

        // Without a semantic type there is no transform, so the handler is typed against
        // the value that really crosses the IPC boundary.
        Builder::<tauri::Wry>::new()
            .commands(collect_commands![nested_semantic_bytes])
            .mocks()
            .export(Typescript::default(), output_dir.join("bindings.ts"))
            .expect("mocks without semantic types should export");
        assert!(
            fs::read_to_string(output_dir.join("bindings.ts"))
                .expect("failed to read TypeScript bindings")
                .contains("nestedSemanticBytes: (args: { input: NestedSemanticBytes })"),
        );

        // A rule nested in a struct does get a transform, and the handler would be handed
        // the transformed value. That can't be typed without re-deriving the transform's
        // output type, so it is refused rather than mistyped.
        let err = Builder::<tauri::Wry>::new()
            .commands(collect_commands![nested_semantic_bytes])
            .semantic_types(semantic_bytes())
            .mocks()
            .export(Typescript::default(), output_dir.join("semantic.ts"))
            .expect_err("a semantic type transform should be refused by `Builder::mocks`");
        assert!(
            err.to_string()
                .contains("argument 'input' is reshaped by a semantic type transform"),
            "{err}"
        );

        fs::remove_dir_all(output_dir).expect("failed to remove test output directory");
    }

    #[test]
    fn mocks_dispatch_on_the_plugin_prefixed_command_name() {
        // The mock switch has to match the name Tauri's invoke handler receives, which
        // for a plugin is prefixed the same way the generated `commands` call is.
        let output_dir = std::path::Path::new("target/tests/mocks-plugin");
        let _ = fs::remove_dir_all(output_dir);
        fs::create_dir_all(output_dir).expect("failed to create test output directory");

        Builder::<tauri::Wry>::new()
            .plugin_name("my-plugin")
            .commands(collect_commands![nullable_result])
            .mocks()
            .export(Typescript::default(), output_dir.join("bindings.ts"))
            .expect("failed to export TypeScript bindings");

        let ts = fs::read_to_string(output_dir.join("bindings.ts"))
            .expect("failed to read TypeScript bindings");
        assert!(
            ts.contains(
                r#"case "plugin:my-plugin|nullable_result": calls.push({ command: "nullableResult", args }); return mockCommandHandler(mockHandlers.nullableResult, "plugin:my-plugin|nullable_result", args);"#
            ),
            "{ts}"
        );

        fs::remove_dir_all(output_dir).expect("failed to remove test output directory");
    }

    #[test]
    fn semantic_error_transforms_only_apply_to_typed_errors() {
        let semantic_types =
            specta_typescript::semantic::Configuration::empty().enable_lossless_bigints();

        let unknown_path = std::env::temp_dir().join(format!(
            "tauri-specta-result-unknown-semantic-error-test-{}.ts",
            std::process::id()
        ));
        Builder::<tauri::Wry>::new()
            .commands(collect_commands![bigint_error])
            .semantic_types(semantic_types.clone())
            .error_handling(ErrorHandlingMode::ResultUnknown)
            .mocks()
            .export(Typescript::default(), &unknown_path)
            .expect("mocks are allowed because ResultUnknown leaves errors untouched");
        let ts = fs::read_to_string(&unknown_path).expect("failed to read TypeScript bindings");
        assert!(!ts.contains("BigInt("), "{ts}");

        // `Result` still assumes the error has the declared type and transforms it.
        let result_path = std::env::temp_dir().join(format!(
            "tauri-specta-result-semantic-error-test-{}.ts",
            std::process::id()
        ));
        Builder::<tauri::Wry>::new()
            .commands(collect_commands![bigint_error])
            .semantic_types(semantic_types)
            .error_handling(ErrorHandlingMode::Result)
            .export(Typescript::default(), &result_path)
            .expect("failed to export TypeScript bindings");
        let ts = fs::read_to_string(&result_path).expect("failed to read TypeScript bindings");
        assert!(ts.contains("BigInt(v.error)"), "{ts}");
    }

    /// The bindings used to quote these strings with serde_json, so the hand-written
    /// escaper has to agree with it for every string, not only the ASCII identifiers that
    /// are almost always what gets quoted.
    #[test]
    fn javascript_string_literals_match_serde_json() {
        let cases = [
            "",
            "greet",
            "plugin:my-plugin|greet",
            "hello-world",
            "with space",
            "quote\"inside",
            "back\\slash",
            "new\nline",
            "tab\there",
            "carriage\rreturn",
            "backspace\u{8}here",
            "form\u{c}feed",
            "nul\0byte",
            "control\u{1f}",
            "delete\u{7f}",
            "unicode: h\u{e9}llo \u{2713} \u{65e5}\u{672c}\u{8a9e}",
            "emoji \u{1f389}\"quoted\"",
        ];

        for case in cases {
            let mut out = String::new();
            write_js_string_literal(&mut out, case);
            assert_eq!(
                out,
                serde_json::to_string(case).expect("failed to serialize a test string"),
                "escaping {case:?}"
            );
        }
    }

    #[test]
    fn prototype_key_is_emitted_as_a_computed_object_key() {
        // `{ __proto__: value }` sets the object's prototype instead of defining a
        // property, and quoting the key does not help; only a computed key defines it.
        assert_eq!(js_object_key("__proto__"), "[\"__proto__\"]");
        assert_eq!(js_object_key("proto"), "proto");

        let mut out = String::new();
        write_object_literal_field(&mut out, "__proto__", "", None, "handler");
        assert_eq!(out, "\t[\"__proto__\"]: handler");
    }

    #[test]
    fn constant_keys_must_be_identifiers_that_do_not_collide_with_the_runtime() {
        let output_dir = std::env::temp_dir().join(format!(
            "tauri-specta-constant-names-test-{}",
            std::process::id()
        ));
        fs::create_dir_all(&output_dir).expect("failed to create test output directory");

        // An ordinary key is still emitted as written.
        let valid_path = output_dir.join("valid.ts");
        Builder::<tauri::Wry>::new()
            .commands(collect_commands![nullable_result])
            .constant("APP_NAME", "Bench")
            .export(Typescript::default(), &valid_path)
            .expect("a valid constant key should export");
        let ts = fs::read_to_string(&valid_path).expect("failed to read TypeScript bindings");
        assert!(
            ts.contains("export const APP_NAME = \"Bench\" as const;"),
            "{ts}"
        );

        // @commands@ is the generated accessor object of the same export, so the two would
        // declare the same binding.
        let collision = Builder::<tauri::Wry>::new()
            .commands(collect_commands![nullable_result])
            .constant("commands", 1)
            .export(Typescript::default(), output_dir.join("collision.ts"))
            .expect_err("a constant named after the generated commands object is rejected");
        assert!(
            collision
                .to_string()
                .contains("Constant 'commands' would collide with the 'commands'"),
            "{collision}"
        );

        // Keys that are not identifiers cannot appear after @export const@.
        for key in ["my-const", "1bad"] {
            let error = Builder::<tauri::Wry>::new()
                .constant(key, 1)
                .export(Typescript::default(), output_dir.join("invalid.ts"))
                .expect_err("a constant key that is not an identifier is rejected");
            assert!(
                error
                    .to_string()
                    .contains("is not a valid JavaScript identifier"),
                "{error}"
            );
            assert!(error.to_string().contains(key), "{error}");
        }

        // @typedError@ is only declared by the modes that emit it, so it is a legal key for
        // an export that never declares it.
        let throw_path = output_dir.join("throw.ts");
        Builder::<tauri::Wry>::new()
            .commands(collect_commands![nullable_result])
            .error_handling(ErrorHandlingMode::Throw)
            .constant("typedError", 1)
            .export(Typescript::default(), &throw_path)
            .expect("a Throw-mode export does not declare typedError");
        let ts = fs::read_to_string(&throw_path).expect("failed to read TypeScript bindings");
        assert!(ts.contains("export const typedError = 1 as const;"), "{ts}");

        fs::remove_dir_all(output_dir).expect("failed to remove test output directory");
    }

    fn constant_test_dir(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "tauri-specta-constant-{name}-{}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("failed to create test output directory");
        dir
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
    fn constant_serialization_failures_are_reported_at_export() {
        let dir = constant_test_dir("serialize");

        // The builder chain has nowhere to return an error and must not panic, so the
        // failure is deferred to export.
        let error = Builder::<tauri::Wry>::new()
            .constant("BROKEN", Unserializable)
            .export(Typescript::default(), dir.join("broken.ts"))
            .expect_err("a constant that cannot be serialized fails export");
        assert!(
            error
                .to_string()
                .contains("failed to serialize constant 'BROKEN'"),
            "{error}"
        );
        assert!(
            error.to_string().contains("value cannot be serialized"),
            "{error}"
        );

        fs::remove_dir_all(dir).expect("failed to remove test output directory");
    }

    #[test]
    fn constant_keys_cannot_be_reserved_words() {
        let dir = constant_test_dir("reserved");
        // Reserved words are legal object keys but not legal bindings, and the same set is
        // already avoided for generated parameter names.
        for key in ["class", "default", "await", "arguments"] {
            for jsdoc in [false, true] {
                let error = if jsdoc {
                    Builder::<tauri::Wry>::new()
                        .constant(key, 1)
                        .export(JSDoc::default(), dir.join("reserved.js"))
                } else {
                    Builder::<tauri::Wry>::new()
                        .constant(key, 1)
                        .export(Typescript::default(), dir.join("reserved.ts"))
                }
                .expect_err("a reserved word cannot be declared with export const");
                assert!(
                    error.to_string().contains("is a JavaScript reserved word"),
                    "{key} (jsdoc: {jsdoc}): {error}"
                );
                assert!(error.to_string().contains(key), "{error}");
            }
        }
        fs::remove_dir_all(dir).expect("failed to remove test output directory");
    }

    #[test]
    fn constant_keys_cannot_collide_with_type_imports() {
        let dir = constant_test_dir("type-imports");
        // TypeScript imports InvokeOptions whenever commands are generated, which is a
        // module binding even though it is only used in type position.
        let error = Builder::<tauri::Wry>::new()
            .commands(collect_commands![nullable_result])
            .constant("InvokeOptions", 1)
            .export(Typescript::default(), dir.join("commands.ts"))
            .expect_err("the InvokeOptions type import occupies the name");
        assert!(
            error
                .to_string()
                .contains("would collide with the 'InvokeOptions'"),
            "{error}"
        );

        // JSDoc declares it with an @typedef, which creates no binding.
        let jsdoc_path = dir.join("commands.js");
        Builder::<tauri::Wry>::new()
            .commands(collect_commands![nullable_result])
            .constant("InvokeOptions", 1)
            .export(JSDoc::default(), &jsdoc_path)
            .expect("JSDoc has no InvokeOptions binding to collide with");
        let js = fs::read_to_string(&jsdoc_path).expect("failed to read JSDoc bindings");
        assert!(js.contains("export const InvokeOptions = 1;"), "{js}");

        // Without commands the type is not imported at all.
        let plain_path = dir.join("plain.ts");
        Builder::<tauri::Wry>::new()
            .constant("InvokeOptions", 1)
            .export(Typescript::default(), &plain_path)
            .expect("an export without commands does not import InvokeOptions");
        let ts = fs::read_to_string(&plain_path).expect("failed to read TypeScript bindings");
        assert!(
            ts.contains("export const InvokeOptions = 1 as const;"),
            "{ts}"
        );

        fs::remove_dir_all(dir).expect("failed to remove test output directory");
    }

    #[test]
    fn constant_keys_cannot_shadow_runtime_globals() {
        let dir = constant_test_dir("globals");

        // makeEvent always calls Object.assign, and a no-argument invoke passes
        // undefined, so both are read unconditionally.
        for key in ["Object", "undefined"] {
            let error = Builder::<tauri::Wry>::new()
                .constant(key, 1)
                .export(Typescript::default(), dir.join("globals.ts"))
                .expect_err("a constant must not shadow a global the runtime reads");
            assert!(error.to_string().contains("would shadow the '"), "{error}");
            assert!(error.to_string().contains(key), "{error}");
        }

        // Reflect is only read by channel mapping, and Error only by typed errors and
        // mocks, so both are legal for a configuration that emits neither.
        let plain_path = dir.join("plain.ts");
        Builder::<tauri::Wry>::new()
            .error_handling(ErrorHandlingMode::Throw)
            .constant("Reflect", 1)
            .constant("Error", 1)
            .export(Typescript::default(), &plain_path)
            .expect("a Throw export with no channels reads neither global");

        // The default Result handling declares typedError, which tests instanceof Error.
        let error = Builder::<tauri::Wry>::new()
            .commands(collect_commands![nullable_result])
            .error_handling(ErrorHandlingMode::Result)
            .constant("Error", 1)
            .export(Typescript::default(), dir.join("typed.ts"))
            .expect_err("typedError reads the Error global");
        assert!(
            error
                .to_string()
                .contains("would shadow the 'Error' global"),
            "{error}"
        );

        // The channel helper reads the Reflect global whenever a payload needs a
        // transform, so a constant of that name would break the generated calls.
        let error = Builder::<tauri::Wry>::new()
            .commands(collect_commands![semantic_channel])
            .semantic_types(semantic_bytes())
            .constant("Reflect", 1)
            .export(Typescript::default(), dir.join("channel-reflect.ts"))
            .expect_err("channel mapping reads the Reflect global");
        assert!(
            error
                .to_string()
                .contains("would shadow the 'Reflect' global"),
            "{error}"
        );

        // Symbol was only read by an earlier channel helper, so it is free again.
        let channel_path = dir.join("channel-symbol.ts");
        Builder::<tauri::Wry>::new()
            .commands(collect_commands![semantic_channel])
            .semantic_types(semantic_bytes())
            .constant("Symbol", 1)
            .export(Typescript::default(), &channel_path)
            .expect("the channel helper no longer reads Symbol");
        let ts = fs::read_to_string(channel_path).expect("failed to read TypeScript bindings");
        assert!(ts.contains("export const Symbol = 1 as const;"), "{ts}");
        assert!(ts.contains("Reflect.defineProperty(channel"), "{ts}");

        fs::remove_dir_all(dir).expect("failed to remove test output directory");
    }

    #[test]
    fn constant_keys_cannot_collide_with_layout_bindings() {
        let dir = constant_test_dir("layout");
        let namespaces = dir.join("namespaces.ts");

        // nested_semantic_bytes registers a named type from this crate, so the layouts
        // below generate the module bindings they would for a real application.
        for key in ["$s$", "tauri_specta"] {
            let error = Builder::<tauri::Wry>::new()
                .commands(collect_commands![nested_semantic_bytes])
                .constant(key, 1)
                .export(
                    Typescript::default().layout(Layout::Namespaces),
                    &namespaces,
                )
                .expect_err("the Namespaces layout re-exports modules as values");
            assert!(error.to_string().contains(key), "{key}: {error}");
        }

        // The Files layout aliases the full module path, joined with dollar signs.
        let files = dir.join("files");
        let error = Builder::<tauri::Wry>::new()
            .commands(collect_commands![nested_semantic_bytes])
            .constant("tauri_specta$lang$js_ts$tests", 1)
            .export(Typescript::default().layout(Layout::Files), &files)
            .expect_err("the Files layout imports the module under its aliased path");
        assert!(
            error.to_string().contains("tauri_specta$lang$js_ts$tests"),
            "{error}"
        );

        // JSDoc describes the same module with a @typedef, so it creates no binding.
        let jsdoc_files = dir.join("jsdoc-files");
        Builder::<tauri::Wry>::new()
            .commands(collect_commands![nested_semantic_bytes])
            .constant("tauri_specta$lang$js_ts$tests", 1)
            .export(JSDoc::default().layout(Layout::Files), &jsdoc_files)
            .expect("JSDoc module documentation is not a binding");

        fs::remove_dir_all(dir).expect("failed to remove test output directory");
    }

    /// The `commands`, `events` and `tauriEvents` literals are written by
    /// `write_object_literal_field` rather than being rendered from a synthetic `Struct`, so
    /// these pin that writer to what `specta_typescript` renders for the equivalent struct.
    ///
    /// Only the TypeScript rendering is a reference. The JSDoc exporter drops nested field
    /// comments because its object types live inside a typedef block comment, but these
    /// literals are code in both exporters, so their field docs are kept.
    mod object_literal_fields {
        use specta::Types;
        use specta::datatype::{Deprecated, Field, Struct};
        use specta_typescript::{Exporter, Typescript, define, primitives};

        use super::super::write_object_literal_field;

        /// `(key, docs, deprecated, raw value)` for one field.
        type Spec = (&'static str, &'static str, Option<Deprecated>, &'static str);

        /// Render the fields through `specta_typescript`, the way `runtime` used to.
        fn via_specta(fields: &[Spec]) -> String {
            let mut s = Struct::named();
            for (key, docs, deprecated, value) in fields {
                let mut field = Field::new(define(*value).into());
                field.docs = (*docs).into();
                field.deprecated = deprecated.clone().map(Box::new);
                s = s.field(*key, field);
            }

            let exporter: Exporter = Typescript::default().into();
            primitives::reference(&exporter, &Types::default(), &s.build())
                .expect("failed to render the reference struct")
        }

        /// Render the fields the way `runtime` now writes them.
        fn via_writer(fields: &[Spec]) -> String {
            let mut out = String::from("{");
            for (key, docs, deprecated, value) in fields {
                out.push('\n');
                write_object_literal_field(&mut out, key, docs, deprecated.as_ref(), value);
                out.push(',');
            }
            out.push_str("\n}");
            out
        }

        #[test]
        fn matches_specta_typescript() {
            let mut noted = Deprecated::new();
            noted.note = Some("use `other` instead".into());
            let mut blank_note = Deprecated::new();
            blank_note.note = Some("  \n ".into());
            let cases: Vec<(&str, Vec<Spec>)> = vec![
                ("no docs", vec![("plain", "", None, "(a: string) => a")]),
                (
                    "single-line docs",
                    vec![("greet", "A greeting.", None, "x")],
                ),
                (
                    "docs ending in a newline",
                    vec![("greet", "A greeting.\n", None, "x")],
                ),
                (
                    "multi-line docs",
                    vec![("greet", "First line.\nSecond line.", None, "x")],
                ),
                ("blank doc lines", vec![("greet", "\n\n", None, "x")]),
                (
                    "docs closing the comment",
                    vec![("greet", "a */ b\nc */", None, "x")],
                ),
                (
                    "deprecated without a note",
                    vec![("greet", "", Some(Deprecated::new()), "x")],
                ),
                (
                    "deprecated with a note",
                    vec![("greet", "", Some(noted.clone()), "x")],
                ),
                (
                    "deprecated with a whitespace-only note",
                    vec![("greet", "", Some(blank_note.clone()), "x")],
                ),
                (
                    "deprecated over single-line docs",
                    vec![("greet", "A greeting.", Some(noted.clone()), "x")],
                ),
                (
                    "keys that are not identifiers",
                    vec![
                        ("hello-world", "", None, "x"),
                        ("with space", "", None, "x"),
                        ("0leading", "", None, "x"),
                        ("", "", None, "x"),
                        ("café", "", None, "x"),
                    ],
                ),
                (
                    "keys needing an escape",
                    vec![
                        ("a\"b", "", None, "x"),
                        ("a\\b", "", None, "x"),
                        ("a\nb", "", None, "x"),
                        ("a\tb", "", None, "x"),
                        ("a\u{2028}b", "", None, "x"),
                        ("a\u{7}b", "", None, "x"),
                    ],
                ),
                (
                    "several fields",
                    vec![
                        ("one", "first", None, "1"),
                        ("two", "", Some(Deprecated::new()), "2"),
                    ],
                ),
                ("empty value", vec![("key", "", None, "")]),
            ];

            for (label, fields) in &cases {
                assert_eq!(
                    via_writer(fields),
                    via_specta(fields),
                    "field layout differs for {label}"
                );
            }
        }

        /// `specta_typescript` writes a deprecation note verbatim, so a note containing
        /// `*/` ends the comment early and leaves the rest of the note as invalid code.
        /// The command literal writer escapes it instead.
        #[test]
        fn a_deprecation_note_cannot_close_the_comment() {
            let mut note = Deprecated::new();
            note.note = Some("see a */ b".into());

            let rendered = via_writer(&[("greet", "", Some(note), "x")]);
            assert!(rendered.contains("@deprecated see a *\\/ b"), "{rendered}");
        }
    }
    /// The in-place bigint walk replaced `specta_util::Remapper`, so it has to reproduce
    /// the remapper exactly: same nodes visited, same positions, same replacements.
    mod bigints {
        use std::borrow::Cow;

        use specta::datatype::{
            DataType, Enum, Field, Generic, GenericDefinition, List, Map, NamedDataType, Primitive,
            Struct, Tuple, Variant,
        };
        use specta::{Type, Types};
        use specta_util::Remapper;

        use super::super::{bigint_rules, cast_bigint, cast_bigints, contains_bigint};

        /// A bigint in a nested struct, exported inline into its owner.
        #[derive(Type)]
        #[allow(dead_code)]
        struct Payload {
            id: u64,
            values: Vec<i128>,
        }

        #[derive(Type)]
        #[allow(dead_code)]
        struct InlineUser(#[specta(inline)] Payload);

        /// No bigint anywhere, so the walk has nothing to change.
        #[derive(Type)]
        #[allow(dead_code)]
        struct Plain {
            count: u32,
            ratio: f64,
            name: String,
            values: Vec<u32>,
        }

        /// The graph the walk is compared on: bigints in every position a datatype nests,
        /// plus an inline reference and a reference with generic arguments.
        fn graph() -> Types {
            let mut types = Types::default();
            types.register_mut::<InlineUser>();

            let shapes = types.declare({
                let mut ndt = NamedDataType::new("Shapes");
                let mut variants = Enum::default();
                variants.variants.push(("Unit".into(), Variant::unit()));
                variants.variants.push((
                    "Tuple".into(),
                    Variant::unnamed()
                        .field(Field::new(Primitive::u64.into()))
                        .build(),
                ));
                variants.variants.push((
                    "Struct".into(),
                    Variant::named()
                        .field("id", Field::new(Primitive::i128.into()))
                        .field("skipped", Field::default())
                        .build(),
                ));

                ndt.ty = Some(
                    Struct::named()
                        .field("primitive", Field::new(Primitive::u64.into()))
                        .field(
                            "list",
                            Field::new(List::new(Primitive::isize.into()).into()),
                        )
                        .field(
                            "map",
                            Field::new(
                                Map::new(Primitive::u128.into(), Primitive::i64.into()).into(),
                            ),
                        )
                        .field(
                            "tuple",
                            Field::new(DataType::Tuple(Tuple::new(vec![
                                Primitive::usize.into(),
                                Primitive::i128.into(),
                            ]))),
                        )
                        .field(
                            "nullable",
                            Field::new(DataType::Nullable(Box::new(Primitive::u64.into()))),
                        )
                        .field(
                            "intersection",
                            Field::new(DataType::Intersection(vec![
                                Primitive::i64.into(),
                                Struct::named()
                                    .field("nested", Field::new(Primitive::u64.into()))
                                    .build(),
                            ])),
                        )
                        .field("enum", Field::new(DataType::Enum(variants)))
                        .field(
                            "bigint",
                            Field::new(<specta_typescript::BigInt as Type>::definition(
                                &mut Types::default(),
                            )),
                        )
                        .build(),
                );
                ndt
            });

            let generic = types.declare({
                let mut ndt = NamedDataType::new("Generic");
                ndt.generics = Cow::Owned(vec![GenericDefinition::new(
                    "T".into(),
                    Some(Primitive::u64.into()),
                )]);
                ndt.ty = Some(DataType::Generic(Generic::new("T".into())));
                ndt
            });

            types.declare({
                let mut ndt = NamedDataType::new("References");
                ndt.ty = Some(
                    Struct::named()
                        .field(
                            "plain",
                            Field::new(DataType::Reference(shapes.reference(Vec::new()))),
                        )
                        .field(
                            "generic",
                            Field::new(DataType::Reference(generic.reference(vec![(
                                Generic::new("T".into()),
                                Primitive::u64.into(),
                            )]))),
                        )
                        .build(),
                );
                ndt
            });

            types
        }

        /// The remapper Tauri Specta used before the walk was written by hand.
        fn remapper() -> Remapper {
            let mut types = Types::default();
            let number = <specta_typescript::Number as Type>::definition(&mut types);

            let mut remapper = Remapper::new();
            for primitive in [
                Primitive::usize,
                Primitive::isize,
                Primitive::u64,
                Primitive::i64,
                Primitive::u128,
                Primitive::i128,
            ] {
                remapper = remapper.rule(DataType::Primitive(primitive), number.clone());
            }
            remapper.rule(
                <specta_typescript::BigInt as Type>::definition(&mut types),
                number,
            )
        }

        /// Every definition's debug form, sorted so two collections compare stably.
        fn snapshot(types: &Types) -> Vec<String> {
            let mut out = types
                .iter_unsorted()
                .map(|ndt| format!("{ndt:?}"))
                .collect::<Vec<_>>();
            out.sort();
            out
        }

        #[test]
        fn walk_matches_the_remapper() {
            let graph = graph();
            let expected = remapper().remap_types(graph.clone());

            // The replacement is `number` everywhere, so the test is only meaningful if
            // the graph actually moved.
            assert_ne!(snapshot(&expected), snapshot(&graph));

            let mut actual = graph;
            cast_bigints(&mut actual, bigint_rules());

            assert_eq!(snapshot(&actual), snapshot(&expected));
        }

        #[test]
        fn graph_without_bigints_is_untouched() {
            let mut types = Types::default();
            types.register_mut::<Plain>();
            let before = snapshot(&types);

            cast_bigints(&mut types, bigint_rules());

            assert_eq!(snapshot(&types), before);
            assert_eq!(
                snapshot(&types),
                snapshot(&remapper().remap_types(types.clone()))
            );
        }

        #[test]
        fn single_datatypes_match_the_remapper() {
            let remapper = remapper();
            let rules = bigint_rules();
            let cases = [
                DataType::Primitive(Primitive::u64),
                DataType::Primitive(Primitive::u32),
                DataType::List(List::new(Primitive::i128.into())),
                DataType::Map(Map::new(Primitive::u128.into(), Primitive::str.into())),
                DataType::Nullable(Box::new(Primitive::usize.into())),
                DataType::Tuple(Tuple::new(vec![
                    Primitive::isize.into(),
                    Primitive::i64.into(),
                ])),
                DataType::Intersection(vec![
                    Primitive::u32.into(),
                    List::new(Primitive::u64.into()).into(),
                ]),
                DataType::Tuple(Tuple::new(vec![
                    Primitive::u32.into(),
                    Primitive::str.into(),
                ])),
            ];

            for dt in cases {
                let expected = remapper.remap_dt(dt.clone());

                let mut actual = dt.clone();
                cast_bigint(&mut actual, rules);

                assert_eq!(actual, expected, "walk differs for {dt:?}");
                assert_eq!(
                    contains_bigint(&dt, rules),
                    dt != expected,
                    "`contains_bigint` disagrees for {dt:?}"
                );
            }
        }
    }
}
