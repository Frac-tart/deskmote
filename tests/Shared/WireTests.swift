import CryptoKit
import Foundation
import Testing
#if os(iOS)
@testable import MacRemote
#else
@testable import MacRemoteHost
#endif

struct WireTests {
    @Test func splitDelivery() throws {
        let m = HostMessage.focus(editable: true, secure: false, rect: .init(x: 1, y: 2, width: 3, height: 4), byClick: true)
        let v = VideoPacket(sequence: 7, keyframe: true, parameterSets: [Data([1, 2]), Data(), Data([3])], data: Data(repeating: 9, count: 5000))
        var d = WireDecoder(limit: Wire.maxFrame), got: [WireDecoder.Frame] = []
        for byte in try WireEncoder.frame(m) + WireEncoder.frame(v) + WireEncoder.frame(m) {
            d.append(Data([byte])); while let f = try d.next() { got.append(f) }
        }
        #expect(got.count == 3 && got[1] == .video(v))
        guard case .json(let j) = got[2] else { Issue.record("json ではない"); return }
        #expect(try JSONDecoder().decode(HostMessage.self, from: j) == m)
    }
    @Test func rejectsBadFrames() {
        var big = WireDecoder(limit: 100); big.append(Data([0, 0, 1, 0])); #expect(throws: Wire.WireError.tooLarge) { try big.next() }
        var zero = WireDecoder(limit: 100); zero.append(Data([0, 0, 0, 0])); #expect(throws: Wire.WireError.badFrame) { try zero.next() }
        // 中身より長いパラメータの長さ
        var lie = WireDecoder(limit: 100); lie.append(Data([0, 0, 0, 11, 2, 0, 0, 0, 1, 1, 1, 0xff, 0xff, 0xff, 0xff])); #expect(throws: Wire.WireError.badFrame) { try lie.next() }
    }
    @Test func goldenAndTampering() throws {
        // protocol2-golden.json の値を使う。iOS テストではソースのパスを開けない。
        func hex(_ data: Data) -> String { data.map { String(format: "%02x", $0) }.joined() }
        let c = try Curve25519.KeyAgreement.PrivateKey(rawRepresentation: Data(1...32))
        let h = try Curve25519.KeyAgreement.PrivateKey(rawRepresentation: Data(101...132))
        let nc = Data(repeating: 0xc1, count: 32), nh = Data(repeating: 0xa7, count: 32)
        let hk = h.publicKey.rawRepresentation, ck = c.publicKey.rawRepresentation
        #expect(hex(SecureHandshake.commit(hostKey: hk, clientKey: ck, hostNonce: nh)) ==
                "31b1faf713b4f6f0f0a9c6f3b9a2c7f2b9fb679d869c1c58f5e7f259db640573")
        for mode in [SecureHandshake.Mode.auth, .pair] {
            let keys = try SecureHandshake.secrets(c, isClient: true, peerKey: hk, mode: mode, clientNonce: nc, hostNonce: nh)
            let host = try SecureHandshake.secrets(h, isClient: false, peerKey: ck, mode: mode, clientNonce: nc, hostNonce: nh)
            #expect(keys.code == (mode == .pair ? "075680" : "895456"))
            #expect(hex(keys.proof(key: keys.registration, side: .host)) == (mode == .pair
                ? "22cb8732bcd5bc316503cf84f0fa824f960a7db054780a473af0a1eeea2a0ebf"
                : "a3b18df7d6efb1cbe6c2d7b16d4a36e96ae3d5c249607adac990cb0d8cbaf69e"))
            var tx = WireChannel(), rx = WireChannel()
            tx.secure(keys, client: true)
            rx.secure(host, client: false)
            let expected = mode == .pair
                ? ["000000190399533cb8957966dedbaabf7df517efd38959a4056fd6b9d1", "000000190348f639a669ed3933c51b9eb1232df4003efdde7527c4d4cc"]
                : ["00000019036811deaba2dc611bf1fad224606ebe52a0c8d959e64c8933", "0000001903245fe2f0fc66d1efa93410eb302224bb489f2384210e0ab4"]
            for i in 0...1 {
                let body = Data("frame \(i)".utf8)
                let plain = Data([0, 0, 0, 8, 1]) + body
                let frame = try tx.outbound(plain, limit: 4096)
                #expect(hex(frame) == expected[i])
                var bad = frame
                bad[5] ^= 1
                for input in [bad, plain] {
                    var copy = rx
                    copy.append(input)
                    #expect(throws: (any Error).self) { try copy.next() }
                }
                rx.append(frame)
                #expect(try rx.next() == .json(body))
            }
        }
    }

    @Test func namesAndVideo() throws {
        #expect(!Wire.validName("a\u{202e}b"))
        #expect(!Wire.validName(String(repeating: "あ", count: 86)))
        let packet = VideoPacket(codec: .h264, sequence: 2, keyframe: true, parameterSets: [Data([1]), Data([2])], data: Data([3]))
        var decoder = WireDecoder(limit: 4096)
        decoder.append(WireEncoder.frame(packet))
        #expect(try decoder.next() == .video(packet))
    }
}
