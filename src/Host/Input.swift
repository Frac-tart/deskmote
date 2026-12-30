import AppKit
import Carbon.HIToolbox

extension GesturePhase {
    var eventValue: Int64 {
        switch self { case .began: 1; case .changed: 2; case .ended: 4; case .cancelled: 8 }
    }
}

@MainActor
final class Input {
    var bounds: CGRect?
    private var buttons: [MouseButton: Int] = [:]
    private var modifiers = Set<UInt16>()
    private var previous: TISInputSource?
    private var remainder = CGPoint.zero

    private var point: CGPoint { CGEvent(source: nil)?.location ?? .zero }

    func release() {
        for (button, count) in buttons { mouse(button, down: false, count: count) }
        for code in modifiers { postKey(code, down: false) }
        modifiers.removeAll()
        if let previous { TISSelectInputSource(previous) }
        previous = nil
    }

    func send(_ message: ClientMessage) {
        switch message {
        case let .move(dx, dy):
            let p = point
            move(CGPoint(x: p.x + dx, y: p.y + dy))
        case let .moveTo(x, y): move(CGPoint(x: x + (bounds?.minX ?? 0), y: y + (bounds?.minY ?? 0)))
        case let .button(button, down, count): mouse(button, down: down, count: count)
        case let .scroll(dx, dy, phase, momentum):
            if phase == .began && !momentum { remainder = .zero }
            let x = dx + remainder.x, y = dy + remainder.y
            remainder = CGPoint(x: x - x.rounded(), y: y - y.rounded())
            let event = CGEvent(scrollWheelEvent2Source: nil, units: .pixel, wheelCount: 2,
                                wheel1: Int32(y.rounded()), wheel2: Int32(x.rounded()), wheel3: 0)
            event?.setIntegerValueField(.scrollWheelEventIsContinuous, value: 1)
            event?.setIntegerValueField(.scrollWheelEventScrollPhase, value: momentum ? 0 : phase.eventValue)
            event?.setIntegerValueField(.scrollWheelEventMomentumPhase, value: momentum ? min(3, phase.eventValue) : 0)
            event?.post(tap: .cghidEventTap)
        case let .magnify(delta, phase):
            guard let event = CGEvent(source: nil), let type = CGEventType(rawValue: 29),
                  let kind = CGEventField(rawValue: 110), let state = CGEventField(rawValue: 132),
                  let amount = CGEventField(rawValue: 113) else { return }
            event.type = type
            event.setIntegerValueField(kind, value: 8)
            event.setIntegerValueField(state, value: phase.eventValue)
            event.setDoubleValueField(amount, value: delta)
            event.post(tap: .cghidEventTap)
        case .system(let action):
            switch action {
            case .missionControl: key(126, .control)
            case .appWindows: key(125, .control)
            case .spaceLeft: key(123, .control)
            case .spaceRight: key(124, .control)
            case .spotlight: key(49, .command)
            case .appSwitcher: key(48, .command)
            }
        case let .key(code, flags): key(code, flags)
        case .text(let text):
            guard !text.isEmpty else { return }
            if previous == nil { previous = TISCopyCurrentKeyboardInputSource()?.takeRetainedValue() }
            if let ascii = TISCopyCurrentASCIICapableKeyboardLayoutInputSource()?.takeRetainedValue() {
                TISSelectInputSource(ascii)
            }
            for chunk in InputRules.chunks(text) {
                if chunk.isEmpty { key(36, []); continue }
                for down in [true, false] {
                    let event = CGEvent(keyboardEventSource: nil, virtualKey: 0, keyDown: down)
                    event?.flags = []
                    event?.keyboardSetUnicodeString(stringLength: chunk.count, unicodeString: chunk)
                    event?.post(tap: .cghidEventTap)
                }
            }
        default: break
        }
    }

    private func move(_ target: CGPoint) {
        let screens = bounds.map { [$0] } ?? NSScreen.screens.compactMap { screen -> CGRect? in
            guard let id = screen.deviceDescription[.init("NSScreenNumber")] as? UInt32 else { return nil }
            return CGDisplayBounds(id)
        }
        let location = InputRules.constrain(target, screens: screens)
        let left = buttons[.left] != nil
        let type: CGEventType = left ? .leftMouseDragged : buttons[.right] != nil ? .rightMouseDragged : .mouseMoved
        CGEvent(mouseEventSource: nil, mouseType: type, mouseCursorPosition: location,
                mouseButton: type == .rightMouseDragged ? .right : .left)?.post(tap: .cghidEventTap)
    }

    private func mouse(_ button: MouseButton, down: Bool, count: Int) {
        let left = button == .left
        let type: CGEventType = left ? (down ? .leftMouseDown : .leftMouseUp) : (down ? .rightMouseDown : .rightMouseUp)
        let event = CGEvent(mouseEventSource: nil, mouseType: type, mouseCursorPosition: point,
                            mouseButton: left ? .left : .right)
        event?.setIntegerValueField(.mouseEventClickState, value: Int64(count))
        event?.post(tap: .cghidEventTap)
        buttons[button] = down ? count : nil
    }

    private func postKey(_ code: UInt16, down: Bool, flags: CGEventFlags = []) {
        let event = CGEvent(keyboardEventSource: nil, virtualKey: code, keyDown: down)
        event?.flags = flags
        event?.post(tap: .cghidEventTap)
    }

    private func key(_ code: UInt16, _ mask: Modifiers) {
        let mapping: [(Modifiers, UInt16, CGEventFlags)] = [
            (.shift, 56, .maskShift), (.control, 59, .maskControl),
            (.option, 58, .maskAlternate), (.command, 55, .maskCommand)
        ]
        var flags: CGEventFlags = []
        for (bit, id, flag) in mapping where mask.contains(bit) {
            modifiers.insert(id)
            flags.insert(flag)
            postKey(id, down: true, flags: flags)
        }
        // 矢印キーはこの印が無いと、デスクトップの切り替えなどのショートカットとして扱われない
        let extra: CGEventFlags = (123...126).contains(code) ? [.maskSecondaryFn, .maskNumericPad] : []
        postKey(code, down: true, flags: flags.union(extra))
        postKey(code, down: false, flags: flags.union(extra))
        for (_, id, flag) in mapping.reversed() where modifiers.remove(id) != nil {
            flags.remove(flag)
            postKey(id, down: false, flags: flags)
        }
    }
}
