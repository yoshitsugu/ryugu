#!/usr/bin/env bash
# Build release binaries and bundle a downloadable tar.gz.
set -euo pipefail
cd "$(dirname "$0")/.."
export PATH="$HOME/.cargo/bin:$PATH"
cargo build --release --workspace
VERSION="$(grep -m1 '^version' crates/ryugu-app/Cargo.toml | cut -d'"' -f2)"
NAME="ryugu-${VERSION}-linux-x86_64"
OUT="dist/${NAME}"
rm -rf "$OUT" && mkdir -p "$OUT/bin" "$OUT/share/applications" "$OUT/share/systemd/user" "$OUT/share/icons/hicolor/512x512/apps"
for b in ryugu-app ryugu-daemon ryugu-cli; do
  cp "target/release/$b" "$OUT/bin/"
done
cp packaging/dev.ryugu.Ryugu.desktop "$OUT/share/applications/"
cp packaging/icons/dev.ryugu.Ryugu.png "$OUT/share/icons/hicolor/512x512/apps/"
cp packaging/icons/ryugu-symbol.png "$OUT/share/icons/"
cp packaging/ryugu-daemon.service "$OUT/share/systemd/user/"
cp README.md "$OUT/"
cp packaging/install.sh "$OUT/"
mkdir -p "$OUT/share/ryugu"
cp packaging/claude/claude-settings.json packaging/config.example.json packaging/profile.example.json docs/application-structure.md docs/wsl2-windows.md "$OUT/share/ryugu/"
cp docs/archive/usage-flows.md "$OUT/"
cat > "$OUT/INSTALL.md" <<'INNER'
# Ryugu install

Requires: x86_64, glibc 2.39+, GTK 4.12+ and libadwaita 1.5+ runtime
libraries (for example, on Debian-derived systems: `sudo apt install libgtk-4-1 libadwaita-1-0`).

```bash
mkdir -p ~/.local/bin
cp bin/* ~/.local/bin/
mkdir -p ~/.local/share/applications ~/.local/share/icons/hicolor/512x512/apps
cp share/applications/dev.ryugu.Ryugu.desktop ~/.local/share/applications/
cp share/icons/hicolor/512x512/apps/dev.ryugu.Ryugu.png ~/.local/share/icons/hicolor/512x512/apps/
# daemon (background for a first try). Replace ~/src with the parent
# directory of your repositories; repeat --allowed-root for several.
# Tasks naming a repo outside every allowed root are rejected.
~/.local/bin/ryugu-daemon --allowed-root ~/src &
~/.local/bin/ryugu-app
```

Or run the daemon as a user service: copy
`share/systemd/user/ryugu-daemon.service` to `~/.config/systemd/user/`,
edit its `--allowed-root %h/src` to your repositories' parent directory,
then `systemctl --user daemon-reload` and
`systemctl --user enable --now ryugu-daemon`.

The desktop entry needs `~/.local/bin` on PATH.

## Real agents (Rex + Claude Code)

```bash
mkdir -p ~/.local/share/ryugu ~/.config/ryugu
cp share/ryugu/* ~/.local/share/ryugu/
cp share/ryugu/claude-settings.json ~/.config/ryugu/
~/.local/bin/ryugu-daemon --allowed-root ~/src --backend rex \
  --worker-cmd-json '["ryugu-cli","claude-worker"]' \
  --manager-cmd-json '["ryugu-cli","claude-manager"]' &
```

Expand `~` in the JSON arrays to your home directory if your shell
does not. Workers run in Rex sessions; Claude Code permission
requests arrive as Ryugu Inbox cards via the PermissionRequest hook.

## Remote GUI (desktop daemon, laptop GUI)

See `share/ryugu/application-structure.md`. On a Windows laptop, use the
WSL2/WSLg procedure in `share/ryugu/wsl2-windows.md`. In short: copy the desktop
operator token into a 0700 profile directory on the laptop as a 0600
file, create `~/.config/ryugu/profiles/desktop.json` from
`share/ryugu/profile.example.json`, then run
`ryugu-app --profile desktop`. The GUI starts the SSH Unix-socket
forward itself; no TCP port is opened.
INNER
mkdir -p dist
tar -czf "dist/${NAME}.tar.gz" -C dist "$NAME"
ls -lh "dist/${NAME}.tar.gz"
