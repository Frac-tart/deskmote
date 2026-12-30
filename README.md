# Deskmote Host

iPhone アプリ「Deskmote」から、自分のパソコンを操作するためのパソコン側アプリです。画面を iPhone に送り、iPhone の指の動きをマウス、トラックパッド、キーボードの操作に変えます。通信は Tailscale のネットワークの中だけで行い、開発者のサーバーは使いません。

| | 状態 |
|---|---|
| Mac 側（`src/Host`、Swift） | macOS 15 以降 |
| Windows 側（`src/HostWin`、Rust） | 試験中。Windows の実機での動作は未確認 |
| iPhone アプリ | App Store で配布予定。このリポジトリにはソースを含みません |

## 使い方（Mac）

1. [Releases](../../releases) の dmg を開き、`Deskmote Host` をアプリケーションフォルダに入れて開く。
2. 「画面収録」と「アクセシビリティ」を許可する。
3. Mac と iPhone を同じ Tailscale のネットワークにつなぐ。
4. 「iPhone を追加」を押し、iPhone の Deskmote でこの Mac を選ぶ。iPhone に出た6桁の番号を Mac に入力する。

## ビルド

Mac（Xcode 26 と [XcodeGen](https://github.com/yonaskolb/XcodeGen) が必要）:

```sh
xcodegen
xcodebuild -scheme DeskmoteHost -destination 'platform=macOS' build test
```

自分で配布するときは、`project.yml` のバンドル ID を変え、`DEVELOPMENT_TEAM` と自動更新の `SUFeedURL`・`DESKMOTE_SPARKLE_PUBLIC_KEY` を自分のものに設定してください。

Windows（Rust stable が必要）:

```powershell
cargo build --release --locked --manifest-path src/HostWin/Cargo.toml --target-dir target
```

確認の手順は [src/HostWin/TESTING.md](src/HostWin/TESTING.md) にあります。

## 安全性

- 待ち受けるのは Tailscale のアドレスだけです（TCP 47600）。
- 登録した iPhone だけが接続できます。登録は受付を開いた3分間だけで、番号を1回間違えると受付が閉じます。
- 画面と操作は、Tailscale の暗号化とは別に、アプリどうしでも暗号化します（X25519、HKDF-SHA256、ChaCha20-Poly1305）。手順は [docs/protocol.md](docs/protocol.md) に書いてあります。
- 登録した iPhone は、画面のロック中でも接続できます。iPhone をなくしたときは「登録を解除」を押してください。

脆弱性を見つけたら、公開の Issue ではなく、GitHub の「Report a vulnerability」から知らせてください。

## 応援

開発を応援していただける方は [Ko-fi](https://ko-fi.com/frac_tart) からお願いします。応援の有無で使える機能は変わりません。

## ライセンス

[MIT](LICENSE)。同梱するライブラリのライセンスは `src/Host/Licenses.txt` にあります。

Tailscale は Tailscale Inc. の商標です。Mac と iPhone は Apple Inc. の商標です。Windows は Microsoft Corporation の商標です。開発者は各社と提携していません。
