import CryptoKit
import Foundation

#if !FAST_LAB
    import Testing
    #if os(iOS)
        @testable import MacRemote
    #else
        @testable import MacRemoteHost
    #endif
#endif

private func testKeys() throws -> SessionSecrets {
    let c = try Curve25519.KeyAgreement.PrivateKey(rawRepresentation: Data(1...32))
    let h = try Curve25519.KeyAgreement.PrivateKey(rawRepresentation: Data(101...132))
    return try SecureHandshake.secrets(
        c, isClient: true, peerKey: h.publicKey.rawRepresentation, mode: .auth,
        clientNonce: Data(repeating: 193, count: 32), hostNonce: Data(repeating: 167, count: 32))
}

#if !FAST_LAB
    struct FastTests {
        @Test func replay() throws {
            let keys = try testKeys()
            let c = FastChannel(keys, client: true)
            let h = FastChannel(keys, client: false)
            let a = try c.seal(Data([1]))
            let b = try c.seal(Data([2]))
            var bad = b
            bad[10] ^= 1
            #expect(h.open(bad) == nil)
            #expect(h.open(b)?.newest == true)
            #expect(h.open(a)?.newest == false)
            #expect(h.open(a) == nil && h.mask.first == 1)
            let late = try c.seal(Data([1]))
            for _ in 0..<1024 { _ = try c.seal(Data([1])) }
            _ = try h.open(c.seal(Data([1])))
            #expect(h.open(late) == nil)
        }
        @Test func input() throws {
            var tx = FastInputSender()
            var rx = FastInputReceiver()
            let move = ClientMessage.move(dx: 7, dy: 5)
            try tx.append(move)
            for _ in 0..<2 { try tx.append(.magnify(delta: 0.25, phase: .changed)) }
            let first = tx.packet(now: 0, udp: true)
            let b = try #require(first)
            let actions = try rx.receive(b.body, sequence: 3)
            #expect(actions == [move, .magnify(delta: 0.5, phase: .changed)])
            let again = try rx.receive(b.body)
            #expect(again.isEmpty)
            tx.ack(rx.done)
            try tx.append(.text(String(repeating: "a", count: 2000)))
            let second = tx.packet(now: 1, udp: true)
            let big = try #require(second)
            #expect(big.tcp)
            #expect(throws: Wire.WireError.badFrame) { try rx.receive(Data(big.body.dropLast())) }
            #expect(rx.done == 1)
        }
        @Test func repair() throws {
            let packet = VideoPacket(
                sequence: 1, keyframe: true, parameterSets: [],
                data: Data((0..<90000).map { UInt8(truncatingIfNeeded: $0) }))
            var frame = try #require(FastFrame(packet, refresh: true, loss: 0.01))
            var rx = FastAssembler()
            for d in frame.packets.reversed() where d[10] >= 6 { try rx.insert(d, now: 0) }
            let requests = rx.requests(now: 0.01, rtt: 0.1)
            #expect(!requests.isEmpty)
            for q in requests {
                for d in frame.repair(block: q.block, missing: q.missing) { try rx.insert(d, now: 0.1) }
            }
            #expect(rx.pop() == packet)
            var bad = frame.packets[0]
            for i in 6...10 {
                var d = bad
                d[i] = 255
                #expect(throws: Wire.WireError.badFrame) { try rx.insert(d, now: 1) }
            }
            bad[8] = 0
            #expect(throws: Wire.WireError.badFrame) { try rx.insert(bad, now: 1) }
        }
        @Test func feedbackAndPacing() throws {
            var pacer = FastPacer()
            pacer.enqueue(Data([2]), .video)
            pacer.enqueue(Data([3]), .audio)
            pacer.enqueue(Data([4]), .repair)
            pacer.enqueue(Data([1]), .state)
            var order = [UInt8]()
            for t in 0..<4 {
                if let d = pacer.pop(now: Double(t), rate: 150000) { order.append(d[0]) }
            }
            #expect(order == [1, 4, 3, 2])
            var rate = FastRate()
            for i in 1...30 {
                let n = UInt64(i)
                rate.sent(n, bytes: 1100, now: Double(i) * 0.003)
                let t = Double(i) * 0.012
                let f = FastFeedback(
                    highest: n, mask: Data(repeating: 255, count: 32), received: 4294.9 + t, delay: 0.001, decoded: 0,
                    refresh: false, requests: [.init(frame: 1, block: 0, missing: 1)])
                let copy = try FastFeedback.parse(f.data())
                rate.feedback(copy, now: t + 0.1)
                #expect(throws: Wire.WireError.badFrame) { try FastFeedback.parse(Data(f.data().dropLast())) }
            }
            #expect(rate.rate < 1_200_000 && rate.audioRate == 64000)
        }
        @Test func staleMotion() throws {
            var tx = FastInputSender()
            var rx = FastInputReceiver()
            try tx.append(.move(dx: 1, dy: 1))
            let a = tx.packet(now: 0, udp: true)!
            try tx.append(.move(dx: 2, dy: 3))
            let b = tx.packet(now: 0.009, udp: true)!
            _ = try rx.receive(b.body, sequence: 4)
            let older = try rx.receive(a.body, sequence: 3)
            #expect(older.isEmpty && rx.mx == 3 && rx.my == 4)
        }
        @Test func timeout() throws {
            var rx = FastAssembler()
            let packet = VideoPacket(sequence: 2, keyframe: false, parameterSets: [], data: Data([1]))
            let f = try #require(FastFrame(packet, refresh: false, loss: 0))
            try rx.insert(f.packets[0], now: 0)
            #expect(rx.pop() == nil)
            _ = rx.requests(now: 0.26, rtt: 0.08)
            #expect(rx.needsRefresh)
        }
    }
#else
    // swiftc -O -D FAST_LAB src/Shared/*.swift tests/Shared/FastTests.swift -o tmp/fast-lab && tmp/fast-lab
    @main struct Lab {
        static func golden() throws {
            let keys = try testKeys()
            let c = FastChannel(keys, client: true)
            var tx = FastInputSender()
            try tx.append(.move(dx: 1.5, dy: -2))
            try tx.append(.scroll(dx: 3, dy: -4, phase: .changed, momentum: false))
            try tx.append(.magnify(delta: 0.25, phase: .ended))
            let body = tx.packet(now: 0, udp: true)!.body
            let parts = [Data(0...7), Data(8...15), Data(16...23)]
            let p = FastFEC.parity(parts, index: 3)!
            let q = FastFEC.parity(parts, index: 4)!
            func hex(_ d: Data) -> String { d.map { String(format: "%02x", $0) }.joined() }
            let obj: [String: Any] = [
                "keys": "protocol2-golden.json auth", "probe": try hex(c.seal(Data([1]))), "input": hex(body),
                "encryptedInput": try hex(c.seal(Data([2]) + body)),
                "phase": ["began", "changed", "ended", "cancelled"], "mask": "LSB first", "k": 3, "m": 2,
                "shards": (parts + [p, q]).map(hex), "received": [1, 3, 4],
                "recovered": hex(FastFEC.recover(k: 3, parts: [1: parts[1], 3: p, 4: q])!),
            ]
            print(
                String(
                    decoding: try JSONSerialization.data(withJSONObject: obj, options: [.prettyPrinted, .sortedKeys]),
                    as: UTF8.self))
        }
        struct Link {
            let speed, delay, jitter, loss, limit: Double
            var seed: UInt64, free = 0.0, bad = false, events = [Int: [Data]]()
            mutating func random() -> Double {
                seed = seed &* 6_364_136_223_846_793_005 &+ 1
                return Double(seed >> 32) / 4_294_967_296
            }
            mutating func send(_ d: Data, _ t: Double) {
                bad = random() < (bad ? 2.0 / 3 : loss / (1 - loss) / 3)
                if bad || free - t > limit { return }
                free = max(free, t) + Double(d.count + 28) * 8 / speed
                let at = Int(ceil(1000 * (free + delay + random() * jitter)))
                events[at, default: []].append(d)
                if random() < 0.004 { events[at + 2, default: []].append(d) }
            }
        }
        static func run(
            _ mb: Double, _ uplink: Double, _ delay: Double, _ jitter: Double, _ loss: Double, _ limit: Double
        ) throws {
            var down = Link(speed: mb * 1e6, delay: delay, jitter: jitter, loss: loss, limit: limit, seed: 1122)
            var up = Link(speed: uplink * 1e6, delay: delay, jitter: jitter, loss: loss, limit: limit, seed: 551)
            let keys = try testKeys()
            let c = FastChannel(keys, client: true)
            let h = FastChannel(keys, client: false)
            var rate = FastRate()
            var pacer = FastPacer()
            var rx = FastAssembler()
            var tx = FastInputSender()
            var input = FastInputReceiver()
            var images = [UInt32: FastFrame]()
            var times = [UInt32: Double]()
            var ages = [Double]()
            var rtts = [Double]()
            var seq: UInt32 = 0
            var decoded: UInt32 = 0
            var acked: UInt32 = 0
            var done: UInt32 = 0
            var arrival = 0.0
            var feedback = 0.0
            var lastRefresh = -1.0
            var force = true
            var next = 0.0
            for ms in 0..<13000 {
                let t = Double(ms) / 1000
                for d in down.events.removeValue(forKey: ms) ?? [] {
                    guard let packet = c.open(d) else { continue }
                    if packet.newest { arrival = t }
                    if packet.body.first == 1 {
                        let s = try FastState.parse(packet.body)
                        while done < s.done {
                            rtts.append(t - 3 - Double(done) * 0.2)
                            done += 1
                        }
                        tx.ack(done)
                    } else {
                        try rx.insert(packet.body, now: t)
                        while let v = rx.pop() {
                            decoded = v.sequence
                            if t >= 3 { ages.append(t - times[decoded]!) }
                            feedback = min(feedback, max(t, feedback - 0.015))
                        }
                    }
                }
                if ms >= 3000 && ms % 200 == 0 { try tx.append(.moveTo(x: 500, y: 400)) }
                if let b = tx.packet(now: t, udp: true, slow: delay > 0.075) {
                    try up.send(c.seal(Data([2]) + b.body), t)
                }
                if t >= feedback && c.highest > 0 {
                    let req = rx.requests(now: t, rtt: delay * 2)
                    let f = FastFeedback(
                        highest: c.highest, mask: c.mask, received: arrival, delay: t - arrival, decoded: decoded,
                        refresh: rx.needsRefresh, requests: req)
                    try up.send(c.seal(f.data()), t)
                    feedback = t + 0.025
                }
                for d in up.events.removeValue(forKey: ms) ?? [] {
                    guard let p = h.open(d) else { continue }
                    if p.body.first == 2 {
                        _ = try input.receive(Data(p.body.dropFirst()), sequence: p.sequence)
                        pacer.enqueue(FastState(done: input.done, x: 500, y: 400, mx: 0, my: 0).data, .state)
                    } else {
                        let f = try FastFeedback.parse(p.body)
                        rate.feedback(f, now: t)
                        acked = max(acked, f.decoded)
                        if f.refresh && t - lastRefresh > max(0.25, rate.rtt * 2.5) {
                            force = true
                            pacer = FastPacer()
                        }
                        for q in f.requests {
                            for part in images[q.frame]?.repair(block: q.block, missing: q.missing) ?? [] {
                                pacer.enqueue(part, .repair)
                            }
                        }
                    }
                }
                if t >= next && (seq - acked < 4 || force) && pacer.backlog(rate.rate, now: t) <= 0.04 {
                    next = t + 1 / 30
                    seq += 1
                    times[seq] = t
                    let size = max(200, rate.video / 240) * (force ? 3 : 1)
                    let v = VideoPacket(
                        sequence: seq, keyframe: force, parameterSets: [], data: Data(repeating: 42, count: size))
                    if force { lastRefresh = t }
                    let frame = FastFrame(v, refresh: force, loss: rate.loss)!
                    images[seq] = frame
                    images[seq &- 16] = nil
                    force = false
                    let before = pacer.bytes
                    for d in frame.packets { pacer.enqueue(d, .video) }
                    rate.encoded(payload: frame.byteCount, transport: pacer.bytes - before)
                }
                for _ in 0..<4 {
                    guard let body = pacer.pop(now: t, rate: rate.rate) else { break }
                    let d = try h.seal(body)
                    rate.sent(h.sent, bytes: d.count, now: t)
                    down.send(d, t)
                }
            }
            func q(_ a: [Double], _ p: Double) -> Double {
                a.isEmpty ? .nan : a.sorted()[Int(Double(a.count) * p)] * 1000
            }
            print(
                String(
                    format: "%.1f | %.0f | %.0f | %.1f | %.0f | %d", mb, q(ages, 0.5), q(ages, 0.95),
                    Double(ages.count) / 10, q(rtts, 0.95), 50 - rtts.count))
        }
        static func main() throws {
            if CommandLine.arguments.contains("--golden") {
                try golden()
                return
            }
            print("Mbps | median ms | p95 ms | fps | input p95 ms | pending")
            try run(20, 5, 0.02, 0.003, 0, 0.2)
            try run(3, 1, 0.04, 0.01, 0.01, 0.4)
            try run(1, 0.4, 0.06, 0.02, 0.02, 0.6)
            try run(0.4, 0.2, 0.1, 0.03, 0.05, 0.8)
        }
    }
#endif
