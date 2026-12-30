import CryptoKit
import CoreGraphics
import Foundation

// スリープ中も登録番号の期限を進める。
enum HostClock {
    static var now: Double { Double(clock_gettime_nsec_np(CLOCK_MONOTONIC)) / 1_000_000_000 }
}

struct PairWindow {
    let deadline: TimeInterval
    private(set) var owner: UUID?
    private(set) var revealed = false

    init(now: TimeInterval) { deadline = now + 180 }

    mutating func reserve(_ id: UUID, now: TimeInterval) -> Bool {
        guard now < deadline, owner == nil else { return false }
        owner = id
        return true
    }

    mutating func reveal(_ id: UUID, now: TimeInterval) -> Bool {
        guard now < deadline, owner == id, !revealed else { return false }
        revealed = true
        return true
    }

    mutating func release(_ id: UUID) {
        if owner == id && !revealed { owner = nil }
    }
}

struct Handshake {
    enum Step {
        case reply(HostMessage)
        case opened(HostMessage, SessionSecrets)
        case prompt(String, String, SessionSecrets)
        case accept(String, Data)
        case deny(DenyReason)
        case close
    }
    private enum Phase {
        case hello
        case reveal(SecureHandshake.Mode, Data)
        case identify(SecureHandshake.Mode, SessionSecrets)
        case finished
    }
    let id = UUID()
    private let key = Curve25519.KeyAgreement.PrivateKey()
    private let nonce = WireAuth.randomBytes()
    private var phase = Phase.hello
    var initial: Bool { if case .hello = phase { return true }; return false }

    mutating func step(_ message: ClientMessage, pairing: inout PairWindow?, now: TimeInterval,
                       lookup: (String) throws -> Data?) -> Step {
        let previous = phase
        phase = .finished
        switch (previous, message) {
        case let (.hello, .hello(version, mode, client)):
            guard version == Wire.protocolVersion else { return .deny(.version) }
            guard client.count == 32 else { return .close }
            if mode == .pair && pairing?.reserve(id, now: now) != true { return .deny(.pairingClosed) }
            phase = .reveal(mode, client)
            let host = key.publicKey.rawRepresentation
            return .reply(.offer(version: version, key: host,
                commit: SecureHandshake.commit(hostKey: host, clientKey: client, hostNonce: nonce)))
        case let (.reveal(mode, client), .reveal(nc)):
            guard let secrets = try? SecureHandshake.secrets(key, isClient: false, peerKey: client,
                mode: mode, clientNonce: nc, hostNonce: nonce) else { return .close }
            if mode == .pair && pairing?.reveal(id, now: now) != true { return .deny(.pairingClosed) }
            phase = .identify(mode, secrets)
            return .opened(.open(nonce: nonce), secrets)
        case let (.identify(.pair, secrets), .pair(device, name)):
            guard pairing?.owner == id, Wire.validName(device, limit: 128), Wire.validName(name) else { return .close }
            return .prompt(device, name, secrets)
        case let (.identify(.auth, secrets), .auth(device, proof)):
            guard Wire.validName(device, limit: 128) else { return .close }
            do {
                guard let bytes = try lookup(device) else { return .deny(.badKey) }
                let stored = SymmetricKey(data: bytes)
                guard secrets.verify(proof, key: stored, side: .client) else { return .deny(.badKey) }
                return .accept(device, secrets.proof(key: stored, side: .host))
            } catch { return .deny(.unavailable) }
        default: return .close
        }
    }
}

// 圧縮中も数に含め、送信済みの番号だけを確認できる。
struct FrameWindow {
    var fps = 30
    var capacity: Int { min(16, max(4, Int(ceil(Double(fps) * 0.13)))) }
    private var sent: [UInt32] = []
    private var next: UInt32 = 1
    private(set) var encoding: UInt32?
    private(set) var pending = false

    var count: Int { sent.count }
    mutating func update() { pending = true }

    /// iPhone が映像を見失ったとき。確認の来ない古いフレームを忘れ、枠を空けて送り直す
    mutating func restart() { sent.removeAll(); pending = true }

    mutating func begin() -> UInt32? {
        guard pending, encoding == nil, sent.count < capacity else { return nil }
        pending = false
        encoding = next
        next &+= 1
        return encoding
    }

    mutating func skip(_ sequence: UInt32) {
        guard sequence == encoding else { return }
        encoding = nil
        next = sequence
    }

    mutating func finish(_ sequence: UInt32, success: Bool) {
        guard sequence == encoding else { return }
        encoding = nil
        if success { sent.append(sequence) } else { pending = true }
    }

    mutating func ack(_ sequence: UInt32) {
        if let i = sent.firstIndex(of: sequence) { sent.removeFirst(i + 1) }
    }
}

extension StreamConfig {
    var bounded: Self {
        Self(maxWidth: min(4096, max(320, maxWidth)), fps: min(120, max(1, fps)),
             bitrate: min(40_000_000, max(250_000, bitrate)))
    }
}

enum InputRules {
    static func valid(_ message: ClientMessage) -> Bool {
        switch message {
        case let .move(dx, dy), let .moveTo(dx, dy): return abs(dx) <= 100_000 && abs(dy) <= 100_000
        case let .scroll(dx, dy, _, _): return abs(dx) <= 10_000 && abs(dy) <= 10_000
        case .magnify(let delta, _): return abs(delta) <= 2
        case .button(_, _, let count): return (1...3).contains(count)
        case .key(let code, let modifiers): return code <= 127 && (0...15).contains(modifiers.rawValue)
        case .text(let text): return text.utf8.count <= 8192
        case .system: return true
        default: return false
        }
    }

    static func constrain(_ p: CGPoint, screens: [CGRect]) -> CGPoint {
        screens.map {
            CGPoint(x: max($0.minX, min($0.maxX - 1, p.x)), y: max($0.minY, min($0.maxY - 1, p.y)))
        }.min { hypot($0.x - p.x, $0.y - p.y) < hypot($1.x - p.x, $1.y - p.y) } ?? p
    }

    // 空の配列は Return。
    static func chunks(_ text: String) -> [[UInt16]] {
        var result: [[UInt16]] = [], part: [UInt16] = []
        for scalar in text.replacingOccurrences(of: "\r\n", with: "\n").unicodeScalars {
            let newline = scalar == "\n" || scalar == "\r"
            if !part.isEmpty && (newline || part.count + scalar.utf16.count > 20) {
                result.append(part)
                part = []
            }
            if newline { result.append([]) } else { part.append(contentsOf: scalar.utf16) }
        }
        if !part.isEmpty { result.append(part) }
        return result
    }
}
