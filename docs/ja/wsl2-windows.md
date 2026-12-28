# Windows ノートパソコンの WSL2 から Ryugu リモート GUI を使う

> ステータス: 現在のセットアップガイドです。英語版（正本）: [../wsl2-windows.md](../wsl2-windows.md)。

Windows ノートパソコンでは、WSL2 下の Arch Linux で Linux 版 Ryugu GUI を
実行し、WSLg を通じて Windows デスクトップに表示してください。マネージャー、
`ryugu-daemon`、SQLite、ワーカーはデスクトップ PC に置いてください。
ノートパソコン側でデーモンを起動しないでください。

```text
Windows laptop
  WSL2 / Arch Linux
    ryugu-app --profile desktop
      └─ SSH Unix socket forwarding
             ↓
Desktop PC
  ryugu-daemon / SQLite / manager / workers
```

この手順は v0.1.0 を対象としています。実際のデスクトップと実際の
ノートパソコンでの Phase 0 検証は完了しておらず、最終検証項目が終わるまで
ハードウェア検証済みとして扱うべきではありません。

## 0. 最初に用意する値

次の値を決めてください。例に示されたとおりに使える値は、そのまま使って
かまいません。

| 項目 | 例 | 備考 |
| --- | --- | --- |
| SSH Host 名 | `ryugu-desktop` | WSL 内の `~/.ssh/config` で定義 |
| デスクトップのホスト名または IP | `desktop.local` | VPN 名や LAN IP でも可 |
| デスクトップのユーザー名 | `<desktop-user>` | SSH ログインユーザー |
| デスクトップ側のデーモンソケット | `/run/user/1000/ryugu/ryugu.sock` | UID と実際の配置に依存 |
| Ryugu 配布物 | `ryugu-0.1.0-linux-x86_64.tar.gz` | x86_64 版 |

operator トークンと SSH 秘密鍵は、Windows 側の `/mnt/c/...` ではなく、
WSL のホームディレクトリに置いてください。これは、Windows ファイル
システムでは Unix 権限が期待どおりに扱われないことがあるためです。

## 1. Windows 側で WSL2 と Arch Linux を確認する

PowerShell で現在の状態を確認してください。

```powershell
wsl --version
wsl --list --verbose
```

Arch Linux の `VERSION` が `2` であることを確認してください。WSL 自体が
古い場合は、更新してください。

```powershell
wsl --update
wsl --shutdown
```

Arch Linux がインストールされていない場合は、次のコマンドでインストールして
ください。

```powershell
wsl --install archlinux
```

Arch Linux を起動し、アーキテクチャを確認してください。

```bash
cat /etc/os-release
uname -m
```

`uname -m` が `x86_64` であることを確認してください。Ryugu v0.1.0 には
glibc 2.39 以降、GTK 4.12 以降、libadwaita 1.5 以降が必要です。通常の
Arch Linux システムであれば、システム更新後にこれらを満たすはずです。

## 2. WSL 側にランタイムライブラリをインストールする

Arch Linux でシステムを更新し、必要なパッケージをインストールしてください。

```bash
sudo pacman -Syu
sudo pacman -S --needed openssh gtk4 libadwaita noto-fonts-cjk noto-fonts-emoji
pacman -Q glibc gtk4 libadwaita openssh
```

`noto-fonts-cjk` は日本語表示用で、`noto-fonts-emoji` はステータス絵文字の
表示用です。Ryugu GUI 自体は英語で表示されますが、これらのフォントは
マネージャーの会話や Inbox カード内の日本語テキストに使われます。

WSLg 下の GPU レンダリングが遅い場合や、ソフトウェアレンダリングに
フォールバックする場合は、`mesa` の追加を検討してください。まず、追加せずに
GUI 表示と使い勝手を確認してください。

```bash
sudo pacman -S --needed mesa
```

## 3. WSL 内に Ryugu をインストールする

配布物が Windows の Downloads フォルダに置かれている場合は、展開する前に
WSL のホームディレクトリにコピーしてください。`<WindowsUser>` を Windows の
ユーザー名に置き換えてください。

```bash
cd ~
cp /mnt/c/Users/<WindowsUser>/Downloads/ryugu-0.1.0-linux-x86_64.tar.gz ~/
sha256sum ryugu-0.1.0-linux-x86_64.tar.gz
tar -xzf ryugu-0.1.0-linux-x86_64.tar.gz
cd ryugu-0.1.0-linux-x86_64
./install.sh
```

SHA-256 を配布時に提示された値と比較してください。

`install.sh` は `ryugu-app`、`ryugu-cli`、`ryugu-daemon` を `~/.local/bin` に
インストールします。WSL 側で `ryugu-daemon` を起動しないでください。

コマンドが見つからない場合は、PATH を確認してください。

```bash
command -v ryugu-app ryugu-cli
ls -l ~/.local/bin/ryugu-app ~/.local/bin/ryugu-cli
```

`~/.local/bin` が PATH にない場合は、シェルの設定に追加してターミナルを
開き直してください。bash の場合は次のとおりです。

```bash
printf '\nexport PATH="$HOME/.local/bin:$PATH"\n' >> ~/.bashrc
```

## 4. WSL からデスクトップへの SSH を有効にする

WSL 内に Ryugu 専用の SSH 鍵を作成してください。既存の鍵がすでに使われて
いる場合でも、失効範囲を分けるために専用の鍵が推奨されます。

```bash
mkdir -p ~/.ssh
chmod 700 ~/.ssh
ssh-keygen -t ed25519 -f ~/.ssh/ryugu_desktop_ed25519 -C ryugu-wsl
cat ~/.ssh/ryugu_desktop_ed25519.pub
```

表示された公開鍵を、デスクトップ側ユーザーの `~/.ssh/authorized_keys` に
追加してください。秘密鍵を WSL の外にコピーしないでください。

次に、`~/.ssh/config` に宛先を書いてください。`HostName` と `User` を
実際の値に置き換えてください。

```sshconfig
Host ryugu-desktop
    HostName desktop.local
    User <desktop-user>
    IdentityFile ~/.ssh/ryugu_desktop_ed25519
    IdentitiesOnly yes
    ServerAliveInterval 15
    ServerAliveCountMax 2
```

権限を設定し、まず通常の SSH 接続でホスト鍵を確認してください。

```bash
chmod 600 ~/.ssh/config ~/.ssh/ryugu_desktop_ed25519
ssh ryugu-desktop 'hostname; id -u'
```

初回に表示されるホスト鍵フィンガープリントは、デスクトップ側で確認した値と
一致する場合にのみ受け入れてください。Ryugu は SSH を
`StrictHostKeyChecking=yes` と `BatchMode=yes` で起動するため、GUI は
未登録のホスト鍵を確認したり、パスフレーズを入力したりできません。

非対話型の接続も動作することを確認してください。

```bash
ssh -o BatchMode=yes -o StrictHostKeyChecking=yes ryugu-desktop true
echo $?
```

結果が `0` でない場合は、鍵認証、ホスト鍵、デスクトップ側の sshd、名前解決、
VPN、LAN 到達性のいずれかで止まっています。GUI を起動する前に解決して
ください。

鍵にパスフレーズがある場合は、GUI を起動するシェルで ssh-agent に登録されて
いなければなりません。スタートメニューから起動すると、エージェントの
環境変数が継承されないことがあるため、まずターミナルから起動して確認して
ください。

## 5. デスクトップ側のデーモンソケットを確認する

Ryugu デーモンがデスクトップ側で実行されていることを前提に、WSL から
ソケット候補を確認してください。

```bash
ssh ryugu-desktop '
  uid=$(id -u)
  ls -l "/run/user/$uid/ryugu/ryugu.sock" \
        "$HOME/.local/state/ryugu/ryugu.sock" 2>/dev/null || true
  "$HOME/.local/bin/ryugu-cli" doctor 2>/dev/null | grep -E "daemon|daemon_id|backend" || true
'
```

通常は次のいずれかです。

- systemd ユーザー環境: `/run/user/<uid>/ryugu/ryugu.sock`
- それ以外: `/home/<user>/.local/state/ryugu/ryugu.sock`

どちらも見つからない場合は、デスクトップ側のデーモン起動ログで
`listening on ...` を確認してください。`RYUGU_SOCKET` で変更されている
場合は、そのパスを使ってください。

<a id="6-place-the-operator-token-and-connection-profile"></a>

## 6. operator トークンと接続プロファイルを配置する

WSL 側にプロファイルディレクトリを作成し、デスクトップから直接トークンを
コピーしてください。

```bash
mkdir -p ~/.config/ryugu/profiles
chmod 700 ~/.config/ryugu ~/.config/ryugu/profiles
scp ryugu-desktop:~/.local/state/ryugu/operator.token \
  ~/.config/ryugu/profiles/desktop.token
chmod 600 ~/.config/ryugu/profiles/desktop.token
ls -ld ~/.config/ryugu/profiles
ls -l ~/.config/ryugu/profiles/desktop.token
```

operator トークンは管理者と同等の資格情報です。チャット、Git、Windows 側の
共有フォルダに入れないでください。

`~/.config/ryugu/profiles/desktop.json` を作成してください。`remote_socket` を
前節で確認した実際のパスに置き換えてください。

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

確認してください。

```bash
python3 -m json.tool ~/.config/ryugu/profiles/desktop.json
```

## 7. CLI で接続を確認する

GUI の前に CLI で確認してください。

```bash
ryugu-cli --profile desktop status
ryugu-cli --profile desktop doctor
```

`doctor` では、`daemon reachable` が成功し、`daemon_id` が表示されることを
確認してください。Rex と Claude Code が WSL 側にインストールされていない
場合、`rex on PATH` と `claude on PATH` は失敗することがあります。リモート
GUI に必要なのは、デスクトップ側デーモンへの到達性です。

表示された `daemon_id` を `desktop.json` の `expected_daemon_id` として
設定してください。これにより、ハンドシェイクが別のデーモンへの誤った接続を
拒否できます。

```json
"expected_daemon_id": "daemon_xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx"
```

再び確認してください。

```bash
ryugu-cli --profile desktop status
```

## 8. GUI を起動する

WSL ターミナルから起動してください。

```bash
ryugu-app --profile desktop
```

Ryugu ウィンドウが Windows デスクトップに現れ、ステータスバーの左端が
次のようになっていれば、接続されています。

```text
🖥 Remote: Desktop ● Connected · updated HH:MM:SS
```

最初は読み取り専用の操作のみを行い、次のことを確認してください。

- MANAGER の会話、WORKERS、QUEUE、INBOX、SCHEDULES が表示される
- ワーカーや Inbox カードを選択すると DETAIL が表示される
- 日本語テキストが豆腐にならない
- テキスト選択とコピーが動作する
- ウィンドウのリサイズ、最大化、Alt-Tab が動作する
- 必要なフィールドで日本語入力が動作する

その後、マネージャーへの短い送信や Inbox への回答など、書き込み操作を
1 つだけ試してください。応答が失われた場合は自動で再送せず、表示を
更新して結果を確認してください。

## 9. スタートメニューから起動できるようにする

通常のデスクトップエントリには `Exec=ryugu-app` があり、Local 接続として
起動します。リモート専用にするには、WSL 側でデスクトップエントリを
上書きしてください。`<LinuxUser>` を WSL 内のユーザー名に置き換えて
ください。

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

スタートメニューに反映されない場合は、WSL を再起動してください。

```powershell
wsl --shutdown
```

その後、Arch Linux を一度起動してからスタートメニューを確認してください。
反映されるまでは、ターミナルから `ryugu-app --profile desktop` で起動して
ください。

## 10. Phase 0 検証項目

ハードウェア検証として、次のことを順に記録してください。

1. CLI の `status` と `doctor` が成功する
2. GUI が Connected になり、最終更新時刻が進む
3. 読み取り専用の操作だけで、スナップショット、DETAIL、diff、キャプチャを
   取得できる
4. マネージャーメッセージを 1 つ送信し、同じ会話がデスクトップ側でも
   見えることを確認する
5. Inbox 項目に 1 つ回答し、重複回答にならないことを確認する
6. ノートパソコンをスリープさせて復帰させた後、状態表示が正しく戻るか、
   Disconnected から `Reconnect` で復旧できる
7. デスクトップがスリープするか SSH が止まると、Disconnected になり、
   変更操作が止まる
8. デスクトップ側デーモンが再起動されると、不明な項目や期限切れの Inbox
   カードを含む状態が、誤って成功として扱われない

デーモンの再起動により実行中の attempt が不明になることがあるため、
進行中のワーカーがない場合にのみ行ってください。

## トラブルシューティング

### GUI ウィンドウが現れない

WSL2 であること、Windows 側の GPU ドライバ、WSL の更新を確認してください。

```powershell
wsl --list --verbose
wsl --update
wsl --shutdown
```

WSL 側で表示環境変数と不足しているライブラリを確認してください。

```bash
printf 'DISPLAY=%s\nWAYLAND_DISPLAY=%s\nXDG_RUNTIME_DIR=%s\n' \
  "$DISPLAY" "$WAYLAND_DISPLAY" "$XDG_RUNTIME_DIR"
ldd ~/.local/bin/ryugu-app | grep 'not found' || true
```

不足しているライブラリが表示される場合は、Arch Linux のシステム更新と
`gtk4` および `libadwaita` のインストール状態を確認してください。

```bash
sudo pacman -Syu
pacman -Q glibc gtk4 libadwaita
```

### SSH トンネルが起動しない

まず、次のコマンドが成功するかどうか確認してください。

```bash
ssh -o BatchMode=yes -o StrictHostKeyChecking=yes ryugu-desktop true
```

失敗する場合は、問題は GUI ではなく SSH 設定です。未登録のホスト鍵、鍵の
パスフレーズ、停止したデスクトップ側 sshd、名前解決の失敗、切断された VPN
などを確認してください。

### トークンの権限で拒否される

次のことを確認してください。

```bash
ls -ld ~/.config/ryugu/profiles
ls -l ~/.config/ryugu/profiles/desktop.token
chmod 700 ~/.config/ryugu/profiles
chmod 600 ~/.config/ryugu/profiles/desktop.token
```

トークンやプロファイルが `/mnt/c/...` の下に置かれている場合は、WSL の
ホームディレクトリに移動してください。

### ソケットが見つからない

`desktop.json` の `remote_socket` が、デスクトップ側で実際に listen して
いるパスと一致していることを確認してください。UID が `1000` でない場合は、
例のパスをそのまま使うことはできません。

### Connected にならない、またはすぐに Disconnected になる

デスクトップがスリープしていないか、SSH 接続を維持できるか、デーモンが
実行されているか確認してください。Ryugu は自動フェイルオーバーを行わない
ため、復旧後に `Reconnect` を押してください。

## 更新と失効

新しい Ryugu 配布物をインストールするには、WSL 側で展開し、`./install.sh` を
再実行してください。プロファイルとトークンは上書きされません。デスクトップ側と
ノートパソコン側のバージョン差が大きい場合は、両方を同じバージョンに
揃えてください。

ノートパソコンを紛失した場合や、鍵漏洩が疑われる場合は、デスクトップ側で
次のことを行ってください。

1. `authorized_keys` から WSL の公開鍵を削除する
2. デーモンを止める
3. `~/.local/state/ryugu/operator.token` を削除するか、新しい値に置き換える
4. デーモンを再起動し、INBOX と不明な状態を確認する
5. 新しいトークンを信頼できる端末に再配布する

現在のトークンは端末間で共有されており、端末ごとの個別失効は実装されて
いません。
