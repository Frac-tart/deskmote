# 通信の手順（バージョン 2）

iPhone と、Mac・Windows 側アプリの間の通信の手順です。C が iPhone、H がパソコンです。

## 想定する相手
- 同じ tailnet にいる他人の端末。iPhone の接続先に、本物と同じ名前で出られる。
- 同じ PC の、画面収録や操作の権限を持たない別のプログラム。ポート 47600 を先に待ち受けたり、Host へ接続したりできる。
- 両者は通信を中継・改変できるとみなす（Tailscale の外の経路でも守れるようにする）。
- 対象外: 登録済みの iPhone を持ち、ロックを解除できる人。管理者権限を持つプログラム。

## 使うもの
X25519、HKDF-SHA256、HMAC-SHA256、SHA-256、ChaCha20-Poly1305。Swift は CryptoKit、Rust は RustCrypto と x25519-dalek。独自の暗号は作らない。登録の番号は Bluetooth の Numeric Comparison と同じ順序（公開鍵の交換 → 受け側の確約 → 相手の乱数 → 自分の乱数）で作る。

## 手順
C = iPhone、H = Mac か Windows。ck・hk は接続ごとに作る X25519 の公開鍵、nc・nh は32バイトの乱数。どれも32バイトちょうどでなければ切る。JSON では base64、下の計算では元のバイト列を使う。

平文（`json` フレーム、4KB まで）:
1. C→H `hello {version: 2, mode: "auth" | "pair", key: ck}`　H はまず `version` だけを読み、2 でなければ `denied(version)`。
2. H→C `offer {version: 2, key: hk, commit}`　commit = SHA256("deskmote-2 commit" ‖ hk ‖ ck ‖ nh)
3. C→H `reveal {nonce: nc}`
4. H→C `open {nonce: nh}`　C は commit を確かめ、違えば切る。

`mode: "pair"` の制限（番号の選び直しを防ぐ。必ず守る）:
- H は、受付中で、ほかに `pair` の接続が無いときだけ `offer` を返す。それ以外は `denied(pairingClosed)`。
- `open` を送った時点で、受付はその接続専用になる。成功、拒否、切断、時間切れのどれで終わっても受付を閉じる。1回の「iPhone を追加」で nh を明かすのは1回だけ。
- C は登録の途中で切れても自動でつなぎ直さない。利用者がもう一度操作したときだけやり直す。

両者が計算する（文字列は ASCII、終端の 0 は付けない。連結はすべて固定長）:
- 共有値 = X25519。32バイトが全部0なら切る（Rust は `was_contributory()`、Swift は自分で比べる）。
- th = SHA256("deskmote-2 transcript" ‖ 0x02 ‖ mode（auth は 0x01、pair は 0x02）‖ ck ‖ hk ‖ nc ‖ nh)
- prk = HKDF-Extract-SHA256(salt: th, ikm: 共有値)
- k_c2h・k_h2c・k_reg = HKDF-Expand(prk, "deskmote-2 c2h"・"deskmote-2 h2c"・"deskmote-2 register", 32)
- 番号 = HKDF-Expand(prk, "deskmote-2 code", 8) を符号なし整数（BE）とみなし、1,000,000 で割った余り。先頭の0を残して6桁

これ以後は `sealed`（種類 3）だけ。中身は ChaCha20-Poly1305(平文 = [元の種類 1バイト][中身])。鍵は向きごと。nonce は 4バイトの0 ‖ 64ビットの通し番号（BE、0から）。AAD は長さ4バイトと種類1バイト。復号に失敗、または平文のフレームが来たら切る。認証が済むまでは sealed も 4KB まで。
暗号化は、ソケットへ書く順序が決まる場所で行う。暗号化したフレームは捨てない。送らないフレームは暗号化の前に捨てる。

両者とも、今の段階で待っている種類以外のメッセージ、mode と合わないメッセージが来たら切る。C は各段階を10秒で打ち切る（番号の入力待ちは受付の期限まで）。

登録済みのとき（`mode: "auth"`。C が接続先のアドレスに対応する鍵 K を持つ）:
5. C→H `auth {deviceID, mac: HMAC(K, "deskmote-2 client" ‖ th)}`
6. H→C `welcome {hostID, hostName, platform, mac: HMAC(K, "deskmote-2 host" ‖ th)}` または `denied`

C は welcome の mac と hostID を確かめるまで、画面を出さず、操作を送らない。H は auth を確かめるまで、映像を送らず、操作を受け付けない。deviceID が未登録のときと mac が違うときは、同じ `denied(badKey)` を返す。

登録するとき（`mode: "pair"`）:
5. C→H `pair {deviceID, deviceName}`
6. H→C `confirm {hostName, platform}`
7. iPhone に番号を出す。「この番号を <PC名> に入力してください」。PC に、端末名と6桁の入力欄を出す。**PC には自分の番号を出さない。** 入力が H の計算した番号と一致したときだけ許可とみなす。1回でも間違えたら受付を閉じて切る。
8. H は K = k_reg を保存してから `welcome`（mac は K で計算）を送り、PC に「<端末名> を登録しました」と出す。保存に失敗したら `denied(unavailable)`。
9. C は welcome を確かめ、「<PC名> に『登録しました』と出ましたか？ [はい] [いいえ]」と聞く。[はい] で K を保存して操作画面へ進む。[いいえ] は保存せずに切る。[はい] までは映像を出さず、操作を送らない。

- 登録済みの deviceID からの `pair` も受け付け、成立したら古い鍵を置き換える。PC には「登録済みの <端末名> を置き換えます」と出す。
- 確認を出した接続が切れたら、PC の入力欄を消し、あとから入力しても何も保存しない。
- 登録が成立したら、C は同じ hostID を持つ別のアドレスの記録を消す（1台の PC につき記録は1つ）。
- 受付の期限（3分）は、スリープ中も進む時計で測る。
- deviceName・hostName は 1〜256 バイト、制御文字と、文字の向きを変える Unicode 文字（U+061C、200E、200F、202A〜202E、2066〜2069）を含むものは断る。deviceID は 1〜128 バイトで同じ制限。

## 失敗のとき
- C は、`denied` や切断で保存した鍵を消さない。「登録を確認できませんでした」と出し、利用者が自分で「登録し直す」を選んだときだけ、新しい接続で `mode: "pair"` を 1 から行う。成功してから古い鍵を置き換える。
- 鍵はアドレスごとに引く。別のアドレスの相手に、保存した鍵を使わない。
- `denied(unavailable)`（鍵の保管場所を読めない）のときは「PC 側の準備ができていません」と出し、登録し直しを勧めない。

## Host の受け口
- 認証前の接続: 全体で8本、送信元の IP ごとに2本、10秒まで。登録の待ちだけは受付の期限まで。上限に達したら新しい接続を断らず、同じ IP（全体の上限では全体）の最も古い認証前の接続を切る。ただし、`open` を送った登録の接続は切らない。
- 送信元が自分の PC 自身のアドレスなら切る（試験用の `--loopback` を除く）。Tailscale を userspace-networking で動かす PC には対応しない。
- 待ち受けのソケットを他のプログラムと共有しない（Mac は `allowLocalEndpointReuse` を外す、Windows は `SO_EXCLUSIVEADDRUSE`）。待ち受けに失敗したら設定画面に「ポート 47600 を使えません」と出し、10秒ごとに試す。
- 認証前の応答に、PC の名前と hostID を入れない。

## 決めたこと
- 画面のロック中も接続を切らない。外出先から使うとき、PC は自動でロックされていることが多く、切ると使えない。接続できるのは登録済みの iPhone だけ。ロック画面を操作できるかは OS に従い、回避しない。
- 番号は iPhone に出して PC に入力する。見比べて許可する方式だと、番号を見ずに許可を押しただけで他人の端末が登録される。
