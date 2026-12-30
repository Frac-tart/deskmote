import AppKit
import ImageIO

enum FileNames {
    static func clean(_ raw: String) -> String {
        let leaf = raw.replacingOccurrences(of: "\\", with: "/").components(separatedBy: "/").last ?? ""
        let scalars = leaf.unicodeScalars.filter {
            $0 != "/" && $0 != "\\" && $0 != ":" && Wire.validName(String($0)) && !CharacterSet.controlCharacters.contains($0)
        }
        let trimmed = String(scalars).trimmingCharacters(in: .whitespacesAndNewlines.union(CharacterSet(charactersIn: ".")))
        let base = trimmed.components(separatedBy: ".")[0].trimmingCharacters(in: .whitespaces).uppercased()
        let reserved = ["CON", "PRN", "AUX", "NUL", "CONIN$", "CONOUT$"].contains(base)
            || (base.count == 4 && ["COM", "LPT"].contains(String(base.prefix(3))) && "123456789¹²³".contains(base.last!))
        return trimmed.isEmpty || reserved ? "ファイル" : candidate(trimmed, 1)
    }

    static func candidate(_ name: String, _ index: Int) -> String {
        let ext = (name as NSString).pathExtension
        let suffix = index == 1 ? "" : " \(index)"
        let ending = ext.isEmpty || ext.utf8.count > 120 ? "" : "." + ext
        let limit = 255 - suffix.utf8.count - ending.utf8.count
        var stem = ""
        for ch in name.dropLast(ending.count) {
            guard stem.utf8.count + ch.utf8.count <= limit else { break }
            stem.append(ch)
        }
        return (stem.isEmpty ? "ファイル" : stem) + suffix + ending
    }
}

// 生成から破棄まで Transfers.io 上だけで扱う。
final class PartialFile {
    private let dir: Int32
    private let part = ".\(UUID().uuidString).part"
    private let file: FileHandle
    private var committed = false

    init(directory: URL, size: Int64) throws {
        let parent = open(directory.deletingLastPathComponent().path, O_DIRECTORY | O_RDONLY | O_NOFOLLOW_ANY)
        guard parent >= 0 else { throw Self.failure() }
        defer { close(parent) }
        let leaf = directory.lastPathComponent
        guard mkdirat(parent, leaf, 0o700) == 0 || errno == EEXIST else { throw Self.failure() }
        let fd = openat(parent, leaf, O_DIRECTORY | O_RDONLY | O_NOFOLLOW)
        guard fd >= 0 else { throw Self.failure() }
        var stats = statfs()
        guard fstatfs(fd, &stats) == 0,
              stats.f_bavail * UInt64(stats.f_bsize) >= UInt64(size) + (1 << 30) else {
            close(fd)
            throw TransferFailure.noSpace
        }
        let handle = openat(fd, part, O_WRONLY | O_CREAT | O_EXCL | O_NOFOLLOW, 0o600)
        guard handle >= 0 else { let error = Self.failure(); close(fd); throw error }
        dir = fd
        file = FileHandle(fileDescriptor: handle, closeOnDealloc: true)
    }

    private static func failure() -> TransferFailure { errno == ENOSPC ? .noSpace : .broken }

    func write(_ data: Data) throws {
        do { try file.write(contentsOf: data) }
        catch { throw Self.failure() }
    }

    func finish(_ name: String) throws {
        let tag = "0083;\(String(Int(Date().timeIntervalSince1970), radix: 16));Deskmote;\(UUID().uuidString)"
        guard fsetxattr(file.fileDescriptor, "com.apple.quarantine", tag, tag.utf8.count, 0, 0) == 0
        else { throw Self.failure() }
        try file.close()
        var index = 1
        while true {
            let target = FileNames.candidate(name, index)
            if renameatx_np(dir, part, dir, target, UInt32(RENAME_EXCL)) == 0 {
                committed = true
                return
            }
            guard errno == EEXIST else { throw Self.failure() }
            index += 1
        }
    }

    deinit {
        if !committed { unlinkat(dir, part, 0) }
        close(dir)
    }
}

extension TransferFailure: Error {}

enum ClipboardData {
    static func valid(_ data: Data, _ content: Transfer.Content) -> Bool {
        switch content {
        case .clipboardText: return String(data: data, encoding: .utf8) != nil
        case .clipboardPNG:
            guard data.starts(with: [137,80,78,71,13,10,26,10]),
                  let source = CGImageSourceCreateWithData(data as CFData, nil),
                  CGImageSourceGetStatus(source) == .statusComplete,
                  let properties = CGImageSourceCopyPropertiesAtIndex(source, 0, nil) as? [CFString: Any],
                  let w = properties[kCGImagePropertyPixelWidth] as? Double,
                  let h = properties[kCGImagePropertyPixelHeight] as? Double, w * h <= 64_000_000,
                  CGImageSourceCreateImageAtIndex(source, 0, [kCGImageSourceShouldCacheImmediately: true] as CFDictionary) != nil
            else { return false }
            return CGImageSourceGetStatusAtIndex(source, 0) == .statusComplete
        case .file: return false
        }
    }

    @MainActor static func read(_ board: NSPasteboard) -> (Transfer.Content, Data)? {
        let count = board.changeCount
        guard let items = board.pasteboardItems, !items.isEmpty, !items.contains(where: { item in
            item.types.contains { ["org.nspasteboard.ConcealedType", "org.nspasteboard.TransientType"].contains($0.rawValue) }
        }) else { return nil }
        if let png = board.data(forType: .png), board.changeCount == count { return (.clipboardPNG, png) }
        if let data = board.data(forType: .string), board.changeCount == count { return (.clipboardText, data) }
        return nil
    }
}

@MainActor
protocol TransferPeer: AnyObject {
    var filesAllowed: Bool { get }
    var clipboardAllowed: Bool { get }
    var progress: String? { get set }
    func send(_ message: HostMessage)
    func sendBlob(_ packet: BlobPacket)
    func discardBlobs()
}

extension Peer: TransferPeer {
    var filesAllowed: Bool { owner?.files == true }
    var clipboardAllowed: Bool { owner?.clipboard == true }
    var progress: String? {
        get { owner?.fileProgress }
        set { owner?.fileProgress = newValue }
    }
    func sendBlob(_ packet: BlobPacket) { write(WireEncoder.frame(packet), .blob) }
}

@MainActor
final class Transfers {
    private let peer: any TransferPeer
    private let directory: URL?
    private let test: Bool
    private lazy var board = test ? NSPasteboard(name: .init("Deskmote.test.\(ProcessInfo.processInfo.processIdentifier)")) : .general
    private let io = DispatchQueue(label: "Deskmote.transfer", qos: .utility)
    // part は直列キュー io からだけ読み書きする。
    private final class Writer: @unchecked Sendable { var part: PartialFile? }
    private let writer = Writer()
    private var incoming: Transfer?
    private var bytes = Data()
    private var received: Int64 = 0, written: Int64 = 0
    private var cancelled: UInt32?
    private var lastID: UInt32 = 0
    private var filename: String?
    private var ready = false
    private var outgoing: Transfer?
    private var payload = Data()
    private var sent = 0, confirmed = -1
    private var nextID: UInt32 = 1
    private var checking = false
    private var stopped = false

    convenience init(peer: Peer, launch: Launch) {
        let directory = launch.test ? launch.filesDir :
            FileManager.default.urls(for: .downloadsDirectory, in: .userDomainMask).first?.appendingPathComponent("Deskmote")
        self.init(peer: peer, directory: directory, test: launch.test)
    }

    init(peer: any TransferPeer, directory: URL?, test: Bool) {
        self.peer = peer
        self.directory = directory
        self.test = test
    }

    private func enabled(_ content: Transfer.Content) -> Bool {
        if case .file = content { return peer.filesAllowed }
        return peer.clipboardAllowed
    }

    func settingsChanged() {
        if let t = incoming, !enabled(t.content) { end(.failed(.disabled)) }
        if let t = outgoing, !enabled(t.content) { clearOutgoing(); reply(t.id, .failed(.disabled)) }
    }

    func stop() {
        stopped = true
        clearOutgoing()
        end(nil)
    }

    private func reply(_ id: UInt32, _ result: TransferReply) {
        peer.send(.transferReply(id: id, result))
    }

    private func end(_ result: TransferReply?) {
        guard let t = incoming else { return }
        incoming = nil
        if result == nil { cancelled = t.id }
        filename = nil
        bytes = Data()
        peer.progress = nil
        io.async { [writer] in writer.part = nil }
        if let result { reply(t.id, result) }
    }

    func begin(_ t: Transfer) {
        guard t.id > lastID else { reply(t.id, .failed(.broken)); return }
        lastID = t.id
        guard enabled(t.content) else { reply(t.id, .failed(.disabled)); return }
        guard incoming == nil else { reply(t.id, .failed(.busy)); return }
        guard t.size >= 0 else { reply(t.id, .failed(.broken)); return }
        var name: String?
        if case .file(let raw) = t.content { name = FileNames.clean(raw) }
        guard t.size <= (name == nil ? Transfer.maxClipboard : Transfer.maxFile) else {
            reply(t.id, .failed(.tooLarge)); return
        }
        incoming = t
        filename = name
        ready = false
        received = 0
        written = 0
        guard let name else { started(); return }
        guard let directory else { end(.failed(.unsupported)); return }
        peer.progress = "\(name.prefix(36))　0%"
        io.async { [weak self, writer] in
            do {
                writer.part = try PartialFile(directory: directory, size: t.size)
                DispatchQueue.main.async { [weak self] in
                    if self?.incoming == t { self?.started() }
                }
            } catch {
                let reason = error as? TransferFailure ?? .broken
                DispatchQueue.main.async { [weak self] in
                    if self?.incoming == t { self?.end(.failed(reason)) }
                }
            }
        }
    }

    private func started() {
        guard let t = incoming else { return }
        ready = true
        reply(t.id, .received(0))
        if t.size == 0 { complete(t) }
    }

    func receive(_ packet: BlobPacket) {
        guard let t = incoming, packet.id == t.id else {
            if cancelled != packet.id { reply(packet.id, .failed(.broken)) }
            return
        }
        let amount = Int64(packet.data.count)
        guard ready, amount > 0, amount <= Transfer.chunk, received + amount <= t.size,
              received + amount - written <= Transfer.window else { end(.failed(.broken)); return }
        received += amount
        if case .file = t.content {
            io.async { [weak self, writer] in
                do {
                    guard let part = writer.part else { return }
                    try part.write(packet.data)
                    DispatchQueue.main.async { [weak self] in self?.ack(t, amount) }
                } catch {
                    let reason = error as? TransferFailure ?? .broken
                    writer.part = nil
                    DispatchQueue.main.async { [weak self] in
                        if self?.incoming == t { self?.end(.failed(reason)) }
                    }
                }
            }
        } else {
            bytes.append(packet.data)
            ack(t, amount)
        }
    }

    private func ack(_ t: Transfer, _ amount: Int64) {
        guard incoming == t else { return }
        written += amount
        reply(t.id, .received(written))
        if let filename, written * 100 / t.size != (written - amount) * 100 / t.size {
            peer.progress = "\(filename.prefix(36))　\(written * 100 / t.size)%"
        }
        if written == t.size { complete(t) }
    }

    private func complete(_ t: Transfer) {
        ready = false
        io.async { [weak self, writer, bytes, filename] in
            let result: TransferReply
            if let filename {
                guard let part = writer.part else { return }
                do { try part.finish(filename); result = .done }
                catch { result = .failed(error as? TransferFailure ?? .broken) }
                writer.part = nil
            } else {
                result = ClipboardData.valid(bytes, t.content) ? .done : .failed(.broken)
            }
            DispatchQueue.main.async { [weak self] in
                guard let self, self.incoming == t else { return }
                if case .file = t.content { self.end(result); return }
                guard result == .done else { self.end(result); return }
                let item = NSPasteboardItem()
                guard item.setData(bytes, forType: t.content == .clipboardPNG ? .png : .string)
                else { self.end(.failed(.broken)); return }
                self.board.clearContents()
                self.end(self.board.writeObjects([item]) ? .done : .failed(.broken))
            }
        }
    }

    func request() {
        guard peer.clipboardAllowed else { reply(0, .failed(.disabled)); return }
        guard outgoing == nil, !checking else { reply(0, .failed(.busy)); return }
        guard let (content, data) = ClipboardData.read(board), !data.isEmpty else { reply(0, .failed(.empty)); return }
        guard data.count <= Transfer.maxClipboard else { reply(0, .failed(.tooLarge)); return }
        checking = true
        io.async { [weak self] in
            let valid = ClipboardData.valid(data, content)
            DispatchQueue.main.async { [weak self] in
                guard let self, !self.stopped else { return }
                self.checking = false
                guard self.enabled(content) else { self.reply(0, .failed(.disabled)); return }
                guard valid else { self.reply(0, .failed(.broken)); return }
                let t = Transfer(id: self.nextID, content: content, size: Int64(data.count))
                self.nextID &+= 1
                self.outgoing = t
                self.payload = data
                self.peer.send(.transfer(t))
            }
        }
    }

    private func clearOutgoing() {
        outgoing = nil
        payload = Data()
        sent = 0
        confirmed = -1
        peer.discardBlobs()
    }

    func response(_ id: UInt32, _ response: TransferReply) {
        if response == .cancelled, incoming?.id == id { end(nil); return }
        guard let t = outgoing, t.id == id else { return }
        guard case .received(let n) = response else { clearOutgoing(); return }
        guard n >= 0, n <= sent, n > confirmed,
              n == t.size || n % Int64(Transfer.chunk) == 0 else {
            clearOutgoing(); reply(id, .failed(.broken)); return
        }
        confirmed = Int(n)
        while sent < payload.count && sent - confirmed < Transfer.window {
            let upper = min(sent + Transfer.chunk, payload.count)
            peer.sendBlob(BlobPacket(id: id, data: payload.subdata(in: sent..<upper)))
            sent = upper
        }
    }
}
