import Foundation
import Network

enum Addresses {
    static func eligible(_ ip: UInt32, interface: String) -> Bool {
        interface.hasPrefix("utun") && ip & 0xffc0_0000 == 0x6440_0000
    }

    static func local(all: Bool = false) -> Set<String> {
        var first: UnsafeMutablePointer<ifaddrs>?
        var result = Set<String>()
        guard getifaddrs(&first) == 0 else { return result }
        defer { freeifaddrs(first) }
        var entry = first
        while let item = entry?.pointee {
            entry = item.ifa_next
            guard item.ifa_flags & UInt32(IFF_UP) != 0, let addr = item.ifa_addr,
                addr.pointee.sa_family == AF_INET
            else { continue }
            let ip = addr.withMemoryRebound(to: sockaddr_in.self, capacity: 1) { $0.pointee.sin_addr }
            if all || eligible(UInt32(bigEndian: ip.s_addr), interface: String(cString: item.ifa_name)) {
                result.insert(String(cString: inet_ntoa(ip)))
            }
        }
        return result
    }
}

@MainActor
final class Peer {
    let address: String
    let connection: NWConnection
    var handshake = Handshake()
    var device: String?
    var deadline = HostClock.now + 10
    var channel = WireChannel()
    private let writer = TCPWriter()
    var keys: SessionSecrets? {
        didSet { if let keys { writer.secure(keys) } }
    }
    var udp: FastSocket?
    var fast = false
    var audioRate = 128000
    func sendAudio(_ packet: AudioPacket) {
        if fast { udp?.audio(packet) } else { write(WireEncoder.frame(packet), .audio) }
    }
    let source: String
    private var closed = false
    enum Priority { case control, audio, video, blob, preview }
    private var control: [Data] = [], audio: [Data] = [], video: [Data] = [], blobs: [Data] = [], previews: [Data] = []
    private var cursor: Data?
    private var sending = false
    weak var owner: Host?

    init(_ connection: NWConnection, address: String, source: String, owner: Host) {
        self.connection = connection
        self.address = address
        self.source = source
        self.owner = owner
    }

    private struct First: Decodable {
        struct Hello: Decodable { let version: Int }
        let hello: Hello
    }

    func start() {
        connection.stateUpdateHandler = { [weak self] state in
            if case .failed = state { MainActor.assumeIsolated { self?.owner?.drop(self) } }
        }
        connection.start(queue: .main)
        receive()
    }

    private func receive() {
        connection.receive(minimumIncompleteLength: 1, maximumLength: device == nil ? 4096 : 16384) {
            [weak self] data, _, done, error in
            MainActor.assumeIsolated {
                guard let self, !self.closed, let owner = self.owner else { return }
                do {
                    if let data { self.channel.append(data) }
                    while !self.closed, let frame = try self.channel.next() {
                        if case .blob(let packet) = frame {
                            owner.receive(packet, from: self)
                            continue
                        }
                        guard case .json(let body) = frame else { throw Wire.WireError.badFrame }
                        if self.handshake.initial,
                            let first = try? JSONDecoder().decode(First.self, from: body),
                            first.hello.version != Wire.protocolVersion
                        {
                            owner.drop(self, .version)
                            return
                        }
                        owner.handle(try JSONDecoder().decode(ClientMessage.self, from: body), from: self)
                    }
                    if done || error != nil { owner.drop(self) } else if !self.closed { self.receive() }
                } catch { owner.drop(self) }
            }
        }
    }

    func send(_ message: HostMessage) {
        guard let data = try? WireEncoder.frame(message) else {
            owner?.drop(self)
            return
        }
        if case .cursor = message {
            cursor = data
            drain()
        } else {
            write(data)
        }
    }

    func discardAudio() {
        audio.removeAll()
        if fast { udp?.discardAudio() }
    }
    func discardVideo() { video.removeAll() }
    func discardBlobs() { blobs.removeAll() }

    func write(_ data: Data, _ priority: Priority = .control) {
        guard !closed else { return }
        // open は鍵の切り替えより前に送る。
        if device == nil {
            transmit(data, scheduled: false)
            return
        }
        switch priority {
        case .control:
            guard control.count < 256 else {
                owner?.drop(self)
                return
            }
            control.append(data)
        case .audio:
            if audio.count == 9 { audio.removeFirst() }  // 9 × 1024 / 48000 = 192 ms
            audio.append(data)
        case .video:
            guard video.count < 16 else {
                owner?.drop(self)
                return
            }
            video.append(data)
        case .blob:
            guard blobs.count < 4 else {
                owner?.drop(self)
                return
            }
            blobs.append(data)
        case .preview:
            previews.append(data)  // 同時に撮る枚数は Session が抑える
        }
        drain()
    }

    private func drain() {
        guard !closed, !sending else { return }
        let next: Data
        if !control.isEmpty {
            next = control.removeFirst()
        } else if let cursor {
            next = cursor
            self.cursor = nil
        } else if !audio.isEmpty {
            next = audio.removeFirst()
        } else if !video.isEmpty {
            next = video.removeFirst()
        } else if !blobs.isEmpty {
            next = blobs.removeFirst()
        } else if !previews.isEmpty {
            next = previews.removeFirst()
        } else {
            return
        }
        sending = true
        transmit(next, scheduled: true)
    }

    private func transmit(_ data: Data, scheduled: Bool) {
        writer.send(data, connection, limit: device == nil ? Wire.maxHandshakeFrame : Wire.maxFrame) { [weak self] ok in
            if !ok {
                self?.owner?.drop(self)
            } else if scheduled {
                self?.sending = false
                self?.drain()
            }
        }
    }

    func close(_ reason: DenyReason?) {
        guard !closed else { return }
        closed = true
        guard let reason, let data = try? WireEncoder.frame(.denied(reason))
        else {
            connection.cancel()
            return
        }
        writer.send(data, connection, limit: Wire.maxHandshakeFrame) { [connection] _ in connection.cancel() }
        DispatchQueue.main.asyncAfter(deadline: .now() + 1) { [connection] in connection.cancel() }
    }
}

// open、鍵の切り替え、暗号化、送信の順序を同じキューで保つ。受信側とは状態を共有しない。
private final class TCPWriter: @unchecked Sendable {
    private let queue = DispatchQueue(label: "Deskmote.tcp", qos: .userInitiated)
    private var channel = WireChannel()
    func secure(_ keys: SessionSecrets) {
        queue.async { self.channel.secure(keys, client: false) }
    }
    func send(
        _ data: Data, _ connection: NWConnection, limit: Int,
        completion: @escaping @MainActor @Sendable (Bool) -> Void
    ) {
        queue.async {
            guard let frame = try? self.channel.outbound(data, limit: limit) else {
                DispatchQueue.main.async { completion(false) }
                return
            }
            connection.send(
                content: frame,
                completion: .contentProcessed { error in
                    DispatchQueue.main.async { completion(error == nil) }
                })
        }
    }
}

@MainActor
final class Transport {
    private var sockets: [String: FastSocket] = [:]
    private var listeners: [String: NWListener] = [:]
    private var peers: [Peer] = []
    weak var owner: Host?

    func refresh(loopback: Bool, port: UInt16 = Wire.port) {
        var addresses = Addresses.local()
        #if DEBUG
            if loopback { addresses = ["127.0.0.1"] }
        #endif
        owner?.failedPorts.formIntersection(addresses)
        for address in listeners.keys where !addresses.contains(address) { remove(address) }
        for address in addresses where listeners[address] == nil {
            let tcp = NWProtocolTCP.Options()
            tcp.noDelay = true
            tcp.enableKeepalive = true
            tcp.keepaliveIdle = 15
            tcp.keepaliveInterval = 5
            tcp.keepaliveCount = 3
            let options = NWParameters(tls: nil, tcp: tcp)
            options.requiredLocalEndpoint = .hostPort(host: .init(address), port: .init(rawValue: port)!)
            guard let listener = try? NWListener(using: options) else {
                owner?.failedPorts.insert(address)
                continue
            }
            sockets[address] = FastSocket(address, port)
            listeners[address] = listener
            listener.stateUpdateHandler = { [weak self, weak listener] state in
                MainActor.assumeIsolated {
                    guard let self, let listener, self.listeners[address] === listener else { return }
                    switch state {
                    case .failed, .waiting:
                        self.remove(address)
                        self.owner?.failedPorts.insert(address)
                    case .ready:
                        self.owner?.listening.insert(address)
                        self.owner?.failedPorts.remove(address)
                    default: break
                    }
                }
            }
            listener.newConnectionHandler = { [weak self, weak listener] connection in
                MainActor.assumeIsolated {
                    guard let self, let owner = self.owner, let listener, self.listeners[address] === listener,
                        case .hostPort(.ipv4(let ip), _) = connection.endpoint
                    else {
                        connection.cancel()
                        return
                    }
                    let source = ip.rawValue.map(String.init).joined(separator: ".")
                    if address != "127.0.0.1" {
                        let local = Addresses.local(all: true)
                        guard local.contains(address), !local.contains(source), ip.rawValue.first != 127 else {
                            connection.cancel()
                            return
                        }
                    }
                    let pending = self.peers.filter { $0.device == nil }
                    let protected = owner.pairing?.revealed == true ? owner.pairing?.owner : nil
                    if let index = Self.eviction(pending.map { ($0.source, $0.handshake.id == protected) }, source) {
                        owner.drop(pending[index])
                    }
                    let peer = Peer(connection, address: address, source: source, owner: owner)
                    peer.udp = self.sockets[address]
                    self.peers.append(peer)
                    peer.start()
                }
            }
            listener.start(queue: .main)
        }
    }

    nonisolated static func eviction(_ pending: [(source: String, protected: Bool)], _ incoming: String) -> Int? {
        let same = pending.filter { $0.source == incoming }.count >= 2
        guard same || pending.count >= 8 else { return nil }
        return pending.firstIndex { !$0.protected && (!same || $0.source == incoming) }
    }

    func expire(_ now: TimeInterval) {
        for peer in peers where peer.device == nil && now >= peer.deadline { owner?.drop(peer) }
    }

    func cancelPair(_ id: UUID) { owner?.drop(peers.first { $0.handshake.id == id }) }
    func forget(_ peer: Peer) { peers.removeAll { $0 === peer } }

    private func remove(_ address: String) {
        sockets.removeValue(forKey: address)?.close()
        listeners.removeValue(forKey: address)?.cancel()
        owner?.listening.remove(address)
        for peer in peers where peer.address == address { owner?.drop(peer) }
    }

    func shutdown() { for address in listeners.keys { remove(address) } }
}

// fd、暗号の通し番号、再送用の画像はすべて queue 上だけで扱う。
final class FastSocket: @unchecked Sendable {
    private let queue = DispatchQueue(label: "Deskmote.datagrams", qos: .userInteractive)
    private let fd: Int32, address: String
    private let source: DispatchSourceRead
    private var channel: FastChannel?, destination: sockaddr_in?
    private var receive: (@MainActor @Sendable (Data, UInt64, FastRate) -> Void)?
    private var free: (@MainActor @Sendable () -> Void)?
    private var rate = FastRate(), pacer = FastPacer(), frames = [UInt32: FastFrame]()
    private var previous = Data(), scheduled = false, blocked = false, closed = false
    private var lastReceived = 0.0
    init?(_ address: String, _ port: UInt16) {
        let socket = Darwin.socket(AF_INET, SOCK_DGRAM, 0)
        guard socket >= 0 else { return nil }
        var addr = sockaddr_in()
        addr.sin_family = sa_family_t(AF_INET)
        addr.sin_len = UInt8(MemoryLayout<sockaddr_in>.size)
        addr.sin_port = port.bigEndian
        addr.sin_addr.s_addr = inet_addr(address)
        let ok = withUnsafePointer(to: &addr) { p in
            p.withMemoryRebound(to: sockaddr.self, capacity: 1) {
                Darwin.bind(socket, $0, socklen_t(MemoryLayout<sockaddr_in>.size))
            }
        }
        guard ok == 0, fcntl(socket, F_SETFL, O_NONBLOCK) == 0 else {
            Darwin.close(socket)
            return nil
        }
        self.address = address
        fd = socket
        source = DispatchSource.makeReadSource(fileDescriptor: socket, queue: queue)
        source.setCancelHandler { Darwin.close(socket) }
        source.setEventHandler { [weak self] in self?.read() }
        source.resume()
    }
    func close() {
        queue.async {
            self.closed = true
            self.source.cancel()
        }
    }
    func start(
        _ keys: SessionSecrets, free: @escaping @MainActor @Sendable () -> Void,
        receive: @escaping @MainActor @Sendable (Data, UInt64, FastRate) -> Void
    ) {
        queue.async {
            self.clear()
            self.channel = FastChannel(keys, client: false)
            self.receive = receive
            self.free = free
            self.rate = FastRate()
        }
    }
    private func clear() {
        destination = nil
        pacer = FastPacer()
        frames.removeAll()
        blocked = false
        previous = Data()
    }
    func stop(final: Bool) {
        queue.async {
            self.clear()
            if final {
                self.channel = nil
                self.receive = nil
                self.free = nil
            }
        }
    }
    func configure(_ limit: Int, _ audio: Bool) {
        queue.async {
            self.rate.limit = limit
            self.rate.audio = audio
        }
    }
    private func read() {
        var buf = [UInt8](repeating: 0, count: 1201)
        for _ in 0..<64 {
            var from = sockaddr_in()
            var len = socklen_t(MemoryLayout<sockaddr_in>.size)
            let n = withUnsafeMutablePointer(to: &from) { p in
                p.withMemoryRebound(to: sockaddr.self, capacity: 1) { recvfrom(fd, &buf, 1201, 0, $0, &len) }
            }
            guard n >= 0 else { return }
            guard !closed, n <= 1200, let channel, let receive, let packet = channel.open(Data(buf.prefix(n))) else {
                continue
            }
            let data = packet.body
            let feedback = try? FastFeedback.parse(data)
            guard data == Data([1]) || data.first == 2 || feedback != nil else { continue }
            if packet.newest {
                if destination?.sin_addr.s_addr != from.sin_addr.s_addr || destination?.sin_port != from.sin_port
                    || HostClock.now - lastReceived > 1
                {
                    let ip = withUnsafeBytes(of: from.sin_addr.s_addr) { $0.map(String.init).joined(separator: ".") }
                    if address == "127.0.0.1" {
                        guard ip == address else { continue }
                    } else {
                        let local = Addresses.local(all: true)
                        guard local.contains(address), !local.contains(ip), !ip.hasPrefix("127.") else { continue }
                    }
                    destination = from
                }
            }
            guard destination != nil else { continue }
            lastReceived = HostClock.now
            if let f = feedback, f.highest <= channel.sent {
                rate.feedback(f, now: lastReceived)
                for q in f.requests.prefix(16) {
                    if pacer.bytes > 256000 { break }
                    for p in frames[q.frame]?.repair(block: q.block, missing: q.missing) ?? [] {
                        pacer.enqueue(p, .repair)
                    }
                }
                drain()
            }
            let snapshot = rate
            DispatchQueue.main.async { receive(data, packet.sequence, snapshot) }
        }
    }
    func state(_ state: FastState) {
        queue.async {
            self.pacer.enqueue(state.data, .state)
            self.drain()
        }
    }
    func hungry(_ on: Bool) { queue.async { self.rate.hungry = on } }
    func discardAudio() {
        queue.async {
            self.previous = Data()
            self.pacer.discardAudio()
        }
    }
    func audio(_ a: AudioPacket) {
        queue.async {
            guard a.data.count <= 1159 else { return }
            let prev = self.previous.count + a.data.count <= 1159 ? self.previous : Data()
            var d = Data([3]) + fastBE(a.sequence) + fastBE(UInt16(a.data.count)) + a.data
            d += fastBE(UInt16(prev.count)) + prev
            self.previous = a.data
            self.pacer.enqueue(d, .audio)
            self.drain()
        }
    }
    func video(_ packet: VideoPacket, refresh: Bool) {
        queue.async {
            guard let frame = FastFrame(packet, refresh: refresh, loss: self.rate.loss) else { return }
            if refresh { self.frames.removeAll() }
            self.frames[packet.sequence] = frame
            while self.frames.count > 16 || self.frames.values.reduce(0, { $0 + $1.byteCount }) > 24 * 1024 * 1024 {
                self.frames[self.frames.keys.min()!] = nil
            }
            self.blocked = true
            let before = self.pacer.bytes
            for d in frame.packets { self.pacer.enqueue(d, .video) }
            self.rate.encoded(payload: frame.byteCount, transport: self.pacer.bytes - before)
            self.drain()
        }
    }
    func discard() {
        queue.async {
            self.pacer = FastPacer()
            self.frames.removeAll()
            self.blocked = false
        }
    }
    private func drain() {
        guard !closed, !scheduled, let channel, var to = destination, HostClock.now - lastReceived < 2 else { return }
        for _ in 0..<4 {
            let now = HostClock.now
            if pacer.bytes == 0, let n = rate.padding(now: now) { pacer.enqueue(Data([4]) + Data(count: n), .video) }
            guard let body = pacer.pop(now: now, rate: rate.pacing), let d = try? channel.seal(body) else { break }
            _ = withUnsafePointer(to: &to) { p in
                p.withMemoryRebound(to: sockaddr.self, capacity: 1) { addr in
                    d.withUnsafeBytes {
                        sendto(fd, $0.baseAddress, d.count, 0, addr, socklen_t(MemoryLayout<sockaddr_in>.size))
                    }
                }
            }
            rate.sent(channel.sent, bytes: d.count, now: now)
        }
        if blocked && pacer.backlog(rate.pacing, now: HostClock.now) <= 0.04 {
            blocked = false
            if let free { DispatchQueue.main.async { free() } }
        }
        if pacer.bytes > 0 || blocked {
            scheduled = true
            queue.asyncAfter(deadline: .now() + max(0, pacer.deadline - HostClock.now)) {
                self.scheduled = false
                self.drain()
            }
        }
    }
}
