# Using the Ryugu Remote GUI from WSL2 on a Windows Laptop

> Status: current setup guide. Japanese version: [ja/wsl2-windows.md](ja/wsl2-windows.md).

On a Windows laptop, run the Linux Ryugu GUI on Arch Linux under WSL2 and
display it on the Windows desktop through WSLg. Keep the manager,
`ryugu-daemon`, SQLite, and workers on the desktop PC. Do not start the
daemon on the laptop side.

```text
Windows laptop
  WSL2 / Arch Linux
    ryugu-app --profile desktop
      └─ SSH Unix socket forwarding
             ↓
Desktop PC
  ryugu-daemon / SQLite / manager / workers
```

This procedure targets v0.1.0. Phase 0 verification on a real desktop and
real laptop is not complete, and it should not be treated as
hardware-verified until the final verification items are finished.

## 0. Values to prepare first

Decide the following values. Values that can be used as shown in the examples
may be used as-is.

| Item | Example | Notes |
| --- | --- | --- |
| SSH Host name | `ryugu-desktop` | Defined in `~/.ssh/config` inside WSL |
| Desktop host name or IP | `desktop.local` | A VPN name or LAN IP is also acceptable |
| Desktop user name | `<desktop-user>` | SSH login user |
| Desktop-side daemon socket | `/run/user/1000/ryugu/ryugu.sock` | Depends on UID and actual placement |
| Ryugu distribution | `ryugu-0.1.0-linux-x86_64.tar.gz` | x86_64 version |

Put the operator token and SSH private key in the WSL home directory, not in
`/mnt/c/...` on the Windows side. This is because Unix permissions may not be
handled as expected on the Windows file system.

## 1. Check WSL2 and Arch Linux on the Windows side

Check the current state in PowerShell.

```powershell
wsl --version
wsl --list --verbose
```

Verify that Arch Linux has `VERSION` `2`. If WSL itself is old, update it.

```powershell
wsl --update
wsl --shutdown
```

If Arch Linux is not installed, install it with the following.

```powershell
wsl --install archlinux
```

Start Arch Linux and check the architecture.

```bash
cat /etc/os-release
uname -m
```

Verify that `uname -m` is `x86_64`. Ryugu v0.1.0 requires glibc 2.39 or
later, GTK 4.12 or later, and libadwaita 1.5 or later. A normal Arch Linux
system should satisfy these after a system update.

## 2. Install runtime libraries on the WSL side

Update the system on Arch Linux and install the required packages.

```bash
sudo pacman -Syu
sudo pacman -S --needed openssh gtk4 libadwaita noto-fonts-cjk noto-fonts-emoji
pacman -Q glibc gtk4 libadwaita openssh
```

`noto-fonts-cjk` is for Japanese display, and `noto-fonts-emoji` is for
displaying status emoji. The Ryugu GUI itself is displayed in English, but
these fonts are used for Japanese text in manager conversations and Inbox
cards.

If GPU rendering under WSLg is slow or falls back to software rendering,
consider adding `mesa`. First, check GUI display and usability without adding
it.

```bash
sudo pacman -S --needed mesa
```

## 3. Install Ryugu inside WSL

If the distribution was placed in the Windows Downloads folder, copy it to
the WSL home directory before extracting it. Replace `<WindowsUser>` with the
Windows user name.

```bash
cd ~
cp /mnt/c/Users/<WindowsUser>/Downloads/ryugu-0.1.0-linux-x86_64.tar.gz ~/
sha256sum ryugu-0.1.0-linux-x86_64.tar.gz
tar -xzf ryugu-0.1.0-linux-x86_64.tar.gz
cd ryugu-0.1.0-linux-x86_64
./install.sh
```

Compare the SHA-256 with the value presented at distribution time.

`install.sh` installs `ryugu-app`, `ryugu-cli`, and `ryugu-daemon` into
`~/.local/bin`. Do not start `ryugu-daemon` on the WSL side.

If the commands cannot be found, check PATH.

```bash
command -v ryugu-app ryugu-cli
ls -l ~/.local/bin/ryugu-app ~/.local/bin/ryugu-cli
```

If `~/.local/bin` is not in PATH, add it to the shell configuration and reopen
the terminal. For bash, use the following.

```bash
printf '\nexport PATH="$HOME/.local/bin:$PATH"\n' >> ~/.bashrc
```

## 4. Enable SSH from WSL to the desktop

Create a dedicated SSH key for Ryugu inside WSL. Even if an existing key is
already in use, a dedicated key is recommended to separate the revocation
scope.

```bash
mkdir -p ~/.ssh
chmod 700 ~/.ssh
ssh-keygen -t ed25519 -f ~/.ssh/ryugu_desktop_ed25519 -C ryugu-wsl
cat ~/.ssh/ryugu_desktop_ed25519.pub
```

Add the displayed public key to `~/.ssh/authorized_keys` for the desktop-side
user. Do not copy the private key outside WSL.

Next, write the destination in `~/.ssh/config`. Replace `HostName` and `User`
with the actual values.

```sshconfig
Host ryugu-desktop
    HostName desktop.local
    User <desktop-user>
    IdentityFile ~/.ssh/ryugu_desktop_ed25519
    IdentitiesOnly yes
    ServerAliveInterval 15
    ServerAliveCountMax 2
```

Set permissions and first verify the host key with a normal SSH connection.

```bash
chmod 600 ~/.ssh/config ~/.ssh/ryugu_desktop_ed25519
ssh ryugu-desktop 'hostname; id -u'
```

Accept the host key fingerprint shown the first time only if it matches the
value verified on the desktop side. Ryugu starts SSH with
`StrictHostKeyChecking=yes` and `BatchMode=yes`, so the GUI cannot confirm an
unregistered host key or enter a passphrase.

Verify that non-interactive connection also works.

```bash
ssh -o BatchMode=yes -o StrictHostKeyChecking=yes ryugu-desktop true
echo $?
```

If the result is not `0`, it is stopping at key authentication, host key,
desktop-side sshd, name resolution, VPN, or LAN reachability. Resolve this
before starting the GUI.

If the key has a passphrase, it must be registered with ssh-agent in the shell
that starts the GUI. When starting from the Start menu, the agent environment
variables may not be inherited, so first start it from a terminal and verify.

## 5. Check the desktop-side daemon socket

Assuming the Ryugu daemon is running on the desktop side, check the socket
candidates from WSL.

```bash
ssh ryugu-desktop '
  uid=$(id -u)
  ls -l "/run/user/$uid/ryugu/ryugu.sock" \
        "$HOME/.local/state/ryugu/ryugu.sock" 2>/dev/null || true
  "$HOME/.local/bin/ryugu-cli" doctor 2>/dev/null | grep -E "daemon|daemon_id|backend" || true
'
```

Normally it is one of the following.

- systemd user environment: `/run/user/<uid>/ryugu/ryugu.sock`
- Otherwise: `/home/<user>/.local/state/ryugu/ryugu.sock`

If neither is found, check `listening on ...` in the daemon startup log on the
desktop side. If it was changed with `RYUGU_SOCKET`, use that path.

## 6. Place the operator token and connection profile

Create the profile directory on the WSL side and copy the token directly from
the desktop.

```bash
mkdir -p ~/.config/ryugu/profiles
chmod 700 ~/.config/ryugu ~/.config/ryugu/profiles
scp ryugu-desktop:~/.local/state/ryugu/operator.token \
  ~/.config/ryugu/profiles/desktop.token
chmod 600 ~/.config/ryugu/profiles/desktop.token
ls -ld ~/.config/ryugu/profiles
ls -l ~/.config/ryugu/profiles/desktop.token
```

The operator token is an administrator-equivalent credential. Do not put it in
chat, Git, or a shared folder on the Windows side.

Create `~/.config/ryugu/profiles/desktop.json`. Replace `remote_socket` with
the actual path verified in the previous section.

```json
{
  "schema_version": 1,
  "name": "desktop",
  "display_name": "Desktop",
  "ssh_host": "ryugu-desktop",
  "remote_socket": "/run/user/1000/ryugu/ryugu.sock",
  "token_file": "desktop.token",
  "expected_daemon_id": null
}
```

Check it.

```bash
python3 -m json.tool ~/.config/ryugu/profiles/desktop.json
```

## 7. Verify the connection with the CLI

Verify with the CLI before the GUI.

```bash
ryugu-cli --profile desktop status
ryugu-cli --profile desktop doctor
```

In `doctor`, verify that `daemon reachable` passes and `daemon_id` is
displayed. If Rex and Claude Code are not installed on the WSL side,
`rex on PATH` and `claude on PATH` may fail. What the remote GUI needs is
reachability to the desktop-side daemon.

Set the displayed `daemon_id` as `expected_daemon_id` in `desktop.json`. This
allows the handshake to reject accidental connections to a different daemon.

```json
"expected_daemon_id": "daemon_xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx"
```

Check again.

```bash
ryugu-cli --profile desktop status
```

## 8. Start the GUI

Start it from a WSL terminal.

```bash
ryugu-app --profile desktop
```

If the Ryugu window appears on the Windows desktop and the left end of the
status bar looks like the following, it is connected.

```text
🖥 Remote: Desktop ● Connected · updated HH:MM:SS
```

At first, perform only read-only operations and verify the following.

- MANAGER conversation, WORKERS, QUEUE, INBOX, and SCHEDULES are displayed
- Selecting a worker or Inbox card displays DETAIL
- Japanese text does not render as tofu
- Text selection and copying work
- Window resizing, maximizing, and Alt-Tab work
- Japanese input works in fields that require it

After that, try only one write operation, such as a short send to the manager
or an Inbox answer. If the response is lost, do not resend automatically;
refresh the display and check the result.

## 9. Make it launchable from the Start menu

The normal desktop entry has `Exec=ryugu-app` and starts as a Local connection.
To make it remote-only, override the desktop entry on the WSL side. Replace
`<LinuxUser>` with the user name inside WSL.

```bash
mkdir -p ~/.local/share/applications
cat > ~/.local/share/applications/dev.ryugu.Ryugu.desktop <<'EOF'
[Desktop Entry]
Type=Application
Name=Ryugu Desktop
Name[ja]=Ryugu Desktop
Comment=Ryugu remote GUI for the desktop daemon
Exec=/home/<LinuxUser>/.local/bin/ryugu-app --profile desktop
Icon=dev.ryugu.Ryugu
Categories=Development;
Terminal=false
EOF
```

If it is not reflected in the Start menu, restart WSL.

```powershell
wsl --shutdown
```

After that, start Arch Linux once and then check the Start menu. Until it is
reflected, start it from a terminal with `ryugu-app --profile desktop`.

## 10. Phase 0 verification items

As hardware verification, record the following in order.

1. CLI `status` and `doctor` succeed
2. The GUI becomes Connected and the last update time advances
3. Snapshot, DETAIL, diff, and capture can be obtained with read-only
   operations only
4. Send one manager message and verify that the same conversation is visible
   on the desktop side
5. Answer one Inbox item and verify that it does not become a duplicate answer
6. After sleeping and waking the laptop, the state display returns correctly,
   or it can recover from Disconnected with `Reconnect`
7. When the desktop sleeps or SSH is stopped, it becomes Disconnected and
   mutating operations stop
8. When the desktop-side daemon is restarted, state including unknown items
   and expired Inbox cards is not incorrectly treated as successful

Because restarting the daemon may turn running attempts unknown, do so only
when there are no workers in progress.

## Troubleshooting

### The GUI window does not appear

Check that it is WSL2, the Windows-side GPU driver, and WSL updates.

```powershell
wsl --list --verbose
wsl --update
wsl --shutdown
```

Check display environment variables and missing libraries on the WSL side.

```bash
printf 'DISPLAY=%s\nWAYLAND_DISPLAY=%s\nXDG_RUNTIME_DIR=%s\n' \
  "$DISPLAY" "$WAYLAND_DISPLAY" "$XDG_RUNTIME_DIR"
ldd ~/.local/bin/ryugu-app | grep 'not found' || true
```

If missing libraries are displayed, check the Arch Linux system update and the
installation state of `gtk4` and `libadwaita`.

```bash
sudo pacman -Syu
pacman -Q glibc gtk4 libadwaita
```

### The SSH tunnel does not start

First check whether the following succeeds.

```bash
ssh -o BatchMode=yes -o StrictHostKeyChecking=yes ryugu-desktop true
```

If it fails, the problem is SSH configuration, not the GUI. Check for an
unregistered host key, key passphrase, stopped desktop-side sshd, name
resolution failure, disconnected VPN, and similar issues.

### Rejected due to token permissions

Check the following.

```bash
ls -ld ~/.config/ryugu/profiles
ls -l ~/.config/ryugu/profiles/desktop.token
chmod 700 ~/.config/ryugu/profiles
chmod 600 ~/.config/ryugu/profiles/desktop.token
```

If the token or profile is placed under `/mnt/c/...`, move it to the WSL home
directory.

### The socket cannot be found

Check that `remote_socket` in `desktop.json` matches the path actually being
listened on on the desktop side. If the UID is not `1000`, the example path
cannot be used as-is.

### It does not become Connected, or soon becomes Disconnected

Check whether the desktop is sleeping, whether the SSH connection can be
maintained, and whether the daemon is running. Ryugu does not perform
automatic failover, so press `Reconnect` after recovery.

## Updates and revocation

To install a new Ryugu distribution, extract it on the WSL side and rerun
`./install.sh`. The profile and token are not overwritten. If the version
difference between the desktop and laptop sides is large, align both to the
same version.

If the laptop is lost or key leakage is suspected, do the following on the
desktop side.

1. Remove the WSL public key from `authorized_keys`
2. Stop the daemon
3. Delete `~/.local/state/ryugu/operator.token` or replace it with a new value
4. Restart the daemon and check INBOX and unknown states
5. Redistribute the new token to trusted terminals

The current token is shared across terminals; per-terminal individual
revocation is not implemented.
