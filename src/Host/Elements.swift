import AppKit
import ApplicationServices
import Synchronization

enum ElementGeometry {
    static func usable(_ rect: CGRect, in area: CGRect) -> Bool {
        [rect.minX, rect.minY, rect.width, rect.height, rect.maxX, rect.maxY].allSatisfy(\.isFinite)
            && rect.width >= 4 && rect.height >= 4
            && rect.width * rect.height <= 0.6 * area.width * area.height
            && rect.intersection(area).width >= 4 && rect.intersection(area).height >= 4
    }

    static func targets(_ frames: [CGRect], in area: CGRect) -> [CGRect] {
        func size(_ rect: CGRect) -> CGFloat { rect.width * rect.height }
        func distance(_ rect: CGRect) -> CGFloat {
            hypot(rect.midX - area.midX, rect.midY - area.midY)
        }
        func rounded(_ number: CGFloat) -> CGFloat { (number * 10).rounded() / 10 }

        let unique = Set(frames.filter { usable($0, in: area) }.map { frame in
            CGRect(x: rounded(frame.minX), y: rounded(frame.minY),
                   width: rounded(frame.width), height: rounded(frame.height))
        })
        let ordered = unique.map {
            (frame: $0, size: size($0), order: [distance($0), size($0), $0.minX, $0.minY, $0.width, $0.height])
        }.sorted { $0.order.lexicographicallyPrecedes($1.order) }
        guard let smallest = ordered.map(\.size).min() else { return [] }

        let distinct = ordered.lazy.filter { outer in
            outer.size == smallest || !ordered.contains { inner in
                inner.size < outer.size && outer.frame.contains(inner.frame)
            }
        }
        return distinct.prefix(300).map(\.frame)
    }
}

actor ElementReader {
    private let clock = ContinuousClock()
    private let includeDock: Bool
    private var previous: ScanRun?

    init(includeDock: Bool = true) {
        self.includeDock = includeDock
    }

    /// nil means no scan was started. An empty array replaces the previous targets.
    func read(pid: pid_t, area: CGRect) async -> [CGRect]? {
        let start = clock.now
        guard !Task.isCancelled, AXIsProcessTrusted(), pid > 0,
              [area.minX, area.minY, area.width, area.height, area.maxX, area.maxY].allSatisfy(\.isFinite),
              !area.isEmpty, previous?.canStart(at: start) ?? true else { return nil }

        let run = ScanRun(start: start)
        previous = run
        let includeDock = self.includeDock
        let queue = DispatchQueue.global(qos: .userInitiated)
        // Leave time to sort the frames, even if an AX call has yet to return.
        let scanMilliseconds = 115
        queue.asyncAfter(deadline: .now() + .milliseconds(scanMilliseconds)) { run.deliver() }
        queue.async {
            defer { run.complete() }
            guard run.isCollecting else { return }
            var roots = [AXUIElementCreateApplication(pid)]
            if includeDock,
               let dock = NSRunningApplication.runningApplications(withBundleIdentifier: "com.apple.dock").first,
               dock.processIdentifier != pid {
                roots.append(AXUIElementCreateApplication(dock.processIdentifier))
            }
            Scan(deadline: start + .milliseconds(scanMilliseconds)).collect(from: roots, in: area, into: run)
        }
        let frames = await withTaskCancellationHandler {
            var iterator = run.stream.makeAsyncIterator()
            return await iterator.next()
        } onCancel: {
            run.deliver()
        }
        guard !Task.isCancelled, let frames else { return nil }
        return ElementGeometry.targets(frames, in: area)
    }

    private final class ScanRun: Sendable {
        private struct State {
            var frames: [CGRect] = []
            var delivered = false
            var nextRead: ContinuousClock.Instant?
        }

        private let state = Mutex(State())
        private let start: ContinuousClock.Instant
        private let continuation: AsyncStream<[CGRect]>.Continuation
        let stream: AsyncStream<[CGRect]>

        init(start: ContinuousClock.Instant) {
            self.start = start
            (stream, continuation) = AsyncStream.makeStream(bufferingPolicy: .bufferingNewest(1))
        }

        var isCollecting: Bool { state.withLock { !$0.delivered } }

        func canStart(at now: ContinuousClock.Instant) -> Bool {
            state.withLock { $0.nextRead.map { now >= $0 } ?? false }
        }

        func append(_ frame: CGRect) {
            state.withLock { if !$0.delivered { $0.frames.append(frame) } }
        }

        func deliver() {
            let frames = state.withLock { state -> [CGRect]? in
                guard !state.delivered else { return nil }
                state.delivered = true
                return state.frames
            }
            guard let frames else { return }
            continuation.yield(frames)
            continuation.finish()
        }

        func complete() {
            let end = ContinuousClock().now
            state.withLock { $0.nextRead = end + start.duration(to: end) * 5 }
            deliver()
        }
    }

    private struct Scan {
        private static let attributes = [
            "AXRole", "AXHidden", "AXEnabled", "AXPosition", "AXSize",
            "AXVisibleChildren", "AXVisibleRows", "AXChildren",
            "AXMenuBar", "AXExtrasMenuBar", "AXFocusedWindow", "AXWindows", "AXMinimized"
        ]
        private static let roles: Set<String> = [
            "AXButton", "AXLink", "AXCheckBox", "AXRadioButton", "AXPopUpButton", "AXMenuButton",
            "AXMenuBarItem", "AXMenuItem", "AXTextField", "AXSecureTextField", "AXTextArea",
            "AXSearchField", "AXTextEntryArea", "AXComboBox", "AXTab", "AXTabButton",
            "AXValueIndicator", "AXSlider", "AXDockItem"
        ]

        let deadline: ContinuousClock.Instant
        private let clock = ContinuousClock()

        private func prepare(_ element: AXUIElement, until timeout: ContinuousClock.Instant) -> Bool {
            let remaining = clock.now.duration(to: timeout)
            guard remaining > .zero else { return false }
            let parts = remaining.components
            let seconds = Double(parts.seconds) + Double(parts.attoseconds) / 1e18
            return AXUIElementSetMessagingTimeout(element, Float(min(0.05, seconds))) == .success
        }

        func collect(from roots: [AXUIElement], in area: CGRect, into run: ScanRun) {
            var pending = roots
            var visited = Set<AXUIElement>()
            var index = 0
            while index < pending.count, clock.now < deadline, run.isCollecting {
                let element = pending[index]
                index += 1
                let timeout = min(deadline, clock.now + .milliseconds(50))
                guard visited.insert(element).inserted, prepare(element, until: timeout) else { continue }
                var raw: CFArray?
                guard AXUIElementCopyMultipleAttributeValues(
                    element, Self.attributes as CFArray, [], &raw
                ) == .success, let values = raw as? [Any], values.count == Self.attributes.count else { continue }
                let attributes = Dictionary(uniqueKeysWithValues: zip(Self.attributes, values))
                guard attributes["AXHidden"] as? Bool != true, attributes["AXMinimized"] as? Bool != true else {
                    continue
                }
                let role = attributes["AXRole"] as? String ?? ""
                let frame = Self.frame(attributes)
                if role == "AXMenu", frame?.isEmpty != false { continue }
                // An open menu can extend beyond its menu bar or menu bar item.
                if let frame, !frame.isEmpty, !area.intersects(frame),
                   role != "AXMenuBar", role != "AXMenuBarItem" { continue }

                if let frame, attributes["AXEnabled"] as? Bool != false,
                   ElementGeometry.usable(frame, in: area),
                   Self.roles.contains(role) || canPress(element, until: timeout) {
                    run.append(frame)
                }

                for key in ["AXMenuBar", "AXExtrasMenuBar", "AXFocusedWindow"] {
                    if let child = attributes[key] as AnyObject?, CFGetTypeID(child) == AXUIElementGetTypeID() {
                        pending.append(child as! AXUIElement)
                    }
                }
                if let children = attributes["AXVisibleChildren"] as? [AXUIElement]
                    ?? attributes["AXVisibleRows"] as? [AXUIElement] {
                    pending.append(contentsOf: children)
                } else {
                    pending.append(contentsOf: attributes["AXChildren"] as? [AXUIElement] ?? [])
                    pending.append(contentsOf: attributes["AXWindows"] as? [AXUIElement] ?? [])
                }
            }
        }

        private func canPress(_ element: AXUIElement, until timeout: ContinuousClock.Instant) -> Bool {
            guard prepare(element, until: timeout) else { return false }
            var actions: CFArray?
            return AXUIElementCopyActionNames(element, &actions) == .success
                && (actions as? [String])?.contains(kAXPressAction) == true
        }

        private static func frame(_ attributes: [String: Any]) -> CGRect? {
            guard let position = attributes["AXPosition"] as AnyObject?,
                  let size = attributes["AXSize"] as AnyObject?,
                  CFGetTypeID(position) == AXValueGetTypeID(),
                  CFGetTypeID(size) == AXValueGetTypeID() else { return nil }
            var point = CGPoint.zero
            var dimensions = CGSize.zero
            guard AXValueGetValue(position as! AXValue, .cgPoint, &point),
                  AXValueGetValue(size as! AXValue, .cgSize, &dimensions),
                  [point.x, point.y, dimensions.width, dimensions.height].allSatisfy(\.isFinite),
                  dimensions.width >= 0, dimensions.height >= 0 else { return nil }
            return CGRect(origin: point, size: dimensions)
        }
    }
}
