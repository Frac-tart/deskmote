import CryptoKit
import Foundation

/// 通信の決まり 2 の計算。手順は docs/protocol-2.md。Windows 側（src/HostWin）と同じ結果になること。
enum SecureHandshake {
    enum Mode: String, Codable, Sendable { case auth, pair }
    enum Failure: Error, Equatable { case badLength, weakKey, badCommit }

    static func commit(hostKey: Data, clientKey: Data, hostNonce: Data) -> Data {
        Data(SHA256.hash(data: label("commit") + hostKey + clientKey + hostNonce))
    }

    /// 相手の公開鍵と乱数から、この接続だけで使う鍵を求める。
    static func secrets(_ mine: Curve25519.KeyAgreement.PrivateKey, isClient: Bool, peerKey: Data,
                        mode: Mode, clientNonce: Data, hostNonce: Data) throws -> SessionSecrets {
        guard peerKey.count == 32, clientNonce.count == 32, hostNonce.count == 32 else { throw Failure.badLength }
        let shared: SharedSecret
        do { shared = try mine.sharedSecretFromKeyAgreement(with: .init(rawRepresentation: peerKey)) }
        catch { throw Failure.weakKey }
        let bytes = shared.withUnsafeBytes { Data($0) }
        guard bytes.reduce(0, |) != 0 else { throw Failure.weakKey }
        let own = mine.publicKey.rawRepresentation
        let transcript = Data(SHA256.hash(data: label("transcript") + Data([2, mode == .auth ? 1 : 2])
            + (isClient ? own + peerKey : peerKey + own) + clientNonce + hostNonce))
        return SessionSecrets(transcript: transcript,
                              prk: HKDF<SHA256>.extract(inputKeyMaterial: SymmetricKey(data: bytes), salt: transcript))
    }

    fileprivate static func label(_ name: String) -> Data { Data("deskmote-2 \(name)".utf8) }
}

struct SessionSecrets: Sendable {
    let transcript: Data
    let udpID: Data
    let udpClientToHost, udpHostToClient: SymmetricKey
    let clientToHost, hostToClient, registration: SymmetricKey
    /// 登録のとき iPhone に出し、PC に入力する6桁
    let code: String

    fileprivate init(transcript: Data, prk: HashedAuthenticationCode<SHA256>) {
        func expand(_ name: String, _ count: Int) -> SymmetricKey {
            HKDF<SHA256>.expand(pseudoRandomKey: prk, info: SecureHandshake.label(name), outputByteCount: count)
        }
        self.transcript = transcript
        clientToHost = expand("c2h", 32)
        hostToClient = expand("h2c", 32)
        udpID = expand("udp id", 8).withUnsafeBytes { Data($0) }
        udpClientToHost = expand("udp c2h", 32)
        udpHostToClient = expand("udp h2c", 32)
        registration = expand("register", 32)
        let number = expand("code", 8).withUnsafeBytes { $0.reduce(UInt64(0)) { $0 << 8 | UInt64($1) } }
        code = String(format: "%06d", Int(number % 1_000_000))
    }

    func proof(key: SymmetricKey, side: WireAuth.Side) -> Data {
        Data(HMAC<SHA256>.authenticationCode(for: SecureHandshake.label(side.rawValue) + transcript, using: key))
    }

    /// 比べる時間が中身に左右されない方法で確かめる
    func verify(_ proof: Data, key: SymmetricKey, side: WireAuth.Side) -> Bool {
        HMAC<SHA256>.isValidAuthenticationCode(proof, authenticating: SecureHandshake.label(side.rawValue) + transcript, using: key)
    }
}

/// 片方の向きの暗号化。送る順と届く順が同じであることを前提に、通し番号を nonce に使う。
struct SealedStream: Sendable {
    static let kind: UInt8 = 3
    private let key: SymmetricKey
    private var counter: UInt64 = 0
    init(key: SymmetricKey) { self.key = key }

    /// 長さと種類を含む、そのまま送れるフレームを作る
    mutating func seal(kind: UInt8, _ body: Data) throws -> Data {
        var plain = Data(capacity: body.count + 1)
        plain.append(kind)
        plain.append(body)
        let header = Self.header(sealedCount: plain.count + 16)
        let box = try ChaChaPoly.seal(plain, using: key, nonce: next(), authenticating: header)
        return header + box.ciphertext + box.tag
    }

    /// 種類 3 のフレームの中身（種類の1バイトより後ろ）を戻す
    mutating func open(_ sealed: Data) throws -> (kind: UInt8, body: Data) {
        guard sealed.count >= 17 else { throw Wire.WireError.badFrame }
        let box = try ChaChaPoly.SealedBox(nonce: next(), ciphertext: sealed.dropLast(16), tag: sealed.suffix(16))
        let plain = try ChaChaPoly.open(box, using: key, authenticating: Self.header(sealedCount: sealed.count))
        guard let kind = plain.first else { throw Wire.WireError.badFrame }
        return (kind, Data(plain.dropFirst()))
    }

    private mutating func next() throws -> ChaChaPoly.Nonce {
        defer { counter += 1 }
        return try ChaChaPoly.Nonce(data: Data(count: 4) + withUnsafeBytes(of: counter.bigEndian) { Data($0) })
    }

    private static func header(sealedCount: Int) -> Data {
        withUnsafeBytes(of: UInt32(sealedCount + 1).bigEndian) { Data($0) } + [kind]
    }
}
