import CryptoKit
import Foundation

func fastBE<T: FixedWidthInteger>(_ v: T) -> Data { withUnsafeBytes(of: v.bigEndian) { Data($0) } }

/// 受信したバイト列を先頭から読む。長さが足りない場合は例外を返す。
/// データグラムごとに作り、最後に rest が空か確かめる。
struct FastReader {
    var rest: Data
    init(_ data: Data) { rest = data }
    mutating func take(_ n: Int) throws -> Data {
        guard n >= 0, rest.count >= n else { throw Wire.WireError.badFrame }
        defer { rest = rest.dropFirst(n) }
        return Data(rest.prefix(n))
    }
    mutating func number<T: FixedWidthInteger>(_ type: T.Type) throws -> T {
        try take(MemoryLayout<T>.size).withUnsafeBytes { T(bigEndian: $0.loadUnaligned(as: T.self)) }
    }
    mutating func byte() throws -> Int { Int(try number(UInt8.self)) }
    mutating func real(_ wide: Bool = false) throws -> Double {
        let x = wide ? Double(bitPattern: try number(UInt64.self)) : Double(Float(bitPattern: try number(UInt32.self)))
        guard x.isFinite else { throw Wire.WireError.badFrame }
        return x
    }
}

/// TCP 接続ごとに1個だけ作り、同じ直列キューで使い続ける。切り替え時も作り直さない。
/// seal と open の平文は種類を含む。newest のときだけ相手のアドレスを更新する。
final class FastChannel {
    private let id: Data, tx: SymmetricKey, rx: SymmetricKey
    private(set) var sent: UInt64 = 0, highest: UInt64 = 0
    private var seen = [UInt64](repeating: 0, count: 1024)
    init(_ keys: SessionSecrets, client: Bool) {
        id = keys.udpID
        tx = client ? keys.udpClientToHost : keys.udpHostToClient
        rx = client ? keys.udpHostToClient : keys.udpClientToHost
    }
    func seal(_ body: Data) throws -> Data {
        guard (1...1168).contains(body.count), sent < UInt64.max else { throw Wire.WireError.tooLarge }
        sent += 1
        let n = fastBE(sent)
        let header = id + n
        let box = try ChaChaPoly.seal(
            body, using: tx, nonce: ChaChaPoly.Nonce(data: Data(count: 4) + n), authenticating: header)
        return header + box.ciphertext + box.tag
    }
    func open(_ packet: Data) -> (sequence: UInt64, newest: Bool, body: Data)? {
        guard (33...1200).contains(packet.count), packet.prefix(8) == id else { return nil }
        let bytes = packet.dropFirst(8).prefix(8)
        let n = bytes.reduce(UInt64(0)) { $0 << 8 | UInt64($1) }
        let i = Int(n & 1023)
        guard n > 0, n > highest || highest - n < 1024, seen[i] != n,
            let box = try? ChaChaPoly.SealedBox(combined: Data(count: 4) + bytes + packet.dropFirst(16)),
            let body = try? ChaChaPoly.open(box, using: rx, authenticating: packet.prefix(16))
        else { return nil }
        let newer = n > highest
        highest = max(highest, n)
        seen[i] = n
        return (n, newer, body)
    }
    // bit 0 は最大番号の1つ前。各バイトは下位ビットから使う。
    var mask: Data {
        var d = Data(count: 32)
        for i in 0..<256 where highest > UInt64(i + 1) {
            let n = highest - UInt64(i + 1)
            if seen[Int(n & 1023)] == n { d[i / 8] |= 1 << (i % 8) }
        }
        return d
    }
}

/// state の平文を往復変換する。ポインタの予測には mx と my を使う。
/// done は FastInputSender.ack に渡す。
struct FastState {
    var done: UInt32
    var x, y, mx, my: Double
    var data: Data {
        Data([1]) + fastBE(done) + fastBE(Float(x).bitPattern) + fastBE(Float(y).bitPattern) + fastBE(mx.bitPattern)
            + fastBE(my.bitPattern)
    }
    static func parse(_ data: Data) throws -> Self {
        var r = FastReader(data)
        guard data.count == 29, try r.byte() == 1 else { throw Wire.WireError.badFrame }
        return try Self(done: r.number(UInt32.self), x: r.real(), y: r.real(), mx: r.real(true), my: r.real(true))
    }
}

/// 操作を append し、nextTime（秒）以降に packet を呼ぶ。tcp なら .input(body)、
/// それ以外は Data([2])+body を暗号化する。両経路の確認を ack に渡す。
struct FastInputSender {
    private var pending: [(ClientMessage, Data, Data)] = []
    private var first: UInt32 = 1, sent = 0
    private(set) var mx = 0.0, my = 0.0
    private var dirty = false, last = -Double.infinity
    private var point: Data { fastBE(mx.bitPattern) + fastBE(my.bitPattern) }
    private static let phases: [GesturePhase] = [.began, .changed, .ended, .cancelled]
    mutating func append(_ message: ClientMessage) throws {
        var m = message
        if case .move(let x, let y) = m {
            guard abs(mx + x) < 1e12, abs(my + y) < 1e12 else { throw Wire.WireError.badFrame }
            mx += x
            my += y
            dirty = true
            return
        }
        if pending.count > sent, let old = pending.last, old.2 == point {
            switch (old.0, m) {
            case (.scroll(let a, let b, .changed, let c), .scroll(let x, let y, .changed, let d))
            where c == d && abs(a + x) <= 10000 && abs(b + y) <= 10000:
                m = .scroll(dx: a + x, dy: b + y, phase: .changed, momentum: c)
                pending.removeLast()
            case (.magnify(let a, .changed), .magnify(let b, .changed)) where abs(a + b) <= 2:
                m = .magnify(delta: a + b, phase: .changed)
                pending.removeLast()
            default: break
            }
        }
        let b: Data
        switch m {
        case .scroll(let x, let y, let p, let v):
            b =
                Data([1]) + fastBE(Float(x).bitPattern) + fastBE(Float(y).bitPattern) + [
                    UInt8(Self.phases.firstIndex(of: p)!), v ? 1 : 0,
                ]
        case .magnify(let d, let p):
            b = Data([2]) + fastBE(Float(d).bitPattern) + [UInt8(Self.phases.firstIndex(of: p)!)]
        default:
            let encoder = JSONEncoder()
            encoder.outputFormatting = .sortedKeys
            b = try encoder.encode(m)
        }
        guard b.count <= 48000, pending.count < 1024, Int(first) + pending.count < Int(UInt32.max) else {
            throw Wire.WireError.tooLarge
        }
        pending.append((m, b, point))
        dirty = true
    }
    mutating func ack(_ n: UInt32) {
        guard n >= first, Int(n - first) < sent else { return }
        let k = Int(n - first) + 1
        pending.removeFirst(k)
        sent -= k
        first = n + 1
        if !pending.isEmpty && sent == 0 { dirty = true }
    }
    /// 状態に載った累計と異なるときは、最後の移動だけが消えないよう再送する。
    mutating func ack(_ state: FastState) {
        ack(state.done)
        if state.mx != mx || state.my != my { dirty = true }
    }
    func nextTime(slow: Bool = false) -> Double {
        dirty ? last + 0.008 : pending.isEmpty ? .infinity : last + (slow ? 0.040 : 0.020)
    }
    mutating func packet(now: Double, udp: Bool, slow: Bool = false) -> (tcp: Bool, body: Data)? {
        guard now >= nextTime(slow: slow) else { return nil }
        let tcp = !udp || (pending.first?.1.count ?? 0) + 39 > 1167
        var d = fastBE(first) + [0]
        var count = 0
        for (_, b, p) in pending {
            if count >= 255 || d.count + b.count + 34 > (tcp ? 48500 : 1167) { break }
            d += p + fastBE(UInt16(b.count)) + b
            count += 1
        }
        d[4] = UInt8(count)
        d += count < pending.count ? pending[count].2 : point
        sent = max(sent, count)
        last = now
        dirty = false
        return (tcp, d)
    }
    fileprivate static func decode(_ b: Data) throws -> ClientMessage {
        var r = FastReader(b)
        func phase(_ i: Int) throws -> GesturePhase {
            guard i < phases.count else { throw Wire.WireError.badFrame }
            return phases[i]
        }
        switch try r.byte() {
        case 1 where b.count == 11 && b.last! <= 1:
            return try .scroll(dx: r.real(), dy: r.real(), phase: phase(r.byte()), momentum: r.byte() == 1)
        case 2 where b.count == 6: return try .magnify(delta: r.real(), phase: phase(r.byte()))
        case 123:
            let m = try JSONDecoder().decode(ClientMessage.self, from: b)
            switch m {
            case .button, .key, .system, .text, .source, .stream, .moveTo, .viewport, .targets, .readText, .replaceText:
                return m
            default: break
            }
        default: break
        }
        throw Wire.WireError.badFrame
    }
}

/// TCP と UDP で共有し、種類を除いた束を receive に渡す。UDP では通し番号も渡す。
/// 戻り値を順に処理し、done・mx・my を state に載せる。
struct FastInputReceiver {
    private(set) var done: UInt32 = 0, mx = 0.0, my = 0.0
    private var last: UInt64 = 0
    mutating func receive(_ body: Data, sequence: UInt64? = nil) throws -> [ClientMessage] {
        guard body.count <= 48500 else { throw Wire.WireError.tooLarge }
        var r = FastReader(body)
        let first = Int(try r.number(UInt32.self))
        let count = try r.byte()
        guard first > 0, first + count <= Int(UInt32.max), first <= Int(done) + 1 else { return [] }
        var x = mx
        var y = my
        var out = [ClientMessage]()
        func move() throws {
            let a = try r.real(true)
            let b = try r.real(true)
            guard abs(a - x) <= 100000, abs(b - y) <= 100000 else { throw Wire.WireError.badFrame }
            if x != a || y != b {
                out.append(.move(dx: a - x, dy: b - y))
                x = a
                y = b
            }
        }
        for i in 0..<count {
            if first + i > Int(done) { try move() } else { _ = try r.take(16) }
            let size = Int(try r.number(UInt16.self))
            let b = try r.take(size)
            if first + i > Int(done) { out.append(try FastInputSender.decode(b)) }
        }
        guard r.rest.count == 16 else { throw Wire.WireError.badFrame }
        if first + count > Int(done), sequence.map({ $0 > last }) ?? true { try move() }
        last = max(last, sequence ?? 0)
        mx = x
        my = y
        done = max(done, UInt32(first + count - 1))
        return out
    }
}

/// 種類込みの音声を parse し、再生済みの番号を除いて古い順に渡す。
/// 最初のパケットと、前の音声が収まらない場合は current だけを返す。
enum FastAudio {
    static func parse(_ data: Data) throws -> [AudioPacket] {
        var r = FastReader(data)
        guard data.count <= 1168, try r.byte() == 3 else { throw Wire.WireError.badFrame }
        let n = try r.number(UInt32.self)
        let size = Int(try r.number(UInt16.self))
        let current = try r.take(size)
        let prior = Int(try r.number(UInt16.self))
        guard size > 0, prior == r.rest.count else { throw Wire.WireError.badFrame }
        var packets = [AudioPacket]()
        if prior > 0 { packets.append(.init(sequence: n &- 1, data: Data(r.rest))) }
        packets.append(.init(sequence: n, data: current))
        return packets
    }
}
