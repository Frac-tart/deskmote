import AppKit
import ScreenCaptureKit
import UniformTypeIdentifiers

/// ウィンドウの一覧に出す、縮小した画面とアプリのアイコン。頼まれたときに1枚ずつ撮る。
@MainActor
final class Previews {
    private var content: SCShareableContent?
    private var taken = -Double.infinity

    /// 長い辺を 480 ピクセルまでに縮めた HEIC。撮れなければ nil
    func window(_ id: UInt32) async -> Data? {
        guard let window = try? await shareable().windows.first(where: { $0.windowID == id }) else { return nil }
        return await capture(SCContentFilter(desktopIndependentWindow: window), window.frame.size)
    }

    func display(_ id: UInt32) async -> Data? {
        guard let display = try? await shareable().displays.first(where: { $0.displayID == id }) else { return nil }
        return await capture(SCContentFilter(display: display, excludingWindows: []), display.frame.size)
    }

    static func icon(_ pid: pid_t) -> Data? {
        guard let image = NSRunningApplication(processIdentifier: pid)?.icon else { return nil }
        return png(image)
    }

    static func png(_ image: NSImage) -> Data? {
        var rect = CGRect(x: 0, y: 0, width: 72, height: 72)
        guard let source = image.cgImage(forProposedRect: &rect, context: nil, hints: nil),
              let context = CGContext(data: nil, width: 72, height: 72, bitsPerComponent: 8, bytesPerRow: 0,
                                      space: CGColorSpace(name: CGColorSpace.sRGB)!,
                                      bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue) else { return nil }
        context.interpolationQuality = .high
        context.draw(source, in: CGRect(x: 0, y: 0, width: 72, height: 72))
        return context.makeImage().flatMap { encode($0, .png) }
    }

    nonisolated static func encode(_ image: CGImage, _ type: UTType) -> Data? {
        let data = NSMutableData()
        guard let out = CGImageDestinationCreateWithData(data, type.identifier as CFString, 1, nil) else { return nil }
        CGImageDestinationAddImage(out, image, [kCGImageDestinationLossyCompressionQuality: 0.5] as CFDictionary)
        return CGImageDestinationFinalize(out) ? data as Data : nil
    }

    private func shareable() async throws -> SCShareableContent {
        let now = ProcessInfo.processInfo.systemUptime
        if let content, now - taken < 3 { return content }
        let fresh = try await SCShareableContent.excludingDesktopWindows(false, onScreenWindowsOnly: true)
        content = fresh
        taken = now
        return fresh
    }

    private func capture(_ filter: SCContentFilter, _ size: CGSize) async -> Data? {
        guard size.width > 0, size.height > 0 else { return nil }
        let scale = min(1, 480 / max(size.width, size.height))
        let options = SCStreamConfiguration()
        options.width = max(1, Int(size.width * scale))
        options.height = max(1, Int(size.height * scale))
        options.showsCursor = false
        options.ignoreShadowsSingleWindow = true
        guard let image = try? await SCScreenshotManager.captureImage(contentFilter: filter, configuration: options) else { return nil }
        return await Task.detached { Self.encode(image, .heic) }.value
    }
}
