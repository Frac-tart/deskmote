import CoreImage
import CoreText
import ScreenCaptureKit
import VideoToolbox

@MainActor
struct Screen: Equatable {
    let id: CGDirectDisplayID
    let bounds: CGRect
    let pixels: Int
    var fps = 60
    var windowID: UInt32?

    static func rate(_ id: UInt32) -> Int {
        let rate = CGDisplayCopyDisplayMode(id)?.refreshRate ?? 0
        if rate > 0 { return min(120, max(1, Int(rate.rounded()))) }
        let screen = NSScreen.screens.first { $0.deviceDescription[.init("NSScreenNumber")] as? UInt32 == id }
        return min(120, max(1, screen?.maximumFramesPerSecond ?? 60))
    }

    static func current(test: Bool) -> Screen {
        #if DEBUG
            if test {
                return Screen(id: 0, bounds: CGRect(x: 0, y: 0, width: 1920, height: 1080), pixels: 1920, fps: 120)
            }
        #endif
        return display(CGMainDisplayID())
    }

    static func display(_ id: UInt32) -> Screen {
        return Screen(
            id: id, bounds: CGDisplayBounds(id),
            pixels: CGDisplayCopyDisplayMode(id)?.pixelWidth ?? CGDisplayPixelsWide(id), fps: rate(id))
    }
}

@MainActor
final class Video: NSObject, @preconcurrency SCStreamOutput, SCStreamDelegate {
    var output: (VideoPacket, Bool) -> Void = { _, _ in }
    var viewport: ViewportRequest? {
        didSet {
            if viewport != oldValue {
                window.update()
                pump()
            }
        }
    }
    var blocked = false
    private var config = StreamConfig.standard
    private var bounds = CGRect.zero
    private var size = CGSize.zero
    private let context = CIContext(options: [.cacheIntermediates: false])
    private var budget = 2_500_000, applied = 0, level = 0
    private var spare: Double?
    private var ltr = false, hard = true
    private var tokens: [UInt32: Int64] = [:], confirmed: [Int64] = []
    private var finishTask: Task<Void, Never>?
    private var lastImage = 0.0
    private var epoch = 0
    /// 1枚の量は、量子化の下限（floor）で抑える。平均の通信量の指定だけでは、画面が変わった1枚が数百KBになる
    private var floor = 46.0, appliedFloor = 0
    func tune(_ value: Int) { budget = min(config.bitrate, value) }
    func setLimit(_ bitrate: Int) {
        config.bitrate = bitrate
        budget = min(budget, bitrate)
    }
    func resume() {
        blocked = false
        pump()
    }
    private func layout(_ image: CVPixelBuffer) -> (CGRect, Int, Int) {
        var rect = bounds
        var scale = Double(CVPixelBufferGetWidth(image)) / bounds.width
        if let v = viewport {
            let r = CGRect(x: v.rect.x, y: v.rect.y, width: v.rect.width, height: v.rect.height)
            let visible = r.intersection(bounds)
            if visible.width >= 1 && visible.height >= 1 {
                rect = r.insetBy(dx: -r.width * 0.15, dy: -r.height * 0.15).intersection(bounds)
                scale = min(scale, Double(v.pixelWidth) / r.width, Double(v.pixelHeight) / r.height)
            }
        }
        // 表示される大きさそのものも候補にする。段階だけで選ぶと、幅 1206 の iPhone に 960 で送ってぼやける。
        // 範囲を動かすたびに作り直さないよう、64 の倍数に切り上げる
        let cap = min(Double(config.maxWidth), (max(rect.width, rect.height) * scale / 64).rounded(.up) * 64)
        func best(_ allowed: (Double) -> Bool) -> Int {
            ([640, 960, 1280, 1600, 1920, 2560].filter { Double($0) < cap } + [Int(cap)]).last {
                Double($0) <= cap && allowed(Double($0 * $0)) && ($0 < tooFine.level || Double(budget) > tooFine.budget * 1.5)
            } ?? 640
        }
        let moving = best { $0 * 1.3 <= Double(budget) }
        if level == 0 {
            level = moving
        } else if Double(level) > cap {
            level = min(level, best { _ in true })
        } else if (coarse >= 4 && moving < level) || (coarse >= 100 && level > 640) {
            // 最も粗くしても間に合わない。回線が速くなるまで、この細かさは試さない
            if coarse >= 100 { tooFine = (level, Double(budget)) }
            level = coarse >= 100 ? min(moving, best { $0 < Double(level * level) * 0.6 }) : min(level, moving)
            coarse = 0
        } else if HostClock.now - lastImage > 0.3 {
            // 止まった画面は、1.2秒で送り切れるところまで細かくする（文字の画面で1画素 0.04 バイト）
            level = max(level, best { $0 * 0.04 <= Double(budget) / 8 * 1.2 })
        } else if moving <= level {
            spare = nil
        } else if let since = spare {
            // 余裕が大きいときは早く細かくする
            if HostClock.now - since >= (Double(moving * moving) * 2.6 <= Double(budget) ? 1 : 5) {
                level = moving
                spare = nil
            }
        } else {
            spare = HostClock.now
        }
        let ratio = min(Double(level), cap) / max(rect.width, rect.height)
        return (rect, max(2, Int(rect.width * ratio) / 2 * 2), max(2, Int(rect.height * ratio) / 2 * 2))
    }

    private func resize(_ image: CVPixelBuffer, _ rect: CGRect, _ w: Int, _ h: Int) -> CVPixelBuffer? {
        if rect == bounds && CVPixelBufferGetWidth(image) == w && CVPixelBufferGetHeight(image) == h { return image }
        var buffer: CVPixelBuffer?
        let attributes = [kCVPixelBufferIOSurfacePropertiesKey: [:] as NSDictionary] as CFDictionary
        guard CVPixelBufferCreate(nil, w, h, kCVPixelFormatType_32BGRA, attributes, &buffer) == 0, let buffer else {
            return nil
        }
        let source = CIImage(cvPixelBuffer: image)
        let crop = CGRect(x: rect.minX, y: bounds.height - rect.maxY, width: rect.width, height: rect.height)
            .applying(.init(scaleX: source.extent.width / bounds.width, y: source.extent.height / bounds.height))
        let scaled = source.cropped(to: crop).transformed(by: .init(translationX: -crop.minX, y: -crop.minY))
            .transformed(by: .init(scaleX: Double(w) / crop.width, y: Double(h) / crop.height))
        context.render(scaled, to: buffer)
        return buffer
    }
    var failed: () -> Void = {}
    #if DEBUG
        func note(_ extra: String) {
            let text = "state \(Int(HostClock.now * 1e6)) blocked \(blocked) encoding \(window.encoding ?? 0) pending \(window.pending) sent \(window.count) level \(level) floor \(floor) \(extra)\n"
            try? Self.log?.write(contentsOf: Data(text.utf8))
        }
    #endif
    /// 画質を上げたいのに通信量が足りないか
    private(set) var hungry = false
    private var average = 0.0
    private var coarse = 0  // 粗い画質のまま続いた枚数。最も粗くても上限を超えたら 100 以上
    private var tooFine = (level: Int.max, budget: 0.0)
    private var stream: SCStream?
    private var encoder: VTCompressionSession?
    private var latest: CVPixelBuffer?
    private var window = FrameWindow()
    private var force = true
    private var generation = 0
    private var task: Task<Void, Never>?

    func stop() {
        finishTask?.cancel()
        finishTask = nil
        blocked = false
        size = .zero
        generation += 1
        task?.cancel()
        task = nil
        stream?.stopCapture(completionHandler: nil)
        stream = nil
        if let encoder { VTCompressionSessionInvalidate(encoder) }
        encoder = nil
        latest = nil
        if let seq = window.encoding { window.finish(seq, success: false) }
    }

    func start(screen: Screen, config: StreamConfig) {
        stop()
        let token = generation
        self.config = config
        bounds = CGRect(origin: .zero, size: screen.bounds.size)
        window.fps = config.fps
        window.restart()
        let width = max(2, screen.pixels / 2 * 2)
        let height = max(2, Int(Double(width) * screen.bounds.height / max(1, screen.bounds.width)) / 2 * 2)
        force = true
        task = Task {
            do {

                #if DEBUG
                    if screen.id == 0 {
                        while !Task.isCancelled {
                            // 本物の取り込みと同じく、画面が変わらない間は渡さない
                            let rest = Self.busyPause && latest != nil
                                && ProcessInfo.processInfo.systemUptime.truncatingRemainder(dividingBy: 6) > 3.1
                            if !rest, let image = Self.pattern(width, height) { receive(image) }
                            try await Task.sleep(for: .seconds(1.0 / Double(config.fps)))
                        }
                        return
                    }
                #endif
                let content = try await SCShareableContent.excludingDesktopWindows(false, onScreenWindowsOnly: true)
                try Task.checkCancellation()
                guard let display = content.displays.first(where: { $0.displayID == screen.id }) else {
                    throw CocoaError(.fileNoSuchFile)
                }
                let options = SCStreamConfiguration()
                options.width = width
                options.height = height
                options.showsCursor = false
                options.minimumFrameInterval = CMTime(value: 1, timescale: Int32(config.fps))
                options.pixelFormat = kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange
                options.queueDepth = 5
                let filter: SCContentFilter
                if let id = screen.windowID {
                    guard let selected = content.windows.first(where: { $0.windowID == id }) else {
                        throw CocoaError(.fileNoSuchFile)
                    }
                    let bounds = CGDisplayBounds(screen.id)
                    if bounds.contains(screen.bounds) {
                        filter = SCContentFilter(display: display, including: [selected])
                        options.includeChildWindows = true
                        options.sourceRect = screen.bounds.offsetBy(dx: -bounds.minX, dy: -bounds.minY)
                    } else {
                        filter = SCContentFilter(desktopIndependentWindow: selected)
                    }
                } else {
                    filter = SCContentFilter(display: display, excludingWindows: [])
                }
                let capture = SCStream(filter: filter, configuration: options, delegate: self)
                try capture.addStreamOutput(self, type: .screen, sampleHandlerQueue: .main)
                stream = capture
                try await capture.startCapture()
                if Task.isCancelled { try? await capture.stopCapture() }
            } catch {
                if generation == token { failed() }
            }
        }
    }

    nonisolated func stream(_ stream: SCStream, didStopWithError error: Error) {
        let id = ObjectIdentifier(stream)
        Task { @MainActor in if self.stream.map(ObjectIdentifier.init) == id { self.failed() } }
    }

    func stream(
        _ stream: SCStream, didOutputSampleBuffer sample: CMSampleBuffer,
        of type: SCStreamOutputType
    ) {
        guard self.stream === stream, sample.isValid,
            let info =
                (CMSampleBufferGetSampleAttachmentsArray(sample, createIfNecessary: false)
                as? [[SCStreamFrameInfo: Any]])?.first,
            info[.status] as? Int == SCFrameStatus.complete.rawValue,
            let image = sample.imageBuffer
        else { return }
        receive(image)
    }

    private func prepare(_ width: Int, _ height: Int, _ config: StreamConfig) throws {
        let spec = [kVTVideoEncoderSpecification_EnableLowLatencyRateControl: true] as CFDictionary
        for option in [spec, nil] {
            if VTCompressionSessionCreate(
                allocator: nil, width: Int32(width), height: Int32(height),
                codecType: kCMVideoCodecType_HEVC, encoderSpecification: option,
                imageBufferAttributes: nil, compressedDataAllocator: nil, outputCallback: nil,
                refcon: nil, compressionSessionOut: &encoder) == noErr
            {
                break
            }
        }
        guard let encoder else { throw CocoaError(.coderInvalidValue) }
        let settings: [CFString: Any] = [
            kVTCompressionPropertyKey_RealTime: true,
            kVTCompressionPropertyKey_AllowFrameReordering: false,
            kVTCompressionPropertyKey_ExpectedFrameRate: config.fps,
            kVTCompressionPropertyKey_AverageBitRate: budget,
            kVTCompressionPropertyKey_MaxKeyFrameInterval: Int32.max,
        ]
        guard VTSessionSetProperties(encoder, propertyDictionary: settings as CFDictionary) == noErr else {
            throw CocoaError(.coderInvalidValue)
        }
        applied = budget
        appliedFloor = 0
        // 量に余裕があれば、作り直した直後から細かく送る。多すぎた1枚は送らずに粗くする
        let bits = Double(budget) * 0.12 / Double(width * height)
        floor = min(max(floor, 24), max(24, min(46, 46 - 6 * log2(max(1, bits / 0.15)))))
        tokens.removeAll()
        confirmed.removeAll()
        ltr = VTSessionSetProperty(encoder, key: kVTCompressionPropertyKey_EnableLTR, value: kCFBooleanTrue) == noErr
        VTSessionSetProperty(encoder, key: kVTCompressionPropertyKey_MaxFrameDelayCount, value: 1 as NSNumber)
        guard VTCompressionSessionPrepareToEncodeFrames(encoder) == noErr else {
            throw CocoaError(.coderInvalidValue)
        }
    }

    func ack(_ sequence: UInt32) {
        for n in tokens.keys.sorted() where n <= sequence {
            if let token = tokens[n] { confirmed.append(token) }
        }
        confirmed = Array(confirmed.suffix(4))
        tokens = tokens.filter { $0.key > sequence }
        window.ack(sequence)
        pump()
    }
    func keyframe(hard: Bool = true) {
        tokens.removeAll()
        epoch += 1
        force = true
        self.hard = hard
        window.restart()
        pump()
    }

    private func receive(_ image: CVPixelBuffer) {
        latest = image
        lastImage = HostClock.now
        finishTask?.cancel()
        finishTask = Task { [weak self] in
            for i in 0..<20 {
                try? await Task.sleep(for: .milliseconds(150))
                guard !Task.isCancelled, let self else { return }
                if HostClock.now - self.lastImage >= 0.14 && !self.blocked && (i < 6 || self.hungry) {
                    self.window.update()
                    self.pump()
                }
            }
            self?.finishTask = nil
        }
        window.update()
        pump()
    }

    private func pump() {
        guard !blocked, let latest, let seq = window.begin() else { return }
        let (rect, w, h) = layout(latest)
        let target = CGSize(width: w, height: h)
        if size != target {
            if let encoder { VTCompressionSessionInvalidate(encoder) }
            encoder = nil
            do { try prepare(w, h, config) } catch {
                failed()
                return
            }
            size = target
            force = true
            hard = true
        }
        guard let encoder else {
            failed()
            return
        }
        let targetRate = HostClock.now - lastImage > 0.14 ? min(config.bitrate, budget * 2) : budget
        if applied != targetRate {
            VTSessionSetProperty(encoder, key: kVTCompressionPropertyKey_AverageBitRate, value: targetRate as NSNumber)
            applied = targetRate
        }
        // 1枚を送るのにかける時間は 0.12 秒までにする
        // （速い回線で動いている間は 0.03 秒まで。余った速さは、画質だけでなく遅れを減らすことにも使う）
        let resting = HostClock.now - lastImage > 0.14
        let cap = max(3000, resting ? targetRate * 12 / 800 : max(min(targetRate * 12 / 800, 60_000), targetRate * 3 / 800))
        if appliedFloor != Int(floor) {
            VTSessionSetProperty(encoder, key: kVTCompressionPropertyKey_MinAllowedFrameQP, value: floor.rounded(.down) as NSNumber)
            appliedFloor = Int(floor)
        }
        #if DEBUG
            try? Self.log?.write(contentsOf: Data("\(seq) \(Int(HostClock.now * 1e6))\n".utf8))
        #endif
        let token = generation
        let refresh = force
        let wide = Double(CVPixelBufferGetWidth(latest))
        let revision = epoch
        var options: [CFString: Any] = [:]
        if ltr && !confirmed.isEmpty { options[kVTEncodeFrameOptionKey_AcknowledgedLTRTokens] = confirmed }
        if force {
            options[
                ltr && !hard && !confirmed.isEmpty
                    ? kVTEncodeFrameOptionKey_ForceLTRRefresh : kVTEncodeFrameOptionKey_ForceKeyFrame] = true
        }
        force = false
        guard let buffer = resize(latest, rect, w, h) else {
            failed()
            return
        }
        let status = VTCompressionSessionEncodeFrame(
            encoder, imageBuffer: buffer,
            presentationTimeStamp: CMClockGetTime(CMClockGetHostTimeClock()), duration: .invalid,
            frameProperties: options as CFDictionary, infoFlagsOut: nil
        ) { @Sendable [weak self] status, _, sample in
            let skipped = status == noErr && sample == nil
            let attachments = sample.flatMap {
                CMSampleBufferGetSampleAttachmentsArray($0, createIfNecessary: false) as? [[CFString: Any]]
            }
            let ackToken = (attachments?.first?[kVTSampleAttachmentKey_RequireLTRAcknowledgementToken] as? NSNumber)?
                .int64Value
            let packet = status == noErr ? sample.flatMap { Self.packet($0, seq) } : nil
            DispatchQueue.main.async {
                guard let self, self.generation == token else { return }
                if skipped || revision != self.epoch {
                    self.window.skip(seq)
                    if refresh { self.force = true }
                    self.pump()
                    return
                }
                if let bytes = packet?.data.count {
                    let still = HostClock.now - self.lastImage > 0.14
                    // 動きが続いて粗くなったときだけ下げる。文字入力のような小さな変化では細かいまま
                    if self.floor >= 50 && bytes * 2 > cap * 3 {
                        self.coarse += 100
                    } else {
                        self.coarse = !still && self.floor >= 42 && bytes * 3 > cap ? self.coarse + 1 : 0
                    }
                    let over = 6 * log2(Double(bytes) / Double(cap))
                    if over > 6 && self.floor < 51 {
                        // 送らずに捨て、粗くして作り直す。届いている画像だけを参照させる
                        self.floor = min(51, self.floor + over)
                        self.window.skip(seq)
                        self.window.update()
                        self.force = true
                        self.hard = self.hard && refresh
                        self.pump()
                        return
                    }
                    // 動きが続くときは、1秒の枚数を保てる量に収める
                    // 速い回線では、1枚を送る時間を 0.012 秒までに抑える
                    let bytesPerSecond = Double(targetRate) / 8
                    let share = min(50_000, max(min(bytesPerSecond / Double(min(30, self.config.fps)), 25_000), bytesPerSecond * 0.012))
                    self.average = 0.8 * self.average + 0.2 * Double(bytes)
                    if over > 0 {
                        self.floor = min(51, self.floor + over)
                    } else if self.average > share * 1.1 {
                        self.floor = min(51, self.floor + 1)
                    } else if over < -3 && self.average < share * 0.8 {
                        self.floor = max(16, self.floor - (still ? 6 : 2))
                    }
                }
                self.window.finish(seq, success: packet != nil)
                if let ackToken { self.tokens[seq] = ackToken }
                guard var packet else {
                    self.failed()
                    return
                }
                #if DEBUG
                    let kind = packet.keyframe ? "K" : refresh ? "R" : "-"
                    let note = "size \(seq) \(Int(HostClock.now * 1e6)) \(kind) \(w)x\(h) \(packet.data.count) \(targetRate)\n"
                    try? Self.log?.write(contentsOf: Data(note.utf8))
                #endif
                packet.rect = WireRect(x: rect.minX, y: rect.minY, width: rect.width, height: rect.height)
                self.hungry = self.floor > 28 || Double(w) < min(Double(self.config.maxWidth), wide) * 0.9
                self.output(packet, refresh || packet.keyframe)
                self.pump()
            }
        }
        if status != noErr {
            window.finish(seq, success: false)
            failed()
            return
        }
        // 次の画面を待つエンコーダでも、静止した最後の1枚を取り出す。
        DispatchQueue.main.asyncAfter(deadline: .now() + .milliseconds(80)) { [weak self] in
            guard let self, self.generation == token, self.window.encoding == seq,
                let current = self.encoder
            else { return }
            if VTCompressionSessionCompleteFrames(current, untilPresentationTimeStamp: .invalid) != noErr {
                self.failed()
            }
        }
    }

    nonisolated private static func packet(_ sample: CMSampleBuffer, _ sequence: UInt32) -> VideoPacket? {
        guard let block = sample.dataBuffer, let format = sample.formatDescription,
            block.dataLength > 0, block.dataLength < Wire.maxFrame
        else { return nil }
        let flags = CMSampleBufferGetSampleAttachmentsArray(sample, createIfNecessary: false) as? [[CFString: Any]]
        let sync = flags?.first?[kCMSampleAttachmentKey_NotSync] as? Bool != true
        var sets: [Data] = []
        if sync {
            for index in 0..<3 {
                var ptr: UnsafePointer<UInt8>?
                var size = 0
                guard
                    CMVideoFormatDescriptionGetHEVCParameterSetAtIndex(
                        format, parameterSetIndex: index,
                        parameterSetPointerOut: &ptr, parameterSetSizeOut: &size, parameterSetCountOut: nil,
                        nalUnitHeaderLengthOut: nil) == noErr, let ptr
                else { return nil }
                sets.append(Data(bytes: ptr, count: size))
            }
        }
        var data = Data(count: block.dataLength)
        let result = data.withUnsafeMutableBytes {
            CMBlockBufferCopyDataBytes(block, atOffset: 0, dataLength: $0.count, destination: $0.baseAddress!)
        }
        guard result == noErr else { return nil }
        return VideoPacket(sequence: sequence, keyframe: sync, parameterSets: sets, data: data)
    }

    #if DEBUG
        nonisolated(unsafe) static var busyPattern = false, busyPause = false
        nonisolated(unsafe) static var log: FileHandle?
        private static func pattern(_ w: Int, _ h: Int) -> CVPixelBuffer? {
            var buffer: CVPixelBuffer?
            let attributes = [kCVPixelBufferIOSurfacePropertiesKey: [:] as NSDictionary] as CFDictionary
            CVPixelBufferCreate(nil, w, h, kCVPixelFormatType_32BGRA, attributes, &buffer)
            guard let buffer else { return nil }
            CVPixelBufferLockBaseAddress(buffer, [])
            defer { CVPixelBufferUnlockBaseAddress(buffer, []) }
            guard
                let c = CGContext(
                    data: CVPixelBufferGetBaseAddress(buffer), width: w, height: h,
                    bitsPerComponent: 8, bytesPerRow: CVPixelBufferGetBytesPerRow(buffer),
                    space: CGColorSpaceCreateDeviceRGB(),
                    bitmapInfo: CGBitmapInfo.byteOrder32Little.rawValue | CGImageAlphaInfo.premultipliedFirst.rawValue)
            else { return nil }
            c.scaleBy(x: Double(w) / 1920, y: Double(h) / 1080)
            c.setFillColor(red: 0.02, green: 0.1, blue: 0.2, alpha: 1)
            c.fill(CGRect(x: 0, y: 0, width: 1920, height: 1080))
            c.setFillColor(gray: 0.4, alpha: 1)
            for i in stride(from: 0, to: 1920, by: 60) {
                c.fill(CGRect(x: i, y: 0, width: 1, height: 1080))
                c.fill(CGRect(x: 0, y: i, width: 1920, height: 1))
            }
            c.setFillColor(gray: 1, alpha: 1)
            c.fill(
                CGRect(
                    x: (ProcessInfo.processInfo.systemUptime * 240).truncatingRemainder(dividingBy: 1920),
                    y: 100, width: 30, height: 30))
            if busyPattern {  // 文字の多い画面を流し続ける（ページを送っているときの量に近い）
                let font = CTFontCreateWithName("Menlo" as CFString, 15, nil)
                // busyPause は 3秒流して3秒止める。止まったあとの文字の読みやすさを見る
                let time = ProcessInfo.processInfo.systemUptime
                let offset = (busyPause ? Foundation.floor(time / 6) * 3 + min(3, time.truncatingRemainder(dividingBy: 6)) : time) * 300
                for row in 0..<54 {
                    let n = Int(offset / 20) + row
                    var g = UInt64(n) &* 0x9E37_79B9_7F4A_7C15
                    let text = String(
                        (0..<200).map { _ in
                            g ^= g << 13
                            g ^= g >> 7
                            g ^= g << 17
                            return Character(UnicodeScalar(UInt8(33 + g % 90)))
                        })
                    c.textPosition = CGPoint(
                        x: 10, y: 1080 - Double(row) * 20 + offset.truncatingRemainder(dividingBy: 20))
                    CTLineDraw(
                        CTLineCreateWithAttributedString(
                            NSAttributedString(
                                string: text,
                                attributes: [
                                    .init(kCTFontAttributeName as String): font,
                                    .init(kCTForegroundColorFromContextAttributeName as String): true,
                                ])), c)
                }
            }
            c.textPosition = CGPoint(x: 200, y: 600)
            let label = NSAttributedString(
                string: Date().formatted(date: .omitted, time: .standard),
                attributes: [
                    .init(kCTFontAttributeName as String): CTFontCreateWithName("Menlo" as CFString, 120, nil),
                    .init(kCTForegroundColorFromContextAttributeName as String): true,
                ])
            CTLineDraw(CTLineCreateWithAttributedString(label), c)
            return buffer
        }
    #endif
}
