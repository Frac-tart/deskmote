import AudioToolbox
import ScreenCaptureKit

// 直列の音声キューで PCM を 1024 サンプルずつ AAC-LC に変換する。
final class AACEncoder {
    static let supported: Bool = {
        var size: UInt32 = 0
        guard AudioFormatGetPropertyInfo(kAudioFormatProperty_EncodeFormatIDs, 0, nil, &size) == noErr,
              size > 0, size % 4 == 0 else { return false }
        var formats = [UInt32](repeating: 0, count: Int(size) / 4)
        return AudioFormatGetProperty(kAudioFormatProperty_EncodeFormatIDs, 0, nil, &size, &formats) == noErr
            && formats.contains(kAudioFormatMPEG4AAC)
    }()

    private var converter: AudioConverterRef?
    private var samples: [Float] = []
    private var sequence: UInt32 = 0

    init?() {
        var source = AudioStreamBasicDescription(mSampleRate: 48000, mFormatID: kAudioFormatLinearPCM,
            mFormatFlags: kAudioFormatFlagsNativeFloatPacked, mBytesPerPacket: 8, mFramesPerPacket: 1,
            mBytesPerFrame: 8, mChannelsPerFrame: 2, mBitsPerChannel: 32, mReserved: 0)
        // MPEG-4 Audio Object Type 2 は AAC-LC。
        var target = AudioStreamBasicDescription(mSampleRate: 48000, mFormatID: kAudioFormatMPEG4AAC,
            mFormatFlags: 2, mBytesPerPacket: 0, mFramesPerPacket: 1024,
            mBytesPerFrame: 0, mChannelsPerFrame: 2, mBitsPerChannel: 0, mReserved: 0)
        guard AudioConverterNew(&source, &target, &converter) == noErr, let converter else { return nil }
        var rate: UInt32 = 128000
        guard AudioConverterSetProperty(converter, kAudioConverterEncodeBitRate, 4, &rate) == noErr else { return nil }
    }

    deinit { if let converter { AudioConverterDispose(converter) } }

    private struct Input {
        var data: UnsafeMutableRawPointer
        var left: UInt32 = 1024
    }

    func bitrate(_ value: Int) {
        guard let converter else { return }
        var rate = UInt32(value)
        AudioConverterSetProperty(converter, kAudioConverterEncodeBitRate, 4, &rate)
    }

    func append(_ pcm: [Float], output: (AudioPacket) -> Void) {
        guard let converter else { return }
        samples.append(contentsOf: pcm)
        while samples.count >= 2048 {
            var encoded = Data(count: 8192)
            var packets: UInt32 = 1
            var description = AudioStreamPacketDescription()
            let status = samples.withUnsafeMutableBytes { raw in
                var input = Input(data: raw.baseAddress!)
                return encoded.withUnsafeMutableBytes { out in
                    var list = AudioBufferList(mNumberBuffers: 1, mBuffers: AudioBuffer(mNumberChannels: 2,
                        mDataByteSize: UInt32(out.count), mData: out.baseAddress))
                    return AudioConverterFillComplexBuffer(converter, { _, count, buffers, _, context in
                        let src = context!.assumingMemoryBound(to: Input.self)
                        let n = min(count.pointee, src.pointee.left)
                        count.pointee = n
                        guard n > 0 else { return -1 } // 次の PCM を待つ
                        buffers.pointee.mNumberBuffers = 1
                        buffers.pointee.mBuffers = AudioBuffer(mNumberChannels: 2, mDataByteSize: 8 * n,
                                                              mData: src.pointee.data)
                        src.pointee.data += Int(8 * n)
                        src.pointee.left -= n
                        return noErr
                    }, &input, &packets, &list, &description)
                }
            }
            samples.removeFirst(2048)
            if status == noErr, packets == 1, description.mDataByteSize > 0 {
                output(AudioPacket(sequence: sequence, data: encoded.prefix(Int(description.mDataByteSize))))
                sequence &+= 1
            }
        }
    }
}

final class AudioOutput: NSObject, SCStreamOutput, @unchecked Sendable {
    let queue = DispatchQueue(label: "Deskmote.audio", qos: .userInitiated)
    private lazy var encoder = AACEncoder()
    func bitrate(_ value: Int) { queue.async { self.encoder?.bitrate(value) } }
    private var position = 0
    private let deliver: @Sendable (AudioPacket) -> Void
    init(deliver: @escaping @Sendable (AudioPacket) -> Void) { self.deliver = deliver }

    #if DEBUG
    func tone() {
        var data = [Float]()
        for _ in 0..<1024 {
            let value = Float(sin(2 * .pi * 440 * Double(position) / 48000)) * 0.1
            data.append(value)
            data.append(value)
            position = (position + 1) % 48000
        }
        encoder?.append(data, output: deliver)
    }
    #endif

    func stream(_ stream: SCStream, didOutputSampleBuffer sample: CMSampleBuffer, of type: SCStreamOutputType) {
        guard type == .audio, sample.isValid,
              let format = sample.formatDescription?.audioStreamBasicDescription,
              format.mSampleRate == 48000, format.mChannelsPerFrame == 2,
              format.mBitsPerChannel == 32, format.mFormatFlags & kAudioFormatFlagIsFloat != 0 else { return }
        try? sample.withAudioBufferList { list, _ in
            guard !list.isEmpty, let first = list[0].mData else { return }
            let n = sample.numSamples
            let left = first.assumingMemoryBound(to: Float.self)
            if list.count == 1, list[0].mDataByteSize >= n * 8 {
                encoder?.append(Array(UnsafeBufferPointer(start: left, count: n * 2)), output: deliver)
            } else if list.count == 2, list.allSatisfy({ $0.mDataByteSize >= n * 4 }), let second = list[1].mData {
                let right = second.assumingMemoryBound(to: Float.self)
                var pcm = [Float](repeating: 0, count: n * 2)
                for i in 0..<n { pcm[2*i] = left[i]; pcm[2*i+1] = right[i] }
                encoder?.append(pcm, output: deliver)
            }
        }
    }
}

@MainActor
final class AudioCapture {
    private var output: AudioOutput?
    private var capture: SCStream?
    private var task: Task<Void, Never>?
    private var tone: DispatchSourceTimer?
    private var generation = 0

    func bitrate(_ value: Int) { output?.bitrate(value) }
    func set(_ enabled: Bool, peer: Peer, test: Bool) {
        guard AACEncoder.supported, enabled != (task != nil || tone != nil) else { return }
        generation += 1
        task?.cancel()
        task = nil
        tone?.cancel()
        tone = nil
        capture?.stopCapture(completionHandler: nil)
        capture = nil
        output = nil
        peer.discardAudio()
        guard enabled else { return }
        let token = generation
        let sink = AudioOutput { [weak self, weak peer] packet in
            let created = HostClock.now
            DispatchQueue.main.async {
                guard HostClock.now - created <= 0.2, self?.generation == token else { return }
                peer?.sendAudio(packet)
            }
        }
        output = sink
        sink.bitrate(peer.audioRate)
        #if DEBUG
        if test {
            let timer = DispatchSource.makeTimerSource(queue: sink.queue)
            timer.schedule(deadline: .now(), repeating: 1024.0 / 48000)
            timer.setEventHandler { @Sendable in sink.tone() }
            tone = timer
            timer.resume()
            return
        }
        #endif
        task = Task {
            do {
                let content = try await SCShareableContent.excludingDesktopWindows(true, onScreenWindowsOnly: true)
                guard !Task.isCancelled, let display = content.displays.first else { return }
                let options = SCStreamConfiguration()
                options.capturesAudio = true
                options.excludesCurrentProcessAudio = true
                options.sampleRate = 48000
                options.channelCount = 2
                options.width = 2
                options.height = 2
                options.minimumFrameInterval = CMTime(value: 1, timescale: 1)
                let filter = SCContentFilter(display: display, excludingWindows: [])
                let stream = SCStream(filter: filter, configuration: options, delegate: nil)
                try stream.addStreamOutput(sink, type: .audio, sampleHandlerQueue: sink.queue)
                capture = stream
                try await stream.startCapture()
                if Task.isCancelled { try? await stream.stopCapture() }
            } catch {
                if generation == token { set(false, peer: peer, test: test) }
            }
        }
    }
}
