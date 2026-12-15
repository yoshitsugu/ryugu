use gtk4::gdk_pixbuf::{PixbufLoader, prelude::*};
use gtk4::prelude::*;
use serde_json::Value;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Provider {
    Claude,
    Codex,
}

/// Daemons still send the original role labels. Preserve operator-defined names.
pub fn chief_label(label: Option<&str>) -> &str {
    match label {
        None | Some("" | "manager" | "manager (claude)" | "manager (codex)") => "Chief",
        Some("manager (simulated)") => "Chief (simulated)",
        Some(name) => name,
    }
}

impl Provider {
    pub fn identify(snapshot: &Value) -> Option<Self> {
        let args = snapshot["diagnostics"]["reception_argv"].as_array();
        if let Some(args) = args {
            let executable = std::path::Path::new(args.first()?.as_str()?)
                .file_stem()?
                .to_str()?;
            let command = if executable == "ryugu-cli" {
                args.get(1)?.as_str()?
            } else {
                executable
            };
            match command {
                "claude" | "claude-manager" | "ryugu-claude-manager" => return Some(Self::Claude),
                "codex" | "codex-manager" | "ryugu-codex-manager" => return Some(Self::Codex),
                "simulated-reception" => return None,
                _ => {}
            }
        }
        match snapshot["reception_label"].as_str()? {
            "manager (claude)" => Some(Self::Claude),
            "manager (codex)" => Some(Self::Codex),
            _ => None,
        }
    }

    pub fn worker(worker: &Value, snapshot: &Value) -> Option<Self> {
        match worker["provider"].as_str() {
            Some("claude") => return Some(Self::Claude),
            Some("codex") => return Some(Self::Codex),
            Some(_) => return None,
            None => {}
        }
        // Older daemons only report the default local command.
        if worker["host"] != "local" || worker["latest_task_id"].is_null() {
            return None;
        }
        let args = snapshot["diagnostics"]["worker_argv"].as_array()?;
        let exe = std::path::Path::new(args.first()?.as_str()?)
            .file_stem()?
            .to_str()?;
        let command = if exe == "ryugu-cli" {
            args.get(1)?.as_str()?
        } else {
            exe
        };
        match command {
            "claude" | "claude-worker" | "ryugu-claude-worker" => Some(Self::Claude),
            "codex" | "codex-worker" | "ryugu-codex-worker" => Some(Self::Codex),
            _ => None,
        }
    }

    pub fn image(self, texture: &gtk4::gdk::Texture) -> gtk4::Image {
        let image = gtk4::Image::from_paintable(Some(texture));
        image.set_pixel_size(14);
        image.set_tooltip_text(Some(self.name()));
        image.update_property(&[gtk4::accessible::Property::Label(self.name())]);
        image
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Claude => "Claude",
            Self::Codex => "Codex",
        }
    }

    pub fn icon(self) -> Option<gtk4::gdk::Texture> {
        let svg: &[u8] = match self {
            Self::Claude => include_bytes!("conversation.svg"),
            Self::Codex => include_bytes!("command.svg"),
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
