use gtk4::gdk_pixbuf::{PixbufLoader, prelude::*};
use gtk4::prelude::*;
use serde_json::Value;

use ryugu_core::agents;
pub use ryugu_core::agents::Agent as Provider;

/// Daemons still send the original role labels. Preserve operator-defined names.
pub fn chief_label(label: Option<&str>) -> &str {
    match label {
        None | Some("" | "manager") => "Chief",
        Some("manager (simulated)") => "Chief (simulated)",
        Some(name) if labeled(name).is_some() => "Chief",
        Some(name) => name,
    }
}

/// The tool in a daemon-made label such as `manager (codex)`.
fn labeled(label: &str) -> Option<Provider> {
    Provider::from_name(label.strip_prefix("manager (")?.strip_suffix(')')?)
}

fn command(args: &Value) -> Option<agents::Command> {
    let args: Vec<&str> = args.as_array()?.iter().filter_map(Value::as_str).collect();
    agents::identify(&args)
}

/// What the app adds to a tool: how to find it in a snapshot and how
/// to show it.
pub trait ProviderExt: Sized {
    fn identify(snapshot: &Value) -> Option<Self>;
    fn worker(worker: &Value, snapshot: &Value) -> Option<Self>;
    fn image(self, texture: &gtk4::gdk::Texture) -> gtk4::Image;
    fn label(self) -> &'static str;
    fn icon(self) -> Option<gtk4::gdk::Texture>;
}

impl ProviderExt for Provider {
    fn identify(snapshot: &Value) -> Option<Self> {
        let args = &snapshot["diagnostics"]["reception_argv"];
        if let Some(command) = command(args) {
            return Some(command.agent);
        }
        if args[1] == "simulated-reception" {
            return None;
        }
        labeled(snapshot["reception_label"].as_str()?)
    }

    fn worker(worker: &Value, snapshot: &Value) -> Option<Self> {
        if let Some(name) = worker["provider"].as_str() {
            return Provider::from_name(name);
        }
        // Older daemons only report the default local command.
        if worker["host"] != "local" || worker["latest_task_id"].is_null() {
            return None;
        }
        Some(command(&snapshot["diagnostics"]["worker_argv"])?.agent)
    }

    fn image(self, texture: &gtk4::gdk::Texture) -> gtk4::Image {
        let image = gtk4::Image::from_paintable(Some(texture));
        image.set_pixel_size(14);
        image.set_tooltip_text(Some(self.label()));
        image.update_property(&[gtk4::accessible::Property::Label(self.label())]);
        image
    }

    fn label(self) -> &'static str {
        match self {
            Provider::Claude => "Claude",
            Provider::Codex => "Codex",
            Provider::Pi => "pi",
            Provider::Vibe => "Mistral Vibe",
        }
    }

    fn icon(self) -> Option<gtk4::gdk::Texture> {
        let svg: &[u8] = match self {
            Provider::Claude => include_bytes!("conversation.svg"),
            Provider::Codex => include_bytes!("command.svg"),
            Provider::Pi => include_bytes!("pi.svg"),
            Provider::Vibe => include_bytes!("vibe.svg"),
        };
        let loader = PixbufLoader::with_type("svg").ok()?;
        loader.set_size(32, 32);
        loader.write(svg).ok()?;
        loader.close().ok()?;
        loader
            .pixbuf()
            .map(|pixbuf| gtk4::gdk::Texture::for_pixbuf(&pixbuf))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn chief_display_name_preserves_custom_labels_and_demo_warning() {
        for name in [
            None,
            Some("manager"),
            Some("manager (claude)"),
            Some("manager (codex)"),
            Some("manager (vibe)"),
        ] {
            assert_eq!(super::chief_label(name), "Chief");
        }
        assert_eq!(
            super::chief_label(Some("manager (simulated)")),
            "Chief (simulated)"
        );
        assert_eq!(super::chief_label(Some("Team lead")), "Team lead");
    }

    #[test]
    fn worker_override_wins_over_default() {
        let snap = json!({"diagnostics":{"worker_argv":["ryugu-cli","claude-worker"]}});
        let mut worker = json!({"host":"local","latest_task_id":"task_1"});
        assert_eq!(Provider::worker(&worker, &snap), Some(Provider::Claude));
        worker["provider"] = json!("codex");
        assert_eq!(Provider::worker(&worker, &snap), Some(Provider::Codex));
        worker["provider"] = json!("pi");
        assert_eq!(Provider::worker(&worker, &snap), Some(Provider::Pi));
        worker["provider"] = json!("unknown");
        assert_eq!(Provider::worker(&worker, &snap), None);
    }

    #[test]
    fn manager_command_takes_priority_over_label() {
        for (args, provider) in [
            (
                json!(["/bin/ryugu-cli", "claude-manager"]),
                Some(Provider::Claude),
            ),
            (
                json!(["/bin/ryugu-cli", "codex-manager"]),
                Some(Provider::Codex),
            ),
            (json!(["/bin/codex-manager.sh"]), Some(Provider::Codex)),
            (
                json!(["ryugu-cli", "manager", "--agent", "vibe"]),
                Some(Provider::Vibe),
            ),
            (json!(["ryugu-cli", "simulated-reception"]), None),
        ] {
            assert_eq!(
                Provider::identify(
                    &json!({"diagnostics":{"reception_argv":args},"reception_label":"manager (claude)"})
                ),
                provider
            );
        }
        assert_eq!(
            Provider::identify(
                &json!({"diagnostics":{"reception_argv":["/claude/custom", "--codex"]}})
            ),
            None
        );
        assert_eq!(
            Provider::identify(&json!({"reception_label":"manager (codex)"})),
            Some(Provider::Codex)
        );
    }
}
