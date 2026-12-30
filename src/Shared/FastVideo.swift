import Foundation

/// ブロックごとに最大64個の同じ長さの元データを渡す。
/// parity の index は k から始め、recover には届いた番目とデータの辞書を渡す。
enum FastFEC {
    private static let table: [UInt8] = {
        var t = [UInt8](repeating: 0, count: 65536)
        for a in 1...255 {
            var v = a
            for bit in 0..<8 {
                let n = 1 << bit
                for b in 0..<n { t[a * 256 + n + b] = t[a * 256 + b] ^ UInt8(v) }
                v = (v << 1) ^ (v >= 128 ? 285 : 0)
            }
        }
        return t
    }()
    private static let inv: [Int] = (0...255).map { a in (1...255).first { table[256 * a + $0] == 1 } ?? 0 }
    // 同じ係数で1行を足す。Debug でも画素ごとの配列操作を避ける。
    @_optimize(speed)
    private static func add(_ dst: inout [UInt8], _ src: [UInt8], _ factor: Int) {
        let base = factor * 256
        for i in src.indices { dst[i] ^= table[base + Int(src[i])] }
    }
    static func parity(_ originals: [Data], index: Int) -> Data? {
        guard let n = originals.first?.count, (1...1120).contains(n), originals.count <= 64,
            (originals.count..<256).contains(index)
        else { return nil }
        var result = [UInt8](repeating: 0, count: n)
        for (j, d) in originals.enumerated() {
            guard d.count == n else { return nil }
            add(&result, Array(d), inv[index ^ j])
        }
        return Data(result)
    }
    static func recover(k: Int, parts: [Int: Data]) -> Data? {
        guard (1...64).contains(k), parts.count >= k, parts.count <= 96, let n = parts.first?.value.count,
            (1...1120).contains(n),
            parts.allSatisfy({ (0..<256).contains($0.key) && $0.value.count == n })
        else { return nil }
        let missing = (0..<k).filter { parts[$0] == nil }
        var rows = [[UInt8]]()
        for i in parts.keys.sorted().filter({ $0 >= k }).prefix(missing.count) {
            var row = missing.map { UInt8(inv[i ^ $0]) } + parts[i]!
            var rhs = Array(row.suffix(n))
            for j in 0..<k { if let d = parts[j] { add(&rhs, Array(d), inv[i ^ j]) } }
            row.replaceSubrange(missing.count..., with: rhs)
            rows.append(row)
        }
        for i in missing.indices {
            guard let p = (i..<rows.count).first(where: { rows[$0][i] != 0 }) else { return nil }
            rows.swapAt(i, p)
            let base = 256 * inv[Int(rows[i][i])]
            let pivot = rows[i].map { table[base + Int($0)] }
            rows[i] = pivot
            for j in missing.indices where j != i {
                let a = Int(rows[j][i])
                add(&rows[j], pivot, a)
            }
        }
        var out = Data(capacity: k * n)
        for j in 0..<k { if let d = parts[j] { out += d } else { out += rows[missing.firstIndex(of: j)!].suffix(n) } }
        return out
    }
    static func redundancy(k: Int, loss: Double) -> Int {
        guard (1...64).contains(k) else { return 0 }
        let p = min(1, max(0.003, loss * 1.5))
        let cap = (k + 1) / 2
        var probability = pow(1 - p, Double(k))
        var success = probability
        for m in 0..<cap {
            if success >= 0.99 { return m }
            probability *= Double(k + m) / Double(m + 1) * p
            success += probability
        }
        return cap
    }
}

/// 圧縮済みの1枚から作る。packets を順に送り、確認まで保持する。
/// feedback の要求に対して repair で新しい行を送る。再送時の m は追加分を含む。
struct FastFrame {
    let sequence: UInt32
    var byteCount: Int { bytes.count }
    private let bytes: Data, flags: UInt8, size: Int
    private var counts: [Int] = []
    init?(_ video: VideoPacket, refresh: Bool, loss: Double) {
        guard video.data.count <= Wire.maxFrame, video.parameterSets.count <= 255 else { return nil }
        sequence = video.sequence
        flags = refresh || video.keyframe ? 1 : 0
        bytes = Data(WireEncoder.frame(video).dropFirst(5))
        guard bytes.count <= Wire.maxFrame else { return nil }
        let n = (bytes.count + 1119) / 1120
        size = (bytes.count + n - 1) / n
        for offset in stride(from: 0, to: n, by: 64) {
            counts.append(FastFEC.redundancy(k: min(n - offset, 64), loss: loss))
        }
    }
    private func block(_ b: Int) -> [Data] {
        let start = b * 64 * size
        return stride(from: start, to: min(bytes.count, start + 64 * size), by: size).map { i in
            let end = min(i + size, bytes.count)
            return Data(bytes[i..<end]) + Data(count: i + size - end)
        }
    }
    private func make(_ b: Int, _ from: Int, _ retry: Bool) -> [Data] {
        let parts = block(b)
        let k = parts.count
        let header =
            Data([2]) + fastBE(sequence) + [
                flags | (retry ? 2 : 0), UInt8(b), UInt8(counts.count), UInt8(k), UInt8(counts[b]),
            ]
        return (from..<(k + counts[b])).map { i in
            let part = i < k ? parts[i] : FastFEC.parity(parts, index: i)!
            return header + [UInt8(i)] + fastBE(UInt32(bytes.count)) + part
        }
    }
    var packets: [Data] { counts.indices.flatMap { make($0, 0, false) } }
    mutating func repair(block b: Int, missing: Int) -> [Data] {
        guard counts.indices.contains(b), (1...64).contains(missing) else { return [] }
        let k = block(b).count
        let from = k + counts[b]
        counts[b] = min(96 - k, counts[b] + min(k, missing))
        return make(b, from, true)
    }
}

/// feedback の再送要求。block は0から数える。
/// 同じブロックの要求間隔は FastAssembler が管理する。
struct FastRequest: Sendable { let frame: UInt32, block: Int, missing: Int }

/// 種類込みの video を insert し、pop を nil まで繰り返す。時刻と往復時間は秒。
/// 受信中は定期的に requests を呼ぶ。復号失敗時は reset し needsRefresh を知らせる。
struct FastAssembler {
    private struct Block {
        let k: Int
        var m: Int, parts: [Int: Data] = [:], result: Data? = nil, later: Double? = nil, requested = -Double.infinity
    }
    private struct Frame {
        let length: Int, count: Int, size: Int, refresh: Bool, start: Double
        var progress: Double  // 新しいかけらが最後に届いた時刻
        var blocks: [Int: Block] = [:]
    }
    private var frames: [UInt32: Frame] = [:], next: UInt32 = 1, used = 0
    private(set) var needsRefresh = false
    mutating func reset() {
        frames.removeAll()
        used = 0
        needsRefresh = true
    }
    mutating func insert(_ data: Data, now: Double) throws {
        var r = FastReader(data)
        guard (16...1135).contains(data.count), try r.byte() == 2 else { throw Wire.WireError.badFrame }
        let seq = try r.number(UInt32.self)
        let flags = try r.byte()
        let b = try r.byte()
        let count = try r.byte()
        let k = try r.byte()
        let m = try r.byte()
        let i = try r.byte()
        let len = Int(try r.number(UInt32.self))
        let size = r.rest.count
        let n = (len + size - 1) / size
        let refresh = flags & 1 != 0
        guard flags < 4, (22...Wire.maxFrame).contains(len), count == (n + 63) / 64, b < count,
            k == min(64, n - b * 64), k + m <= 96, i < k + m,
            flags & 2 != 0 || m <= (k + 1) / 2
        else { throw Wire.WireError.badFrame }
        guard seq >= next, !needsRefresh || refresh else { return }
        if refresh && (seq > next || needsRefresh) {
            for key in frames.keys where key < seq {
                if let dropped = frames.removeValue(forKey: key) {
                    for part in dropped.blocks.values {
                        used -= part.result?.count ?? (part.parts.count * dropped.size)
                    }
                }
            }
            next = seq
            needsRefresh = false
        }
        guard frames.count < 24 || frames[seq] != nil, used + size <= 24 * 1024 * 1024 else {
            reset()
            return
        }
        if frames[seq] == nil {
            frames[seq] = Frame(length: len, count: count, size: size, refresh: refresh, start: now, progress: now)
        }
        guard let f = frames[seq], f.length == len, f.size == size, f.refresh == refresh else {
            throw Wire.WireError.badFrame
        }
        var block = f.blocks[b] ?? Block(k: k, m: m)
        guard block.result == nil, block.parts[i] == nil else { return }
        block.m = max(block.m, m)
        block.parts[i] = Data(r.rest)
        frames[seq]?.progress = now
        used += size
        if i == k + m - 1 && block.later == nil { block.later = now }
        if block.parts.count == k {
            block.result = FastFEC.recover(k: k, parts: block.parts)
            block.parts.removeAll()
        }
        frames[seq]?.blocks[b] = block
    }
    mutating func requests(now: Double, rtt: Double) -> [FastRequest] {
        guard let start = frames.min(by: { $0.key < $1.key })?.value.progress else { return [] }
        if now - start >= max(0.2, 1.5 * rtt) {
            reset()
            return []
        }
        var out = [FastRequest]()
        for seq in frames.keys.sorted() {
            guard let f = frames[seq] else { continue }
            let later = frames.filter { $0.key > seq }.values.map { $0.start }.min()
            let highest = f.blocks.keys.max() ?? -1
            for b in 0..<f.count {
                let k = min(64, (f.length + f.size - 1) / f.size - 64 * b)
                var block = f.blocks[b] ?? Block(k: k, m: 0)
                if block.result != nil { continue }
                if block.later == nil {
                    block.later = b < highest ? now : later
                    frames[seq]?.blocks[b] = block
                }
                if let t = block.later, now - t >= 0.008, now - block.requested >= rtt + 0.01 {
                    out.append(.init(frame: seq, block: b, missing: k - block.parts.count))
                    frames[seq]?.blocks[b]?.requested = now
                    if out.count == 32 { return out }
                }
            }
        }
        return out
    }
    mutating func pop() -> VideoPacket? {
        guard let f = frames[next], f.blocks.count == f.count, f.blocks.values.allSatisfy({ $0.result != nil }) else {
            return nil
        }
        var bytes = Data(capacity: f.length)
        for i in 0..<f.count { bytes += f.blocks[i]!.result! }
        used -= bytes.count
        guard case .video(let v) = try? WireDecoder.frame(2, Data(bytes.prefix(f.length))), v.sequence == next else {
            reset()
            return nil
        }
        frames[next] = nil
        next &+= 1
        return v
    }
}
