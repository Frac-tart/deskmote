import AppKit
import ScreenCaptureKit

@_silgen_name("DMAvailable") private func available() -> Int32
@_silgen_name("DMCreate") private func createDisplay(_ w: UInt32, _ h: UInt32, _ scale: UInt32) -> UInt32
@_silgen_name("DMRemove") private func removeDisplay()

@MainActor
final class VirtualScreen {
    var supported: Bool { available() != 0 }
    private var expiry: Task<Void, Never>?
    private var saved: StreamSource?
    private var id: UInt32 = 0

    static func valid(_ w: Int, _ h: Int, _ scale: Int) -> Bool {
        (320...3840).contains(w) && (320...3840).contains(h) && (1...2).contains(scale) && w * scale <= 4096
    }

    /// 作って、画面として使えるようになるまで待つ。2秒で使えなければ nil
    func make(_ source: StreamSource, test: Bool) async -> Screen? {
        guard case .virtualDisplay(let w, let h, let scale) = source, Self.valid(w, h, scale) else { return nil }
        if test { return Screen(id: 0, bounds: CGRect(x: 1920, y: 0, width: w, height: h), pixels: w * scale, fps: 120) }
        expiry?.cancel()
        if saved != source || CGDisplayIsOnline(id) != 1 {
            remove()
            let made = createDisplay(UInt32(w), UInt32(h), UInt32(scale))
            guard made != 0 else { return nil }
            id = made
            saved = source
            var ready = false
            for _ in 0..<40 {
                try? await Task.sleep(for: .milliseconds(50))
                guard id == made else { return nil }  // 待つ間に別のものが選ばれた
                if CGDisplayIsOnline(made) == 1, CGDisplayCopyDisplayMode(made) != nil,
                    let content = try? await SCShareableContent.excludingDesktopWindows(false, onScreenWindowsOnly: true),
                    content.displays.contains(where: { $0.displayID == made })
                {
                    ready = true
                    break
                }
            }
            guard id == made else { return nil }
            guard ready, CGDisplayIsMain(made) == 0, CGDisplayIsInMirrorSet(made) == 0 else {
                remove()
                return nil
            }
        }
        return Screen.display(id)
    }

    func disconnected() {
        guard saved != nil else { return }
        expiry?.cancel()
        expiry = Task { [weak self] in
            try? await Task.sleep(for: .seconds(60))
            if !Task.isCancelled { self?.remove() }
        }
    }

    func remove() {
        expiry?.cancel()
        expiry = nil
        if saved != nil { removeDisplay() }
        saved = nil
        id = 0
    }
}

struct WindowTarget {
    let info: WindowInfo
    let pid: pid_t
    let bounds: CGRect

    @MainActor static func list(test: Bool) -> [WindowTarget] {
        if test {
            return [1, 2].map { i in
                let rect = CGRect(x: 100 * i, y: 50 * i, width: 800 + i * 100, height: 600)
                return WindowTarget(info: WindowInfo(id: UInt32(i), app: "Test", title: "窓 \(i)",
                    width: rect.width, height: rect.height), pid: 0, bounds: rect)
            }
        }
        guard let rows = CGWindowListCopyWindowInfo([.optionOnScreenOnly, .excludeDesktopElements], kCGNullWindowID)
                as? [[String: Any]] else { return [] }
        var result: [WindowTarget] = []
        for row in rows {
            guard let pid = row[kCGWindowOwnerPID as String] as? pid_t, pid != getpid(),
                  row[kCGWindowLayer as String] as? Int == 0,
                  let id = row[kCGWindowNumber as String] as? UInt32,
                  let app = NSRunningApplication(processIdentifier: pid), app.activationPolicy == .regular,
                  let dict = row[kCGWindowBounds as String] as? NSDictionary,
                  let rect = CGRect(dictionaryRepresentation: dict), rect.width > 1, rect.height > 1,
                  (row[kCGWindowAlpha as String] as? Double ?? 1) > 0 else { continue }
            let title = row[kCGWindowName as String] as? String ?? ""
            let info = WindowInfo(id: id, app: app.localizedName ?? "", title: String(title.prefix(200)),
                                  width: rect.width, height: rect.height)
            result.append(WindowTarget(info: info, pid: pid, bounds: rect))
            if result.count == 100 { break }
        }
        return result
    }

    @MainActor func raise() {
        guard pid != 0 else { return }
        NSRunningApplication(processIdentifier: pid)?.activate()
        let app = AXUIElementCreateApplication(pid)
        AXUIElementSetMessagingTimeout(app, 0.15)
        var raw: CFTypeRef?
        guard AXUIElementCopyAttributeValue(app, kAXWindowsAttribute as CFString, &raw) == .success,
              let windows = raw as? [AXUIElement] else { return }
        for window in windows {
            var p = CGPoint.zero, s = CGSize.zero
            guard AXUIElementCopyAttributeValue(window, kAXPositionAttribute as CFString, &raw) == .success,
                  let pos = raw, CFGetTypeID(pos) == AXValueGetTypeID(),
                  AXValueGetValue(pos as! AXValue, .cgPoint, &p),
                  AXUIElementCopyAttributeValue(window, kAXSizeAttribute as CFString, &raw) == .success,
                  let size = raw, CFGetTypeID(size) == AXValueGetTypeID(),
                  AXValueGetValue(size as! AXValue, .cgSize, &s), CGRect(origin: p, size: s) == bounds else { continue }
            AXUIElementPerformAction(window, kAXRaiseAction as CFString)
            break
        }
    }

    @MainActor func screen(test: Bool) -> Screen {
        if test { return Screen(id: 0, bounds: bounds, pixels: Int(bounds.width), fps: 120, windowID: info.id) }
        let ids = NSScreen.screens.compactMap { $0.deviceDescription[.init("NSScreenNumber")] as? UInt32 }
        let id = ids.first { CGDisplayBounds($0).contains(bounds) } ?? CGMainDisplayID()
        let display = Screen.display(id)
        return Screen(id: id, bounds: bounds, pixels: Int(bounds.width * Double(display.pixels) / max(display.bounds.width, 1)),
                      fps: display.fps, windowID: info.id)
    }
}
