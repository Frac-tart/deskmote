import CryptoKit
import Foundation

/// iPhone と Mac の間の通信の決まり。変えるときは `protocolVersion` を上げる。
///
/// 1つの TCP 接続に、次の形のフレームを続けて流す。
///   [長さ UInt32 BE（種類の1バイトを含む）][種類 UInt8][中身]
///
/// 接続の手順と暗号化は docs/protocol-2.md。`offer`・`open` までは平文の JSON、そのあとはすべて `sealed`。
/// welcome を確かめるまで、映像を送ることも操作を受け付けることもしない。
enum Wire {
    static let protocolVersion = 2
    static let port: UInt16 = 47600
    /// iPhone から届くフレームの上限。Mac はこれを超えたら切る
    static let maxControlFrame = 64 * 1024
    /// 認証が済むまでの上限（両方向）
    static let maxHandshakeFrame = 4 * 1024
    static let maxFrame = 16 * 1024 * 1024

    enum Kind: UInt8 { case json = 1, video = 2, sealed = 3, audio = 4, blob = 5 }
    enum WireError: Error, Equatable { case tooLarge, badFrame }
}

enum ClientMessage: Codable, Equatable, Sendable {
    case hello(version: Int, mode: SecureHandshake.Mode, key: Data)
    case reveal(nonce: Data)
    case auth(deviceID: String, mac: Data)
    case pair(deviceID: String, deviceName: String)
    /// 画面の上でのポインタの移動量（Mac のポイント単位。加速は iPhone 側で掛けておく）
    case move(dx: Double, dy: Double)
    /// 画面の左上を原点とする位置（Mac のポイント単位）
    case moveTo(x: Double, y: Double)
    case button(MouseButton, down: Bool, clickCount: Int)
    case scroll(dx: Double, dy: Double, phase: GesturePhase, momentum: Bool)
    /// delta は直前からの拡大率の差（0.05 で 5% 拡大）
    case magnify(delta: Double, phase: GesturePhase)
    case system(SystemAction)
    case text(String)
    /// code は macOS の仮想キーコード（kVK_*）
    case key(code: UInt16, modifiers: Modifiers)
    case stream(StreamConfig)
    case requestKeyframe
    /// ここから docs/protocol-2-features.md
    case audio(Bool)
    case listWindows
    /// 一覧に出す縮小画像を1枚頼む。id 0 は画面全体。features.previews が true のときだけ送る
    case windowPreview(id: UInt32, icon: Bool)
    case source(StreamSource)
    case requestClipboard
    case transfer(Transfer)
    case transferReply(id: UInt32, TransferReply)
    /// 表示を終えた映像の番号。Mac は未確認の枚数が多いとき、新しいフレームを送らず遅れを防ぐ
    case ack(sequence: UInt32)
    case ping(UInt64)
    /// ここから docs/protocol-2-fast.md。UDP が通らないときの操作。中身は UDP の操作の束と同じバイト列
    case input(Data)
    case viewport(ViewportRequest)
    /// 近くのボタンの位置を知らせてほしいか
    case targets(Bool)
    case readText
    case replaceText(id: UInt32, text: String)
}

enum HostMessage: Codable, Equatable, Sendable {
    case offer(version: Int, key: Data, commit: Data)
    case open(nonce: Data)
    /// 登録の受付。iPhone は番号を出し、利用者が PC に入力する
    case confirm(hostName: String, platform: Platform)
    case welcome(hostID: String, hostName: String, platform: Platform, mac: Data)
    case denied(DenyReason)
    /// width・height は Mac のポイント単位
    case display(width: Double, height: Double)
    /// mx・my は、この位置に反映し終えた移動量の累計。iPhone は、まだ反映されていない分を足して先に描く
    case cursor(x: Double, y: Double, mx: Double, my: Double)
    case cursorImage(png: Data, width: Double, height: Double, hotX: Double, hotY: Double)
    /// 入力欄にフォーカスがあるか。rect は画面の左上を原点とする枠
    /// byClick は、iPhone からのクリックの直後（1秒以内）の変化か。iPhone は true のときだけキーボードを自動で出す
    case focus(editable: Bool, secure: Bool, rect: WireRect?, byClick: Bool)
    /// Mac 側で権限が足りない
    case permission(screen: Bool, accessibility: Bool)
    case pong(UInt64)
    /// welcome の直後に1回。使えない機能のボタンを iPhone に出さない
    case features(HostFeatures)
    case windows([WindowInfo])
    /// windowPreview への返事。撮れなかったものは nil。icon は PNG、image は HEIC
    case windowPreview(id: UInt32, icon: Data?, image: Data?)
    /// 実際に映しているもの。選んだウインドウが閉じたときは display に戻して知らせる
    case source(StreamSource)
    case transfer(Transfer)
    case transferReply(id: UInt32, TransferReply)
    /// TCP で届いた input の、処理を終えた番号
    case inputDone(sequence: UInt32)
    /// 押せる部品の枠。いま映しているものの左上が原点。前の一覧を全部置き換える
    case targets([WireRect])
    case text(TextSnapshot)
    case textResult(id: UInt32, TextResult)
}

/// 入力欄の文章。selectionStart・selectionLength は UTF-16 の数
struct TextSnapshot: Codable, Equatable, Sendable {
    /// 読むたびに 1 から順に付ける。0 は読めなかったとき（text は空）
    var id: UInt32
    var text: String
    var selectionStart, selectionLength: Int
    var multiline: Bool
    static let limit = 32 * 1024
}
enum TextResult: String, Codable, Sendable { case done, changed, unsupported, tooLarge }

/// iPhone に見えている範囲。rect は映しているものの左上が原点（ポイント）、pixelWidth・pixelHeight は iPhone の画面で映像が占めるピクセル数
struct ViewportRequest: Codable, Equatable, Sendable {
    var rect: WireRect
    var pixelWidth, pixelHeight: Int
}

struct HostFeatures: Codable, Equatable, Sendable {
    var audio, clipboard, files, windows, virtualDisplay: Bool
    /// UDP の速い経路、ボタンの位置、文章の読み書きに対応するか
    var fast, targets, textEdit: Bool
    var maxFPS: Int
    /// ウィンドウの縮小画像を送れるか。送れない PC（Windows）は項目ごと省く
    var previews: Bool?
}

enum StreamSource: Codable, Equatable, Sendable {
    case display
    case window(id: UInt32)
    /// width・height はポイント単位。scale は 1 か 2
    case virtualDisplay(width: Int, height: Int, scale: Int)
}

struct WindowInfo: Codable, Equatable, Sendable, Identifiable {
    var id: UInt32
    var app, title: String
    var width, height: Double
}

struct Transfer: Codable, Equatable, Sendable {
    enum Content: Codable, Equatable, Sendable { case file(name: String), clipboardText, clipboardPNG }
    /// 送る側が接続ごとに 1 から順に付ける
    var id: UInt32
    var content: Content
    var size: Int64
    static let chunk = 32 * 1024
    /// 相手の確認を待たずに送ってよい量。操作が転送の後ろで待たされないように小さくする
    static let window: Int64 = 128 * 1024
    static let maxClipboard: Int64 = 8 * 1024 * 1024
    static let maxFile: Int64 = 4 * 1024 * 1024 * 1024
}

enum TransferReply: Codable, Equatable, Sendable {
    /// これまでに受け取ったバイト数。0 は「送ってよい」
    case received(Int64)
    case done
    case failed(TransferFailure)
    /// 送る側の取り消し
    case cancelled
}

enum TransferFailure: String, Codable, Sendable { case disabled, tooLarge, noSpace, busy, empty, unsupported, broken }

/// AAC-LC、48kHz、ステレオ、1024サンプルの1個分（ADTS なし）
struct AudioPacket: Equatable, Sendable { var sequence: UInt32; var data: Data }
struct BlobPacket: Equatable, Sendable { var id: UInt32; var data: Data }

enum DenyReason: String, Codable, Sendable { case version, pairingClosed, wrongCode, badKey, busy, revoked, unavailable }
enum Platform: String, Codable, Sendable { case mac, windows }
enum MouseButton: String, Codable, Sendable { case left, right }
enum GesturePhase: String, Codable, Sendable { case began, changed, ended, cancelled }
enum SystemAction: String, Codable, Sendable, CaseIterable { case missionControl, appWindows, spaceLeft, spaceRight, spotlight, appSwitcher }

struct Modifiers: OptionSet, Codable, Equatable, Sendable {
    let rawValue: Int
    static let shift = Modifiers(rawValue: 1), control = Modifiers(rawValue: 2)
    static let option = Modifiers(rawValue: 4), command = Modifiers(rawValue: 8)
}

struct WireRect: Codable, Equatable, Sendable { var x, y, width, height: Double }

struct StreamConfig: Codable, Equatable, Sendable {
    /// 映像の幅の上限（ピクセル）
    var maxWidth: Int
    var fps: Int
    var bitrate: Int
    static let smooth = StreamConfig(maxWidth: 2560, fps: 120, bitrate: 20_000_000)
    static let standard = StreamConfig(maxWidth: 2560, fps: 30, bitrate: 40_000_000)
    /// 使った量で料金が変わる回線（モバイル回線など）
    static let metered = StreamConfig(maxWidth: 2560, fps: 30, bitrate: 8_000_000)
    static let light = StreamConfig(maxWidth: 1600, fps: 20, bitrate: 2_500_000)
}

/// 映像の1フレーム。data は AVCC 形式（4バイトの長さ＋NAL）。Mac は HEVC、Windows は H.264 で送る。
struct VideoPacket: Equatable, Sendable {
    enum Codec: Sendable { case hevc, h264 }
    var rect = WireRect(x: 0, y: 0, width: 0, height: 0)
    var codec = Codec.hevc
    var sequence: UInt32
    var keyframe: Bool
    /// キーフレームに付ける VPS・SPS・PPS（H.264 は SPS・PPS）
    var parameterSets: [Data]
    var data: Data
}

enum WireAuth {
    enum Side: String { case client, host }
    static func randomBytes(_ count: Int = 32) -> Data { var g = SystemRandomNumberGenerator(); return Data((0..<count).map { _ in UInt8.random(in: .min ... .max, using: &g) }) }
}

enum WireEncoder {
    static func frame(_ message: ClientMessage) throws -> Data { frame(.json, try JSONEncoder().encode(message)) }
    static func frame(_ message: HostMessage) throws -> Data { frame(.json, try JSONEncoder().encode(message)) }

    static func frame(_ v: VideoPacket) -> Data {
        var body = Data(capacity: v.data.count + 256)
        for value in [v.rect.x, v.rect.y, v.rect.width, v.rect.height] {
            body.append(be: Float(value).bitPattern)
        }
        body.append(be: v.sequence)
        body.append((v.keyframe ? 1 : 0) | (v.codec == .h264 ? 2 : 0))
        body.append(UInt8(v.parameterSets.count))
        for p in v.parameterSets { body.append(be: UInt32(p.count)); body.append(p) }
        body.append(v.data)
        return frame(.video, body)
    }

    static func frame(_ a: AudioPacket) -> Data { frame(.audio, id: a.sequence, a.data) }
    static func frame(_ b: BlobPacket) -> Data { frame(.blob, id: b.id, b.data) }
    private static func frame(_ kind: Wire.Kind, id: UInt32, _ data: Data) -> Data {
        var body = Data(capacity: data.count + 4)
        body.append(be: id)
        body.append(data)
        return frame(kind, body)
    }

    private static func frame(_ kind: Wire.Kind, _ body: Data) -> Data {
        var out = Data(capacity: body.count + 5)
        out.append(be: UInt32(body.count + 1))
        out.append(kind.rawValue)
        out.append(body)
        return out
    }
}

/// 届いたバイト列をフレームに切り分ける。
struct WireDecoder: Sendable {
    enum Frame: Equatable, Sendable { case json(Data), video(VideoPacket), sealed(Data), audio(AudioPacket), blob(BlobPacket) }
    var limit: Int
    private var buffer = Data()
    init(limit: Int) { self.limit = limit }

    mutating func append(_ data: Data) { buffer.append(data) }

    mutating func next() throws -> Frame? {
        guard buffer.count >= 4 else { return nil }
        let length = Int(buffer.be32(at: 0))
        guard length >= 1 else { throw Wire.WireError.badFrame }
        guard length <= limit else { throw Wire.WireError.tooLarge }
        guard buffer.count >= 4 + length else { return nil }
        let start = buffer.startIndex
        guard let kind = Wire.Kind(rawValue: buffer[start + 4]) else { throw Wire.WireError.badFrame }
        let body = Data(buffer[(start + 5)..<(start + 4 + length)])
        buffer = Data(buffer[(start + 4 + length)...])
        return try Self.frame(kind.rawValue, body)
    }

    static func frame(_ kind: UInt8, _ body: Data) throws -> Frame {
        switch Wire.Kind(rawValue: kind) {
        case .json: return .json(body)
        case .video: return .video(try video(body))
        case .sealed: return .sealed(body)
        case .audio, .blob:
            guard body.count > 4 else { throw Wire.WireError.badFrame }
            let id = body.be32(at: 0), data = Data(body.dropFirst(4))
            return kind == Wire.Kind.audio.rawValue ? .audio(AudioPacket(sequence: id, data: data)) : .blob(BlobPacket(id: id, data: data))
        case nil: throw Wire.WireError.badFrame
        }
    }

    private static func video(_ bytes: Data) throws -> VideoPacket {
        guard bytes.count >= 22 else { throw Wire.WireError.badFrame }
        let r = [0, 4, 8, 12].map { Double(Float(bitPattern: bytes.be32(at: $0))) }
        guard r.allSatisfy({ $0 >= 0 && $0 <= 100_000 }) else { throw Wire.WireError.badFrame }
        let rect = WireRect(x: r[0], y: r[1], width: r[2], height: r[3])
        let d = Data(bytes.dropFirst(16))
        guard d.count >= 6 else { throw Wire.WireError.badFrame }
        var at = 6, sets: [Data] = []
        for _ in 0..<Int(d[5]) {
            guard d.count >= at + 4 else { throw Wire.WireError.badFrame }
            let n = Int(d.be32(at: at)); at += 4
            guard d.count - at >= n else { throw Wire.WireError.badFrame }
            sets.append(Data(d[at..<(at + n)])); at += n
        }
        return VideoPacket(rect: rect, codec: d[4] & 2 == 2 ? .h264 : .hevc, sequence: d.be32(at: 0), keyframe: d[4] & 1 == 1, parameterSets: sets, data: Data(d[at...]))
    }
}

private extension Data {
    mutating func append(be v: UInt32) { Swift.withUnsafeBytes(of: v.bigEndian) { append(contentsOf: $0) } }
    func be32(at offset: Int) -> UInt32 { (0..<4).reduce(0) { $0 << 8 | UInt32(self[startIndex + offset + $1]) } }
}

extension Wire {
    static func validName(_ value: String, limit: Int = 256) -> Bool {
        (1...limit).contains(value.utf8.count) && value.unicodeScalars.allSatisfy {
            switch $0.value {
            case 0...31, 127...159, 0x061C, 0x200E, 0x200F, 0x202A...0x202E, 0x2066...0x2069: false
            default: true
            }
        }
    }
}

/// 接続ごとに1個。呼び出し側は MainActor で outbound の直後に同期的に send を呼ぶ。
struct WireChannel {
    private var decoder = WireDecoder(limit: Wire.maxHandshakeFrame)
    private var tx: SealedStream?
    private var rx: SealedStream?
    var authenticatedLimit: Int {
        get { decoder.limit }
        set { decoder.limit = newValue }
    }

    mutating func secure(_ keys: SessionSecrets, client: Bool) {
        precondition(tx == nil)
        tx = SealedStream(key: client ? keys.clientToHost : keys.hostToClient)
        rx = SealedStream(key: client ? keys.hostToClient : keys.clientToHost)
    }

    mutating func outbound(_ frame: Data, limit: Int) throws -> Data {
        guard frame.count >= 5, frame.count - 4 + (tx == nil ? 0 : 17) <= limit else {
            throw Wire.WireError.tooLarge
        }
        return try tx?.seal(kind: frame[frame.startIndex + 4], Data(frame.dropFirst(5))) ?? frame
    }

    mutating func append(_ data: Data) { decoder.append(data) }

    mutating func next() throws -> WireDecoder.Frame? {
        guard let frame = try decoder.next() else { return nil }
        if rx == nil, case .json = frame { return frame }
        guard case .sealed(let data) = frame, let plain = try rx?.open(data),
              plain.kind != Wire.Kind.sealed.rawValue else { throw Wire.WireError.badFrame }
        return try WireDecoder.frame(plain.kind, plain.body)
    }
}
