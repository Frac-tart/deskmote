import CryptoKit
import Foundation
import Testing
@testable import MacRemoteHost

struct HostTests {
    @Test func exclusiveWindow() {
        var pair = PairWindow(now: 2)
        let a = UUID(), b = UUID()
        let first = pair.reserve(a, now: 3)
        #expect(first)
        let other = pair.reserve(b, now: 4)
        #expect(!other)
        pair.release(a)
        let reserved = pair.reserve(b, now: 5)
        #expect(reserved)
        let opened = pair.reveal(b, now: 6)
        #expect(opened)
        pair.release(b)
        let repeated = pair.reveal(b, now: 7)
        let reused = pair.reserve(a, now: 7)
        #expect(!repeated && !reused)
        var expired = PairWindow(now: 2)
        _ = expired.reserve(a, now: 3)
        let late = expired.reveal(a, now: 182)
        #expect(!late)
    }

    @Test func unavailableKeychain() {
        var handshake = Handshake()
        var window: PairWindow?
        let client = Curve25519.KeyAgreement.PrivateKey().publicKey.rawRepresentation
        func step(_ message: ClientMessage) -> Handshake.Step {
            handshake.step(message, pairing: &window, now: 0) { _ in throw CocoaError(.fileReadNoPermission) }
        }
        _ = step(.hello(version: 2, mode: .auth, key: client))
        _ = step(.reveal(nonce: WireAuth.randomBytes()))
        guard case .deny(.unavailable) = step(.auth(deviceID: "phone", mac: WireAuth.randomBytes())) else {
            Issue.record("鍵を読めない場合の応答が違います"); return
        }
    }

    @Test func capacity() {
        let pending = [("a", true), ("b", false), ("a", false)]
        #expect(Transport.eviction(pending, "a") == 2)
        #expect(Transport.eviction(pending, "b") == nil)
        #expect(Transport.eviction(pending + (0..<5).map { (String($0), false) }, "new") == 1)
    }

    @Test func orderAndAuthentication() {
        let client = Curve25519.KeyAgreement.PrivateKey().publicKey.rawRepresentation
        var window: PairWindow? = PairWindow(now: 0)
        var handshake = Handshake()
        let stored = WireAuth.randomBytes()
        func step(_ message: ClientMessage, key: Data? = nil) -> Handshake.Step {
            handshake.step(message, pairing: &window, now: 1) { _ in key }
        }
        for mode in [SecureHandshake.Mode.auth, .pair] {
            handshake = Handshake()
            guard case .reply(.offer) = step(.hello(version: 2, mode: mode, key: client)),
                  case .opened(.open, let secrets) = step(.reveal(nonce: WireAuth.randomBytes())) else {
                Issue.record("鍵交換に失敗しました"); return
            }
            let auth = ClientMessage.auth(deviceID: "phone", mac: secrets.proof(key: SymmetricKey(data: stored), side: .client))
            if mode == .auth {
                guard case .accept("phone", _) = step(auth, key: stored) else { Issue.record("認証失敗"); return }
            } else {
                guard case .close = step(auth, key: stored) else { Issue.record("登録中に認証を許可しました"); return }
            }
            guard case .close = step(.reveal(nonce: WireAuth.randomBytes())) else { Issue.record("open を再送しました"); return }
        }
        handshake = Handshake()
        guard case .close = step(.ping(1)) else { Issue.record("認証前に操作を受け付けました"); return }
        handshake = Handshake()
        _ = step(.hello(version: 2, mode: .auth, key: client))
        _ = step(.reveal(nonce: WireAuth.randomBytes()))
        guard case .deny(.badKey) = step(.auth(deviceID: "removed", mac: stored)) else {
            Issue.record("削除した登録が使えます"); return
        }
    }

    #if DEBUG
    @Test func ephemeralRegistry() throws {
        var registry = try Registry(ephemeral: true)
        let key = WireAuth.randomBytes()
        let added = registry.add("id", name: "Phone", key: key)
        #expect(added)
        let replacement = WireAuth.randomBytes()
        let duplicate = registry.add("id", name: "Other", key: replacement)
        #expect(duplicate)
        #expect(try registry.key("id") == replacement)
        let removed = registry.remove("id")
        #expect(removed)
        #expect(try registry.key("id") == nil)
        #expect(registry.names.isEmpty)
    }
    #endif

    @Test func updateWhileEncoding() {
        var window = FrameWindow()
        window.update()
        #expect(window.begin() == 1)
        window.update()
        window.finish(1, success: true)
        #expect(window.begin() == 2)
        window.finish(2, success: false)
        #expect(window.begin() == 3)
        window.finish(3, success: true)
        #expect(window.begin() == nil)
    }

    @Test func lastFrame() {
        var window = FrameWindow()
        for seq: UInt32 in 1...4 {
            window.update()
            #expect(window.begin() == seq)
            #expect(window.begin() == nil)
            window.finish(seq, success: true)
        }
        for _ in 0..<30 { window.update(); #expect(window.begin() == nil) }
        window.ack(8)
        #expect(window.begin() == nil)
        window.ack(2)
        #expect(window.begin() == 5)
        window.finish(5, success: true)
        #expect(window.begin() == nil)
    }

    @Test func unicode() {
        let text = String(repeating: "あ", count: 19) + "🌸日\r\n\n本"
        let parts = InputRules.chunks(text)
        #expect(parts.map(\.count) == [19, 3, 0, 0, 1])
        #expect(String(decoding: parts[1], as: UTF16.self) == "🌸日")
    }

    @Test func limits() {
        for n in [Double.nan, .infinity, -.infinity, .greatestFiniteMagnitude] {
            #expect(!InputRules.valid(.move(dx: n, dy: 0)))
            #expect(!InputRules.valid(.scroll(dx: 0, dy: n, phase: .changed, momentum: false)))
            #expect(!InputRules.valid(.magnify(delta: n, phase: .began)))
        }
        #expect(!InputRules.valid(.text(String(repeating: "あ", count: 3000))))
        #expect(!InputRules.valid(.button(.left, down: true, clickCount: .max)))
        let cfg = StreamConfig(maxWidth: .max, fps: .min, bitrate: .max).bounded
        #expect(cfg == StreamConfig(maxWidth: 4096, fps: 1, bitrate: 40_000_000))
        let screens = [CGRect(x: -100, y: 0, width: 100, height: 50), CGRect(x: 0, y: 0, width: 300, height: 200)]
        #expect(InputRules.constrain(CGPoint(x: -120, y: 90), screens: screens) == CGPoint(x: -100, y: 49))
    }

    @Test func onlyTunnelAddressesInRange() {
        for name in ["en0", "lo0", "bridge0", "xutun0", ""] {
            #expect(!Addresses.eligible(0x64400001, interface: name))
        }
        #expect(Addresses.eligible(0x64400000, interface: "utun12"))
        #expect(Addresses.eligible(0x647fffff, interface: "utun12"))
        #expect(!Addresses.eligible(0x64800000, interface: "utun12"))
        #expect(!Addresses.eligible(0x643fffff, interface: "utun12"))
    }
}

struct KeyframeRequestTests {
    @Test func sendsEvenWhenWindowIsFull() {
        var window = FrameWindow()
        for _ in 0..<4 { window.update(); if let n = window.begin() { window.finish(n, success: true) } }
        window.update()
        #expect(window.begin() == nil)
        window.restart()
        #expect(window.begin() != nil)
    }
}

struct FeatureTests {
    @Test func names() {
        for raw in ["", "..", "...", "CON.txt", "aux", "lpt2.pdf", "PRN ", "COM¹", "../."] {
            #expect(FileNames.clean(raw) == "ファイル")
        }
        #expect(FileNames.clean("../dir\\...資:料\u{202e}\n.pdf. ") == "資料.pdf")
        #expect(FileNames.candidate("資料.pdf", 2) == "資料 2.pdf")
        let long = FileNames.clean(String(repeating: "雪", count: 200) + ".png")
        #expect(long.utf8.count <= 255)
        #expect(FileNames.candidate(long, 100).utf8.count <= 255)
        #expect(FileNames.candidate(long, 100).hasSuffix(" 100.png"))
    }

    @Test func fileSafety() throws {
        let fm = FileManager.default
        let base = try #require(realpath(fm.temporaryDirectory.path, nil))
        defer { free(base) }
        let folder = URL(fileURLWithPath: String(cString: base)).appendingPathComponent(UUID().uuidString)
        try fm.createDirectory(at: folder, withIntermediateDirectories: false)
        defer { try? fm.removeItem(at: folder) }
        let first = folder.appendingPathComponent("a.txt")
        try Data([1]).write(to: first)
        let link = folder.appendingPathComponent("a 2.txt")
        try fm.createSymbolicLink(at: link, withDestinationURL: first)
        let part = try PartialFile(directory: folder, size: 1)
        try part.write(Data([2]))
        try part.finish("a.txt")
        #expect(try Data(contentsOf: first) == Data([1]))
        #expect(try Data(contentsOf: link) == Data([1]))
        let third = folder.appendingPathComponent("a 3.txt")
        #expect(try Data(contentsOf: third) == Data([2]))
        #expect(getxattr(third.path, "com.apple.quarantine", nil, 0, 0, 0) > 0)
        _ = try PartialFile(directory: folder, size: 100)
        #expect(try fm.contentsOfDirectory(atPath: folder.path).count == 3)
        let dirLink = folder.appendingPathComponent("link")
        try fm.createSymbolicLink(at: dirLink, withDestinationURL: folder)
        #expect(throws: TransferFailure.broken) { try PartialFile(directory: dirLink, size: 1) }
    }

    @Test func formats() {
        #expect(!ClipboardData.valid(Data([255]), .clipboardText))
        #expect(ClipboardData.valid(Data("こんにちは".utf8), .clipboardText))
        #expect(!ClipboardData.valid(Data([137,80,78,71,13,10,26,10]), .clipboardPNG))
    }

    @Test @MainActor func limits() {
        #expect(VirtualScreen.valid(2048, 3840, 2))
        #expect(!VirtualScreen.valid(2049, 800, 2))
        #expect(!VirtualScreen.valid(320, 319, 1))
        #expect(!VirtualScreen.valid(.max, 800, .max))
        #expect(StreamConfig(maxWidth: 320, fps: 999, bitrate: 1).bounded.fps == 120)
        for (fps, limit) in [(1,4), (30,4), (60,8), (90,12), (120,16)] {
            var window = FrameWindow()
            window.fps = fps
            #expect(window.capacity == limit)
            for i in 1...limit {
                window.update()
                #expect(window.begin() == UInt32(i))
                window.finish(UInt32(i), success: true)
            }
            window.update()
            #expect(window.begin() == nil)
        }
    }
}

@MainActor
private final class TestTransferPeer: TransferPeer {
    var clipboardAllowed = false
    var filesAllowed = true
    var progress: String?
    var messages = [HostMessage]()
    func send(_ message: HostMessage) { messages.append(message) }
    func sendBlob(_ packet: BlobPacket) { Issue.record("予期しないデータ送信") }
    func discardBlobs() {}

    func expectReply(_ id: UInt32, _ reply: TransferReply) async throws {
        for _ in 0..<200 where messages.isEmpty { try await Task.sleep(for: .milliseconds(5)) }
        let first = try #require(messages.first)
        messages.removeFirst()
        #expect(first == .transferReply(id: id, reply))
    }
}

extension FeatureTests {
    @Test @MainActor func transferLifecycle() async throws {
        let fm = FileManager.default
        let base = try #require(realpath(fm.temporaryDirectory.path, nil))
        defer { free(base) }
        let folder = URL(fileURLWithPath: String(cString: base)).appendingPathComponent(UUID().uuidString)
        defer { try? fm.removeItem(at: folder) }
        let peer = TestTransferPeer()
        let transfers = Transfers(peer: peer, directory: folder, test: true)
        let block = Data(repeating: 11, count: Transfer.chunk)
        let file = Transfer.Content.file(name: "sample")
        transfers.request()
        try await peer.expectReply(0, .failed(.disabled))
        transfers.begin(Transfer(id: 1, content: file, size: Transfer.maxFile + 1))
        try await peer.expectReply(1, .failed(.tooLarge))
        transfers.begin(Transfer(id: 2, content: file, size: 1))
        try await peer.expectReply(2, .received(0))
        transfers.receive(BlobPacket(id: 70, data: block))
        try await peer.expectReply(70, .failed(.broken))
        transfers.receive(BlobPacket(id: 2, data: block))
        try await peer.expectReply(2, .failed(.broken))
        for id: UInt32 in 3...6 {
            transfers.begin(Transfer(id: id, content: file, size: Transfer.window))
            try await peer.expectReply(id, .received(0))
            transfers.receive(BlobPacket(id: id, data: block))
            try await peer.expectReply(id, .received(Int64(block.count)))
            #expect(peer.progress?.contains("25%") == true)
            switch id {
            case 3:
                transfers.response(id, .cancelled)
                transfers.receive(BlobPacket(id: id, data: block))
            case 4:
                peer.filesAllowed = false
                transfers.settingsChanged()
                try await peer.expectReply(id, .failed(.disabled))
                peer.filesAllowed = true
            case 5:
                for _ in 0..<3 { transfers.receive(BlobPacket(id: id, data: block)) }
                for n in 2...4 { try await peer.expectReply(id, .received(Int64(n * block.count))) }
                try await peer.expectReply(id, .done)
            default: transfers.stop()
            }
            #expect(peer.progress == nil)
        }
        for _ in 0..<200 {
            if try fm.contentsOfDirectory(atPath: folder.path) == ["sample"] { break }
            try await Task.sleep(for: .milliseconds(5))
        }
        #expect(try fm.contentsOfDirectory(atPath: folder.path) == ["sample"])
        #expect(try Data(contentsOf: folder.appendingPathComponent("sample")) == Data(repeating: 11, count: 131072))
    }
}
