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

    /// Where a worker's session is noted once it exists, under `$HOME`. The
    /// tool's hook writes the tool's own ID there, and a Claude Code print run
    /// leaves it empty; follow-ups and the work log read it.
    #[must_use]
    pub fn session_note(self, session: &str) -> String {
        format!(".local/state/ryugu/{}-sessions/{session}.seen", self.name())
    }

    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|agent| agent.name() == name)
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
    let own = executable == "ryugu-cli";
    let named = |role| match command
        .strip_prefix("ryugu-")
        .unwrap_or(command)
        .rsplit_once('-')
    {
        Some((agent, suffix)) if suffix == role => Agent::from_name(agent),
        _ => None,
    };
    // The last one wins, as it does when `ryugu-cli` reads its options.
    let flagged = || {
        let mut found = None;
        let mut rest = argv[2..].iter().map(AsRef::as_ref);
        while let Some(arg) = rest.next() {
            if arg == "--agent" {
                found = rest.next();
            } else if let Some(name) = arg.strip_prefix("--agent=") {
                found = Some(name);
            }
        }
        Agent::from_name(found?)
    };
    let (agent, role) = match command {
        "worker" if own => (flagged()?, Role::Worker),
        "manager" if own => (flagged()?, Role::Manager),
        _ => {
            if let Some(agent) = named("worker") {
                (agent, Role::Worker)
            } else if let Some(agent) = named("manager") {
                (agent, Role::Manager)
            } else {
                // Only the role matters below, and a bare tool has none.
                return Some(Command {
                    agent: Agent::from_name(command)?,
                    role: None,
                    interactive: false,
                });
            }
        }
    };
    let interactive = role == Role::Worker && argv.iter().any(|arg| asks_interactive(arg.as_ref()));
    // A wrapper named like a subcommand runs who knows what.
    let role = own.then_some(role);
    Some(Command {
        agent,
        role,
        interactive,
    })
}

fn asks_interactive(arg: &str) -> bool {
    arg == "--interactive" || arg.starts_with("--interactive=")
}

/// Why a `ryugu-cli worker|manager` command in the configuration cannot
/// work, so the daemon can say so at startup instead of failing every
/// task that uses it.
#[must_use]
pub fn misconfigured<S: AsRef<str>>(argv: &[S]) -> Option<String> {
    let stem = std::path::Path::new(argv.first()?.as_ref()).file_stem()?;
    let sub = argv.get(1)?.as_ref();
    if stem != "ryugu-cli" || !(sub == "worker" || sub == "manager") {
        return None;
    }
    let names: Vec<&str> = Agent::ALL.iter().map(|agent| agent.name()).collect();
    let Some(command) = identify(argv) else {
        return Some(format!(
            "ryugu-cli {sub} needs --agent with one of {}",
            names.join(", ")
        ));
    };
    let asked = argv.iter().any(|arg| asks_interactive(arg.as_ref()));
    (asked && !command.interactive).then(|| {
        format!(
            "ryugu-cli {sub} --agent {} cannot run with --interactive",
            command.agent.name()
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Sessions from before an update are found again only by this path.
    #[test]
    fn a_session_is_noted_where_it_always_was() {
        assert_eq!(
            Agent::Codex.session_note("s1"),
            ".local/state/ryugu/codex-sessions/s1.seen"
        );
    }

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
            (
                &["ryugu-cli", "worker", "--agent", "vibe", "--interactive"],
                Some((Agent::Vibe, worker, true)),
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
                &["/opt/ryugu-codex-worker", "--interactive"],
                Some((Agent::Codex, None, true)),
            ),
            (
                &["/bin/codex-manager.sh"],
                Some((Agent::Codex, None, false)),
            ),
            (
                &[
                    "ryugu-cli",
                    "worker",
                    "--agent",
                    "claude",
                    "--agent=codex",
                    "--interactive=1",
                ],
                Some((Agent::Codex, worker, true)),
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
        assert!(misconfigured(&["ryugu-cli", "worker"]).is_some());
        assert!(
            misconfigured(&["ryugu-cli", "manager", "--agent", "pi", "--interactive"]).is_some()
        );
        assert!(
            misconfigured(&["ryugu-cli", "worker", "--agent", "pi", "--interactive"]).is_none()
        );
        assert!(misconfigured(&["/opt/wrapper", "worker"]).is_none());
    }
}
