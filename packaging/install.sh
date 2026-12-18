#!/usr/bin/env bash
# Install/upgrade Ryugu from an extracted release tarball.
set -euo pipefail
cd "$(dirname "$0")"
mkdir -p ~/.local/bin ~/.local/share/applications \
  ~/.local/share/icons/hicolor/512x512/apps ~/.local/share/ryugu ~/.config/ryugu
# Remove first: overwriting a running binary fails with ETXTBSY.
rm -f ~/.local/bin/ryugu-app ~/.local/bin/ryugu-daemon ~/.local/bin/ryugu-cli
cp bin/* ~/.local/bin/
cp share/applications/dev.ryugu.Ryugu.desktop ~/.local/share/applications/
cp share/icons/hicolor/512x512/apps/dev.ryugu.Ryugu.png ~/.local/share/icons/hicolor/512x512/apps/
cp share/ryugu/* ~/.local/share/ryugu/
[ -f ~/.config/ryugu/claude-settings.json ] || cp share/ryugu/claude-settings.json ~/.config/ryugu/
echo "installed: $(ls bin/ | tr '\n' ' ')"
echo "restart the daemon to pick up the new version"
echo "Chief's prompts as skills for your agent tool (optional):"
~/.local/bin/ryugu-cli install-skills
