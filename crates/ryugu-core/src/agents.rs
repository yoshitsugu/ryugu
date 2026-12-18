//! The agent tools Ryugu can start, and how to recognize one from a
//! configured command without looking at anything but its shape.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Agent {
    Claude,
    Codex,
    Pi,
    Vibe,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    Worker,
    Manager,
}

/// What a configured command runs. `role` is known only for
/// `ryugu-cli`'s own subcommands, which Ryugu can drive beyond starting.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Command {
    pub agent: Agent,
    pub role: Option<Role>,
    pub interactive: bool,
}

impl Agent {
    pub const ALL: [Self; 4] = [Self::Claude, Self::Codex, Self::Pi, Self::Vibe];

    /// The name used in configuration, and the tool's executable.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Pi => "pi",
            Self::Vibe => "vibe",
        }
    }

    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|agent| agent.name() == name)
    }

    /// Whether Ryugu can tell when a turn of the tool's own terminal UI
    /// ends, which an interactive worker needs to give its slot back.
    #[must_use]
    pub fn interactive(self) -> bool {
        matches!(self, Self::Claude | Self::Codex | Self::Pi)
    }
}

/// Recognizes `ryugu-cli worker|manager --agent NAME`, the older
/// per-tool subcommands, and a tool started directly or by a wrapper
/// named after it.
#[must_use]
pub fn identify<S: AsRef<str>>(argv: &[S]) -> Option<Command> {
    let executable = std::path::Path::new(argv.first()?.as_ref())
        .file_stem()?
        .to_str()?;
    let command = if executable == "ryugu-cli" {
        argv.get(1)?.as_ref()
    } else {
        executable
    };
    let named = |role| match command
        .strip_prefix("ryugu-")
        .unwrap_or(command)
        .rsplit_once('-')
    {
        Some((agent, suffix)) if suffix == role => Agent::from_name(agent),
        _ => None,
    };
    let flagged = || {
        let mut rest = argv[2..].iter().map(AsRef::as_ref);
        while let Some(arg) = rest.next() {
            if arg == "--agent" {
                return Agent::from_name(rest.next()?);
            }
            if let Some(name) = arg.strip_prefix("--agent=") {
                return Agent::from_name(name);
            }
        }
        None
    };
    let (agent, role) = match command {
        "worker" if executable == "ryugu-cli" => (flagged()?, Some(Role::Worker)),
        "manager" if executable == "ryugu-cli" => (flagged()?, Some(Role::Manager)),
        _ => {
            if let Some(agent) = named("worker") {
                (agent, Some(Role::Worker))
            } else if let Some(agent) = named("manager") {
                (agent, Some(Role::Manager))
            } else {
                (Agent::from_name(command)?, None)
            }
        }
    };
    let interactive = agent.interactive()
        && role != Some(Role::Manager)
        && argv.iter().any(|arg| arg.as_ref() == "--interactive");
    Some(Command {
        agent,
        role,
        interactive,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commands_are_recognized_by_shape() {
        let of = |argv: &[&str]| identify(argv).map(|c| (c.agent, c.role, c.interactive));
        let worker = Some(Role::Worker);
        let manager = Some(Role::Manager);
        for (argv, want) in [
            (
                &["/bin/ryugu-cli", "claude-worker"][..],
                Some((Agent::Claude, worker, false)),
            ),
            (
                &["ryugu-cli", "claude-worker", "--interactive"],
                Some((Agent::Claude, worker, true)),
            ),
            (
                &["ryugu-cli", "worker", "--agent", "codex", "--interactive"],
                Some((Agent::Codex, worker, true)),
            ),
            (
                &["ryugu-cli", "worker", "--agent=pi", "--model", "x"],
                Some((Agent::Pi, worker, false)),
            ),
            // Vibe gives Ryugu no signal for the end of a turn.
            (
                &["ryugu-cli", "worker", "--agent", "vibe", "--interactive"],
                Some((Agent::Vibe, worker, false)),
            ),
            (
                &["ryugu-cli", "manager", "--model", "m", "--agent", "vibe"],
                Some((Agent::Vibe, manager, false)),
            ),
            (
                &["ryugu-cli", "codex-manager"],
                Some((Agent::Codex, manager, false)),
            ),
            (
                &["/opt/ryugu-codex-worker"],
                Some((Agent::Codex, worker, false)),
            ),
            (&["/usr/bin/pi", "-p"], Some((Agent::Pi, None, false))),
            (&["ryugu-cli", "worker"], None),
            (&["ryugu-cli", "worker", "--agent", "emacs"], None),
            (&["ryugu-cli", "simulated-reception"], None),
            (&["/claude/custom", "--codex"], None),
            (&[], None),
        ] {
            assert_eq!(of(argv), want, "{argv:?}");
        }
    }
}
