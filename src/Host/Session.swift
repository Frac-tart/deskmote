import AppKit

struct Launch {
    private(set) var test = false, loopback = false, ephemeral = false
    private(set) var filesDir: URL?
    private(set) var autoPair = false
    /// 試験では、使用中のアプリとぶつからない番号に変える
    private(set) var port = Wire.port
    #if DEBUG
        var pairLog: String?
        var accept = false
        var log: FileHandle?
    #endif

    init() {
        #if DEBUG
            let args = CommandLine.arguments
            func value(_ flag: String) -> String? {
                guard let i = args.firstIndex(of: flag), i + 1 < args.count else { return nil }
                return args[i + 1]
            }
            test = args.contains("--test-source")
            if test, let path = value("--files-dir") { filesDir = URL(fileURLWithPath: path) }
            loopback = args.contains("--loopback")
            ephemeral = args.contains("--ephemeral")
            if test, let n = value("--port").flatMap({ UInt16($0) }) { port = n }
            pairLog = value("--pair-log")
            accept = args.contains("--pair-accept")
            autoPair = accept || pairLog != nil
            if test, let path = value("--input-log") {
                let fd = open(path, O_WRONLY | O_APPEND | O_CREAT | O_NOFOLLOW, 0o600)
                if fd >= 0 { log = FileHandle(fileDescriptor: fd, closeOnDealloc: true) }
            }
            Video.busyPattern = test && args.contains("--busy")
            Video.busyPause = test && args.contains("--busy-pause")
            if test, let path = value("--video-log") {
                let fd = open(path, O_WRONLY | O_TRUNC | O_CREAT | O_NOFOLLOW, 0o600)
                if fd >= 0 { Video.log = FileHandle(fileDescriptor: fd, closeOnDealloc: true) }
            }
        #endif
    }
}

@MainActor
final class Session {
    let peer: Peer
    private let launch: Launch
    let transfers: Transfers
    private let sound = AudioCapture()
    private var wantsAudio = false
    private var source = StreamSource.display
    private var announcing = false
    private var windowPID: pid_t?
    private var checkWindow = 0.0
    private let video = Video()
    private var receiver = FastInputReceiver()
    private var tcp = FastRate()
    private var lastState = 0.0
    private var lastUDP = 0.0, lastRefresh = -Double.infinity, tcpDeadline = 0.0
    private var moves = CGPoint.zero
    private var stopped = false
    private var latestFeedback: UInt64 = 0
    private var tcpWake: Task<Void, Never>?
    private func tune(_ rate: FastRate) {
        video.tune(rate.video)
        if peer.audioRate != rate.audioRate {
            peer.audioRate = rate.audioRate
            sound.bitrate(rate.audioRate)
        }
    }

    private func route(_ fast: Bool) {
        guard peer.fast != fast else { return }
        peer.fast = fast
        peer.discardVideo()
        peer.discardAudio()
        tcpWake?.cancel()
        tcpDeadline = 0
        if !fast {
            peer.udp?.stop(final: false)
            tune(tcp)
        }
        video.blocked = false
        video.keyframe()
        cursor = nil
    }

    private func bundle(_ body: Data, _ number: UInt64?) {
        var candidate = receiver
        guard let actions = try? candidate.receive(body, sequence: number),
            actions.allSatisfy({ message in
                switch message {
                case .stream, .source, .viewport, .targets, .readText, .replaceText: return true
                default: return InputRules.valid(message)
                }
            })
        else { return }
        receiver = candidate
        for action in actions where !stopped { handle(action) }
        cursor = nil
        if number == nil { peer.send(.inputDone(sequence: receiver.done)) }
    }

    private func datagram(_ data: Data, _ number: UInt64, _ rate: FastRate) {
        guard !stopped else { return }
        lastUDP = now
        tune(rate)
        #if DEBUG
            noteRate = rate
        #endif
        route(true)
        if data.first == 2 { bundle(Data(data.dropFirst()), number) }
        if let f = try? FastFeedback.parse(data), number > latestFeedback {
            latestFeedback = number
            video.ack(f.decoded)
            if f.refresh && now - lastRefresh > max(0.25, rate.rtt * 2.5) {
                lastRefresh = now
                peer.udp?.discard()
                video.blocked = false
                video.keyframe(hard: false)
            }
        }
        if data.first != 3 || now - lastState >= 0.45 {
            #if DEBUG
                if launch.test {
                    report(simulatedPoint)
                    return
                }
            #endif
            report(CGEvent(source: nil)?.location ?? .zero)
        }
    }

    private func report(_ global: CGPoint) {
        let p = CGPoint(x: global.x - (screen?.bounds.minX ?? 0), y: global.y - (screen?.bounds.minY ?? 0))
        cursor = p
        if peer.fast {
            lastState = now
            peer.udp?.state(.init(done: receiver.done, x: p.x, y: p.y, mx: moves.x, my: moves.y))
        } else {
            peer.send(.cursor(x: p.x, y: p.y, mx: moves.x, my: moves.y))
        }
    }
    private let input = Input()
    private let reader = FocusReader()
    private let elements = ElementReader()
    private let editor = TextEditor()
    private var wantsTargets = false, readingTargets = false, nextTargets = 0.0
    private var targets: [CGRect]?
    #if DEBUG
        private var nextNote = 0.0, noteRate: FastRate?
        private var simulatedText = "試験の文章です。"
        private var simulatedTextID: UInt32 = 0
    #endif
    private var screen: Screen?
    private var config = StreamConfig.standard
    private var permission: HostMessage?
    #if DEBUG
        private var simulatedPoint = CGPoint(x: 960, y: 540)
    #endif
    private var cursor: CGPoint?
    private var image: Data?
    private var hot: CGPoint?
    private var focus: FocusState?
    private var lastClick = -Double.infinity
    private var nextRead = 0.0
    /// まだ知らせていないクリックの位置
    private var clicked: CGPoint?
    private var ticks = 0
    private var reading = false
    private var timer: Task<Void, Never>?
    private var canControl = false
    private var canCapture = false
    private var retry = 0.0
    private var now: Double { HostClock.now }

    init(peer: Peer, launch: Launch) {
        transfers = Transfers(peer: peer, launch: launch)
        self.peer = peer
        self.launch = launch
        if let keys = peer.keys {
            peer.udp?.start(
                keys,
                free: { [weak self] in
                    if let self, self.peer.fast { self.video.resume() }
                }, receive: { [weak self] in self?.datagram($0, $1, $2) })
        }
        tune(tcp)
        video.output = { [weak self, weak peer] packet, refresh in
            guard let self else { return }
            if announcing, let screen {
                announcing = false
                peer?.send(.source(source))
                peer?.send(.display(width: screen.bounds.width, height: screen.bounds.height))
            }
            if peer?.fast == true {
                video.blocked = true
                peer?.udp?.hungry(video.hungry)
                peer?.udp?.video(packet, refresh: refresh)
                return
            }
            let data = WireEncoder.frame(packet)
            tcp.sent(UInt64(packet.sequence), bytes: data.count, now: now)
            tcpDeadline = max(tcpDeadline, now) + Double(data.count) * 8 / tcp.rate
            let delay = tcpDeadline - now - 0.04
            if delay > 0 {
                video.blocked = true
                tcpWake = Task { [weak self] in
                    try? await Task.sleep(for: .seconds(delay))
                    if !Task.isCancelled { self?.video.resume() }
                }
            }
            if data.count <= Wire.maxFrame + 4 { peer?.write(data, .video) } else { peer?.owner?.drop(peer) }
        }
        video.failed = { [weak self] in
            guard let self else { return }
            video.stop()
            if source != .display { select(.display) } else { retry = now + 2 }
        }
        peer.send(
            .features(
                HostFeatures(
                    audio: AACEncoder.supported, clipboard: peer.owner?.clipboard == true,
                    files: peer.owner?.files == true && (!launch.test || launch.filesDir != nil),
                    windows: true, virtualDisplay: launch.test || peer.owner?.virtual.supported == true,
                    fast: true, targets: true, textEdit: true, maxFPS: Screen.current(test: launch.test).fps, previews: true)))
        timer = Task { [weak self] in
            while !Task.isCancelled {
                self?.tick()
                try? await Task.sleep(for: .nanoseconds(16_666_667))
            }
        }
    }

    func stop() {
        stopped = true
        forgetText()
        tcpWake?.cancel()
        peer.udp?.stop(final: true)
        transfers.stop()
        sound.set(false, peer: peer, test: launch.test)
        if case .virtualDisplay = source { peer.owner?.virtual.disconnected() }
        timer?.cancel()
        timer = nil
        video.stop()
        if !launch.test { input.release() }
    }

    func refresh(capture: Bool, control: Bool) {
        let status = HostMessage.permission(screen: capture, accessibility: control)
        if permission != status {
            if !capture || !control || permission != nil { peer.send(status) }
            permission = status
        }
        if canControl && !control {
            input.release()
            focus = nil
            forgetText()
            sendTargets([])
        }
        canControl = control
        sound.set(wantsAudio && capture, peer: peer, test: launch.test)
        if !capture && canCapture {
            video.stop()
            peer.udp?.discard()
            peer.discardVideo()
        }
        let restart = !canCapture || (retry > 0 && now >= retry)
        canCapture = capture
        switch source {
        case .display: update(Screen.current(test: launch.test), restart: restart)
        case .window: if restart { startVideo() }
        case .virtualDisplay:
            if !launch.test, let screen {
                if CGDisplayIsOnline(screen.id) == 1 {
                    update(Screen.display(screen.id), restart: restart)
                } else {
                    select(.display)
                }
            } else if restart {
                startVideo()
            }
        }
    }

    private let previews = Previews()
    private var previewing = 0

    private func preview(_ id: UInt32, icon: Bool) {
        guard previewing < 8 else { return }
        previewing += 1
        Task { [weak self] in
            guard let self else { return }
            var image: Data?, picture: Data?
            if canCapture, canControl, !stopped {
                #if DEBUG
                    if launch.test {
                        image = Self.samplePreview(id)
                        picture = icon ? Previews.png(NSApp.applicationIconImage) : nil
                    }
                #endif
                if !launch.test {
                    if id == 0 {
                        image = await previews.display(Screen.current(test: false).id)
                    } else if let window = WindowTarget.list(test: false).first(where: { $0.info.id == id }) {
                        picture = icon ? Previews.icon(window.pid) : nil
                        image = await previews.window(id)
                    }
                }
            }
            previewing -= 1
            // 撮っている間に許可が外れたら送らない
            if !canCapture { image = nil }
            if !stopped, let frame = try? WireEncoder.frame(HostMessage.windowPreview(id: id, icon: picture, image: image)) {
                peer.write(frame, .preview)
            }
        }
    }

    #if DEBUG
        /// 試験用の画像。番号ごとに色と縦横比を変える
        private static func samplePreview(_ id: UInt32) -> Data? {
            let size = id == 0 ? CGSize(width: 480, height: 270) : id == 1 ? CGSize(width: 480, height: 320) : CGSize(width: 300, height: 480)
            guard let context = CGContext(data: nil, width: Int(size.width), height: Int(size.height), bitsPerComponent: 8, bytesPerRow: 0,
                                          space: CGColorSpace(name: CGColorSpace.sRGB)!, bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue) else { return nil }
            context.setFillColor([NSColor.systemTeal, .systemOrange, .systemPurple][Int(id) % 3].cgColor)
            context.fill(CGRect(origin: .zero, size: size))
            context.setFillColor(NSColor.white.cgColor)
            context.fill(CGRect(x: 0, y: size.height - 36, width: size.width, height: 36))
            for i in 0..<6 { context.fill(CGRect(x: 30, y: 30 + Double(i) * 34, width: size.width * (0.4 + Double(i % 3) * 0.15), height: 12)) }
            return context.makeImage().flatMap { Previews.encode($0, .heic) }
        }
    #endif

    private func forgetText() { Task { [editor] in await editor.invalidate() } }

    /// いま操作してよいアプリ。1つのウインドウを映しているときは、そのアプリが前面にあるときだけ
    private var frontPID: pid_t? {
        guard canCapture, canControl, !announcing, !launch.test,
            let pid = NSWorkspace.shared.frontmostApplication?.processIdentifier
        else { return nil }
        if case .window = source, pid != windowPID { return nil }
        return pid
    }

    private func readText() {
        #if DEBUG
            if launch.test {
                simulatedTextID += 1
                let end = simulatedText.utf16.count
                peer.send(.text(.init(id: simulatedTextID, text: simulatedText, selectionStart: end, selectionLength: 0, multiline: true)))
                return
            }
        #endif
        guard let pid = frontPID, let focus, focus.editable, !focus.secure else {
            peer.send(.text(.init(id: 0, text: "", selectionStart: 0, selectionLength: 0, multiline: false)))
            return
        }
        Task { [weak self, editor] in
            let snapshot = await editor.read(pid: pid)
            guard let self, !stopped else { return }
            guard frontPID == pid else {
                forgetText()
                peer.send(.text(.init(id: 0, text: "", selectionStart: 0, selectionLength: 0, multiline: false)))
                return
            }
            peer.send(.text(snapshot))
        }
    }

    private func replaceText(_ id: UInt32, _ text: String) {
        #if DEBUG
            if launch.test {
                let same = id != 0 && id == simulatedTextID
                if same { simulatedText = text }
                peer.send(.textResult(id: id, same ? .done : .changed))
                return
            }
        #endif
        guard frontPID != nil else {
            peer.send(.textResult(id: id, .changed))
            return
        }
        Task { [weak self, editor] in
            let result = await editor.replace(id: id, text: text)
            if let self, !stopped { peer.send(.textResult(id: id, result)) }
        }
    }

    private func sendTargets(_ list: [CGRect]) {
        guard targets ?? [] != list else { return }
        targets = list
        let origin = screen?.bounds.origin ?? .zero
        peer.send(
            .targets(
                list.map {
                    WireRect(x: $0.minX - origin.x, y: $0.minY - origin.y, width: $0.width, height: $0.height)
                }))
    }

    private func findTargets() {
        guard wantsTargets, !readingTargets, now >= nextTargets, let screen else { return }
        nextTargets = now + 0.5
        #if DEBUG
            if launch.test {
                sendTargets([
                    CGRect(x: 600, y: 300, width: 120, height: 40), CGRect(x: 760, y: 300, width: 120, height: 40),
                    CGRect(x: 960, y: 700, width: 24, height: 24),
                ])
                return
            }
        #endif
        guard let pid = frontPID else {
            sendTargets([])
            return
        }
        var area = screen.bounds
        if let v = video.viewport {
            let seen = CGRect(x: v.rect.x, y: v.rect.y, width: v.rect.width, height: v.rect.height)
                .offsetBy(dx: area.minX, dy: area.minY).intersection(area)
            if seen.width >= 1 && seen.height >= 1 { area = seen }
        }
        readingTargets = true
        Task { [weak self, elements] in
            let list = await elements.read(pid: pid, area: area)
            guard let self else { return }
            readingTargets = false
            guard !stopped, wantsTargets, self.screen == screen, let list else { return }
            sendTargets(frontPID == pid ? list : [])
        }
    }

    private var choice = 0

    private func select(_ requested: StreamSource) {
        choice += 1
        let choice = choice
        forgetText()
        sendTargets([])
        let target: Screen
        switch requested {
        case .display:
            target = Screen.current(test: launch.test)
        case .window(let id):
            guard canCapture, canControl,
                let window = WindowTarget.list(test: launch.test).first(where: { $0.info.id == id })
            else {
                select(.display)
                return
            }
            window.raise()
            windowPID = window.pid
            target = window.screen(test: launch.test)
        case .virtualDisplay(let w, let h, let scale):
            guard VirtualScreen.valid(w, h, scale) else { return }
            guard canCapture, let virtual = peer.owner?.virtual else {
                select(.display)
                return
            }
            announcing = false  // 作り終わる前に、いまの画面を結果として返さない
            Task { [weak self] in
                let made = await virtual.make(requested, test: self?.launch.test == true)
                guard let self, choice == self.choice, !stopped else { return }
                if let made { show(requested, made) } else { select(.display) }
            }
            return
        }
        peer.owner?.virtual.remove()
        show(requested, target)
    }

    private func show(_ requested: StreamSource, _ target: Screen) {
        video.viewport = nil
        source = requested
        announcing = canCapture
        if !announcing { peer.send(.source(requested)) }
        screen = nil
        update(target, restart: true)
    }

    private func update(_ current: Screen, restart: Bool) {
        let changed = screen != current
        if changed {
            if !announcing && screen?.bounds.size != current.bounds.size {
                peer.send(.display(width: current.bounds.width, height: current.bounds.height))
            }
            screen = current
            input.bounds = current.bounds
            focus = nil
            cursor = nil
        }
        if changed || restart { startVideo() }
    }

    private func startVideo() {
        guard canCapture, let screen else { return }
        retry = 0
        tcpWake?.cancel()
        tcpDeadline = 0
        peer.discardVideo()
        peer.udp?.discard()
        peer.udp?.configure(config.bitrate, wantsAudio)
        tcp.limit = config.bitrate
        if !peer.fast { tune(tcp) }
        var limited = config
        limited.fps = min(config.fps, screen.fps)
        video.start(screen: screen, config: limited)
    }

    func handle(_ message: ClientMessage) {
        switch message {
        case .targets(let on):
            wantsTargets = on
            nextTargets = 0
            if !on { targets = nil }
        case .readText: readText()
        case .replaceText(let id, let text): replaceText(id, text)
        case .viewport(let v):
            if [v.rect.x, v.rect.y, v.rect.width, v.rect.height].allSatisfy({ abs($0) <= 100000 }),
                v.rect.width >= 1, v.rect.height >= 1, (1...16384).contains(v.pixelWidth),
                (1...16384).contains(v.pixelHeight)
            {
                video.viewport = v
            }
        case .input(let body): bundle(body, nil)
        case .audio(let on):
            tcp.audio = on
            if !peer.fast { tune(tcp) }
            peer.udp?.configure(config.bitrate, on)
            wantsAudio = on
            sound.set(on && canCapture, peer: peer, test: launch.test)
        case .listWindows:
            let windows = canCapture && canControl ? WindowTarget.list(test: launch.test).map { $0.info } : []
            peer.send(.windows(windows))
        case .windowPreview(let id, let icon): preview(id, icon: icon)
        case .source(let requested): select(requested)
        case .requestClipboard: transfers.request()
        case .transfer(let t): transfers.begin(t)
        case .transferReply(let id, let result): transfers.response(id, result)
        case .stream(let value):
            if config != value.bounded {
                let old = config
                config = value.bounded
                video.setLimit(config.bitrate)
                if old.fps != config.fps || old.maxWidth != config.maxWidth {
                    startVideo()
                } else {
                    tcp.limit = config.bitrate
                    peer.udp?.configure(config.bitrate, wantsAudio)
                    if !peer.fast { tune(tcp) }
                }
            }
        case .ack(let n):
            if !peer.fast {
                tcp.ack(n, now: now)
                tune(tcp)
                video.ack(n)
            }
        case .requestKeyframe:
            peer.discardVideo()
            if peer.fast {
                peer.udp?.discard()
                video.blocked = false
            }
            video.keyframe()
        case .ping(let id): peer.send(.pong(id))
        default:
            guard InputRules.valid(message) else {
                peer.owner?.drop(peer)
                return
            }
            if case .move(let dx, let dy) = message {
                moves.x += dx
                moves.y += dy
                cursor = nil
            }
            guard canControl else { return }
            #if DEBUG
                if launch.test {
                    simulate(message)
                    return
                }
            #endif
            input.send(message)
            if case .button(.left, let down, _) = message {
                lastClick = now
                nextRead = 0
                clicked = down ? nil : CGEvent(source: nil)?.location
            }
        }
    }

    private func tick() {
        if peer.fast && now - lastUDP >= 2 { route(false) }
        #if DEBUG
            if Video.log != nil, now >= nextNote {
                nextNote = now + 0.5
                video.note("fast \(peer.fast) udp \(now - lastUDP) \(noteRate?.summary ?? "")")
            }
        #endif
        findTargets()
        if canCapture, case .window(let id) = source, now >= checkWindow {
            checkWindow = now + 0.2
            if let window = WindowTarget.list(test: launch.test).first(where: {
                $0.info.id == id && $0.pid == windowPID
            }) {
                update(window.screen(test: launch.test), restart: false)
            } else {
                select(.display)
            }
        }
        if canCapture && !announcing {
            #if DEBUG
                if launch.test {
                    pointer(simulatedPoint, .arrow)
                    return
                }
            #endif
            if let p = CGEvent(source: nil)?.location { pointer(p, NSCursor.currentSystem ?? .arrow) }
        }
        guard !announcing, canControl, !launch.test, !reading, now >= nextRead,
            let pid = NSWorkspace.shared.frontmostApplication?.processIdentifier
        else { return }
        reading = true
        let start = now
        nextRead = start + (start - lastClick <= 1 ? 0.05 : 0.5)
        Task { [weak self, reader] in
            let result = await reader.read(pid: pid)
            guard let self else { return }
            reading = false
            guard !announcing, canControl, start >= lastClick, let (state, changed) = result else { return }
            // すでにフォーカスのある入力欄を押し直したときも知らせる
            let again =
                start - lastClick >= 0.1 && start - lastClick <= 1 && state.editable
                && clicked.map { p in
                    state.rect.map { CGRect(x: $0.x, y: $0.y, width: $0.width, height: $0.height).contains(p) } ?? false
                } == true
            guard state != focus || changed || again else { return }
            clicked = nil
            if changed { forgetText() }
            focus = state
            var local = state
            local.rect?.x -= Double(screen?.bounds.minX ?? 0)
            local.rect?.y -= Double(screen?.bounds.minY ?? 0)
            peer.send(local.message(click: start - lastClick <= 1))
        }
    }

    private func pointer(_ global: CGPoint, _ shape: NSCursor) {
        let p = CGPoint(x: global.x - (screen?.bounds.minX ?? 0), y: global.y - (screen?.bounds.minY ?? 0))
        if p != cursor { report(global) }
        // 形の比較は重いので、位置より間を空ける
        ticks += 1
        guard image == nil || ticks % 6 == 0 else { return }
        guard let tiff = shape.image.tiffRepresentation else {
            if shape !== NSCursor.arrow { pointer(global, .arrow) }
            return
        }
        guard image != tiff || hot != shape.hotSpot else { return }
        guard let png = NSBitmapImageRep(data: tiff)?.representation(using: .png, properties: [:]) else { return }
        image = tiff
        hot = shape.hotSpot
        let size = shape.image.size
        peer.send(
            .cursorImage(
                png: png, width: size.width, height: size.height,
                hotX: shape.hotSpot.x, hotY: shape.hotSpot.y))
    }

    #if DEBUG
        private func simulate(_ message: ClientMessage) {
            if var line = try? JSONEncoder().encode(message) {
                line.append(10)
                try? launch.log?.write(contentsOf: line)
            }
            let p = simulatedPoint
            let target: CGPoint
            switch message {
            case .move(let dx, let dy): target = CGPoint(x: p.x + dx, y: p.y + dy)
            case .moveTo(let x, let y):
                target = CGPoint(x: x + (screen?.bounds.minX ?? 0), y: y + (screen?.bounds.minY ?? 0))
            case .button(.left, false, _):
                peer.send(FocusState(editable: p.y < 540).message(click: true))
                return
            default: return
            }
            if let screen { simulatedPoint = InputRules.constrain(target, screens: [screen.bounds]) }
        }
    #endif
}
