import Foundation

/// 直近の最大番号の受信時刻を received に記録する（時刻は秒）。
/// 25ms ごと、または画像完成時に data を送る。parse には種類も含める。
struct FastFeedback: Sendable {
    var highest: UInt64, mask: Data, received: Double, delay: Double, decoded: UInt32, refresh: Bool,
        requests: [FastRequest]
    func data() -> Data {
        var d = Data([3]) + fastBE(highest) + mask
        d +=
            fastBE(UInt32(truncatingIfNeeded: Int64(received * 1e6))) + fastBE(UInt16(clamping: Int(delay * 1e4)))
            + fastBE(decoded)
        d += [refresh ? 1 : 0, UInt8(min(180, requests.count))]
        for q in requests.prefix(180) { d += fastBE(q.frame) + [UInt8(clamping: q.block), UInt8(clamping: q.missing)] }
        return d
    }
    static func parse(_ data: Data) throws -> Self {
        var r = FastReader(data)
        guard try r.byte() == 3 else { throw Wire.WireError.badFrame }
        let n = try r.number(UInt64.self)
        let mask = try r.take(32)
        let t = try r.number(UInt32.self)
        let delay = try r.number(UInt16.self)
        let frame = try r.number(UInt32.self)
        let flag = try r.byte()
        let count = try r.byte()
        guard flag < 2, count <= 180, r.rest.count == 6 * count else { throw Wire.WireError.badFrame }
        var requests = [FastRequest]()
        for _ in 0..<count {
            let f = try r.number(UInt32.self)
            let b = try r.byte()
            let k = try r.byte()
            guard (1...64).contains(k) else { throw Wire.WireError.badFrame }
            requests.append(.init(frame: f, block: b, missing: k))
        }
        return .init(
            highest: n, mask: mask, received: Double(t) / 1e6, delay: Double(delay) / 1e4, decoded: frame,
            refresh: flag == 1, requests: requests)
    }
}

/// 送信時に sent、受信時に feedback を呼ぶ。TCP はフレーム番号と ack を使う。
/// 時刻は秒。rate はペース配分に、video は圧縮に使う（bit/s）。
struct FastRate {
    var limit = 8_000_000, audio = false
    private var estimate = 1.5e6, minimum = Double.infinity, changed = -Double.infinity, previous = 0.0
    private(set) var rtt = 0.08, loss = 0.0, queue = 0.0, delivery = 0.0
    private var history = [UInt64: (Double, Int)](), last: UInt64 = 0, lossEnd: UInt64 = 0
    private var start: Double?, bytes = 0, firstTime: Double?, lastClock: Double?, clock = 0.0
    var rate: Double { max(150000, min(Double(limit), estimate)) }
    var audioRate: Int { rate < 1.2e6 ? 64000 : 128000 }
    private var overhead = 0.06
    /// 画質が足りないのに送る量が少なく、回線の余りを測れないときに、詰め物で確かめる（true の間だけ）
    var hungry = false
    var summary: String {
        "rate \(Int(rate / 1000))k rtt \(Int(rtt * 1000)) queue \(Int(queue * 1000)) loss \(Int(loss * 100)) delivery \(Int(delivery / 1000))k hungry \(hungry) probe \(probe != nil) wait \(wait) ceiling \(ceiling.rate / 1000)"
    }
    private var recent = [Double]()
    private var strikes = 0, probe: (last: UInt64, sent: Int, target: Int)?, nextProbe = 0.0, wait = 0.4, ceiling = (rate: Double.infinity, until: 0.0)
    /// 詰め物を送る間は、その分だけ速く送る
    /// 上限まで使える回線では、1枚を早く送り終える。待ちが残る間は、空くまで控える
    var pacing: Double {
        if let p = probe, p.sent < p.target { return min(rate * 1.5, Double(limit) * 1.2) }
        return rate >= Double(limit) * 0.95 && queue < 0.015 ? max(rate, min(rate * 2, 16_000_000)) : rate * drain
    }
    private var drain: Double { queue > max(0.04, rtt / 4) ? 0.65 : 1 }
    /// 送るべき詰め物の大きさ。要らなければ nil
    mutating func padding(now: Double) -> Int? {
        if probe == nil {
            // 最近混雑した速さの近くでは試さない。試すたびに操作が遅れるため
            guard hungry, last > 0, now >= nextProbe, now >= ceiling.until || rate * 1.5 < ceiling.rate * 0.9, rate < Double(limit) * 0.95, queue < 0.02, loss < 0.25 else { return nil }
            probe = (0, 0, max(4800, Int(rate * 1.5 * max(0.08, min(0.15, rtt)) / 8)))
        }
        guard let p = probe, p.sent < p.target else { return nil }
        return 1100
    }
    var video: Int { max(32000, Int((rate * drain - Double(audio ? audioRate * 2 + 16000 : 0)) * 0.9 / (1 + overhead))) }
    mutating func encoded(payload: Int, transport: Int) {
        guard payload > 0, transport >= payload else { return }
        overhead = 0.9 * overhead + 0.1 * min(1, Double(transport - payload) / Double(payload))
    }
    mutating func sent(_ n: UInt64, bytes: Int, now: Double) {
        history[n] = (now, bytes)
        if let p = probe, p.sent < p.target { probe = (n, p.sent + bytes, p.target) }
        if history.count > 2048 { history = history.filter { $0.key > n || n - $0.key < 1024 } }
    }
    mutating func feedback(_ f: FastFeedback, now: Double) {
        guard f.highest > last, let (time, _) = history[f.highest] else { return }
        if let lastClock {
            var dt = f.received - lastClock
            if dt < -2147.483648 { dt += 4294.967296 }
            guard dt >= 0 else { return }
            clock += dt
        }
        lastClock = f.received
        let count = Int(min(f.highest - 1, 256))
        if count >= 16 {
            let end = f.highest - 8
            let span = min(count - 7, Int(clamping: end > lossEnd ? end - lossEnd : 0))
            if span > 0 {
                var missed = 0
                for i in 7..<(7 + span) where f.mask[i / 8] & (1 << (i % 8)) == 0 { missed += 1 }
                let weight = min(1, Double(span) / 100)
                loss = loss * (1 - weight) + Double(missed) / Double(span) * weight
                lossEnd = end
            }
        }
        observe(f.highest, time, now - f.delay, clock, now)
    }
    mutating func ack(_ n: UInt32, now: Double) {
        guard UInt64(n) > last, let (time, _) = history[UInt64(n)] else { return }
        observe(UInt64(n), time, now, now, now)
    }
    private mutating func observe(_ n: UInt64, _ time: Double, _ adjusted: Double, _ arrival: Double, _ now: Double) {
        let sample = max(0.001, adjusted - time)
        rtt = last == 0 ? sample : 0.9 * rtt + 0.1 * sample
        minimum = min(minimum, arrival - time)
        // 揺らぎ（ジッター）を待ちと取り違えないよう、直近の最小を使う
        recent.append(arrival - time - minimum)
        if recent.count > 5 { recent.removeFirst() }
        queue = recent.min()!
        defer { last = n }
        if let p = probe, p.sent >= p.target, n >= p.last {
            // 倍の速さで送っても待ちが増えなければ、その速さまで使える
            // 速い回線では試しが短く、直近5回の最小だと待ちを見落として、回線より速く見積もる
            let rising = rate >= 5e6 ? recent.suffix(2).min()! : queue
            if rising < max(0.02, rtt / 8) {
                estimate = min(Double(limit), rate * 1.5)
                wait = 0.2
                changed = now
                strikes = 0
                start = arrival
                firstTime = time
                bytes = 0
            } else {
                wait = min(8, wait * 2.5)
                ceiling = (rate * 1.5, now + 6)
                strikes = 1
            }
            probe = nil
            nextProbe = now + wait + rtt
            if strikes == 0 { return }
        }
        guard last > 0, let start, let firstTime else {
            self.start = arrival
            self.firstTime = time
            return
        }
        for i in max(n > 2048 ? n - 2048 : 1, last + 1)...n { bytes += history[i]?.1 ?? 0 }
        let dt = arrival - start
        guard dt >= max(0.025, min(0.12, rtt * 0.6)) else { return }
        delivery = Double(bytes) * 8 / dt * (1 - loss)
        let sending = Double(bytes) * 8 / max(0.001, time - firstTime)
        let utilization = sending / rate
        self.start = arrival
        self.firstTime = time
        bytes = 0
        let busy = queue > max(0.03, rtt / 4)
        // 電波が悪くて欠けるだけなら、減らしても直らない。待ちも増えているときだけ混雑とみなす
        let lossy = loss > (busy ? 0.10 : 0.30)
        strikes = busy || lossy ? strikes + 1 : 0
        guard now - changed >= rtt else { return }
        if strikes >= 2 || queue > 0.15 {
            // 送る量が少ないときの到着量は、回線の速さを表さない。送った量より届く量が少ないときだけ使う
            var target = rate * (lossy ? 0.85 : utilization > 0.5 ? 0.9 : 1)
            if busy && delivery < sending * 0.85 { target = min(target, max(delivery * 0.85, queue > 0.15 ? 0 : rate * 0.5)) }
            if target < rate {
                previous = rate
                ceiling = (rate, now + 6)
                estimate = max(150000, target)
                changed = now
            }
        } else if queue < 0.015 && utilization >= 0.7 {
            estimate = min(Double(limit), rate * (rate > previous * 0.8 && rate < previous * 1.15 ? 1.02 : 1.08))
            changed = now
        }
    }
}

/// 種類込みの平文を enqueue し、deadline 以降に pop を呼ぶ。時刻は秒。
/// 送信待ちが40msを超える間は圧縮を止める。1回の起床で最大4個送る。
struct FastPacer {
    enum Priority: Int { case state, repair, audio, video }
    private var queues = Array(repeating: ArraySlice<Data>(), count: 4)
    private(set) var bytes = 0, deadline = 0.0
    func backlog(_ rate: Double, now: Double) -> Double { max(0, deadline - now) + Double(bytes) * 8 / rate }
    mutating func discardAudio() {
        for d in queues[2] { bytes -= d.count + 32 }
        queues[2] = []
    }
    mutating func enqueue(_ d: Data, _ priority: Priority) {
        let i = priority.rawValue
        guard (1...1168).contains(d.count) else { return }
        if i == 1 && queues[i].count >= 128 { return }
        if (i == 0 && !queues[i].isEmpty) || (i == 2 && queues[i].count >= 9) {
            bytes -= queues[i].removeFirst().count + 32
        }
        queues[i].append(d)
        bytes += d.count + 32
    }
    mutating func pop(now: Double, rate: Double) -> Data? {
        guard now >= deadline, let i = queues.firstIndex(where: { !$0.isEmpty }) else { return nil }
        let d = queues[i].removeFirst()
        bytes -= d.count + 32
        if queues[i].isEmpty { queues[i] = [] }
        let duration = Double(d.count + 32) * 8 / rate
        deadline = max(now - min(duration * 3, 0.004), deadline) + duration
        return d
    }
}
