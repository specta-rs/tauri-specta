use std::borrow::Cow;

pub(crate) fn resolve_tauri_command_name<'a>(
    plugin_name: Option<&'a str>,
    name: &'a str,
) -> Cow<'a, str> {
    resolve_tauri_name(plugin_name, name, TauriNameType::Command)
}

pub(crate) fn resolve_tauri_event_name<'a>(
    plugin_name: Option<&'a str>,
    name: &'a str,
) -> Cow<'a, str> {
    resolve_tauri_name(plugin_name, name, TauriNameType::Event)
}

/// Why Tauri cannot route a command from a plugin named `name`, if it cannot.
///
/// A plugin command is addressed as `plugin:<name>|<command>`, and Tauri splits that at
/// the first `|` to find the plugin. A name containing one would route to a different
/// plugin, and an empty name would route to no plugin at all.
pub(crate) fn invalid_plugin_name(name: &str) -> Option<&'static str> {
    if name.is_empty() {
        Some("it must not be empty")
    } else if name.contains('|') {
        Some("Tauri splits `plugin:<name>|<command>` at the first '|', so it must not contain one")
    } else {
        None
    }
}

/// Whether `name` is in the namespace Tauri reserves for its own events.
///
/// Tauri emits window and webview lifecycle events and file drag-and-drop events as
/// `tauri://...` with payloads of its own. A user event that resolves to one of those
/// names would share the wire name, so a typed listener would receive Tauri's payload.
pub(crate) fn is_reserved_tauri_event_name(name: &str) -> bool {
    name.starts_with("tauri://")
}

/// Whether Tauri accepts `name` as an event name.
///
/// Tauri's event system only accepts alphanumeric characters, `-`, `/`, `:` and
/// `_`. Anything else is rejected when the event is first used: `emit` returns
/// an error and `listen`/`once` panic, both far from the configuration that
/// produced the name.
pub(crate) fn is_valid_tauri_event_name(name: &str) -> bool {
    name.chars()
        .all(|c| c.is_alphanumeric() || matches!(c, '-' | '/' | ':' | '_'))
}
enum TauriNameType {
    Event,
    Command,
}

fn resolve_tauri_name<'a>(
    plugin_name: Option<&'a str>,
    name: &'a str,
    name_type: TauriNameType,
) -> Cow<'a, str> {
    match plugin_name {
        Some(p) => resolve_tauri_plugin_name(p, name, name_type),
        None => Cow::Borrowed(name),
    }
}

fn resolve_tauri_plugin_name(
    plugin_name: &str,
    name: &str,
    name_type: TauriNameType,
) -> Cow<'static, str> {
    let delimiter = match name_type {
        TauriNameType::Event => ":",
        TauriNameType::Command => "|",
    };
    Cow::Owned(format!("plugin:{plugin_name}{delimiter}{name}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_resolve_tauri_command_name() {
        assert_eq!(resolve_tauri_command_name(None, "my_command"), "my_command");
        assert_eq!(
            resolve_tauri_command_name(Some("my_plugin"), "my_command"),
            "plugin:my_plugin|my_command"
        );
    }

    #[test]
    fn test_resolve_tauri_event_name() {
        assert_eq!(resolve_tauri_event_name(None, "my_event"), "my_event");
        assert_eq!(
            resolve_tauri_event_name(Some("my_plugin"), "my_event"),
            "plugin:my_plugin:my_event"
        );
    }

    #[test]
    fn tauri_plugin_names() {
        for name in ["sample", "tauri-plugin-sample", "a:b", "not a plugin"] {
            assert_eq!(invalid_plugin_name(name), None, "{name}");
        }

        assert!(invalid_plugin_name("").is_some());
        assert!(invalid_plugin_name("a|b").is_some());
    }

    #[test]
    fn tauri_event_names() {
        for name in [
            "my-event",
            "plugin:kitchen-sink:message-event",
            "tauri://resize",
            "events/one_two",
            "café",
        ] {
            assert!(is_valid_tauri_event_name(name), "{name}");
        }

        for name in ["my event", "my.event", "r#type", "event?"] {
            assert!(!is_valid_tauri_event_name(name), "{name}");
        }

        for name in ["tauri://resize", "tauri://drag-drop"] {
            assert!(is_reserved_tauri_event_name(name), "{name}");
        }

        for name in ["resize", "tauri:resize", "my-tauri://resize"] {
            assert!(!is_reserved_tauri_event_name(name), "{name}");
        }

        // Tauri's rule is a per-character check, so an empty name passes it.
        assert!(is_valid_tauri_event_name(""));
    }
}
