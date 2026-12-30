import Carbon
import AppKit

struct FocusState: Equatable, Sendable {
    var editable = false
    var secure = false
    var rect: WireRect?
    func message(click: Bool) -> HostMessage {
        .focus(editable: editable, secure: secure, rect: rect, byClick: click)
    }
}

actor FocusReader {
    private var lastPID: pid_t?
    private var lastElement: AXUIElement?

    func read(pid: pid_t) -> (FocusState, Bool)? {
        let app = AXUIElementCreateApplication(pid)
        AXUIElementSetMessagingTimeout(app, 0.3)
        if pid != lastPID {
            AXUIElementSetAttributeValue(app, "AXManualAccessibility" as CFString, kCFBooleanTrue)
            lastPID = pid
        }
        var raw: CFTypeRef?
        let status = AXUIElementCopyAttributeValue(app, kAXFocusedUIElementAttribute as CFString, &raw)
        if status == .cannotComplete {
            return IsSecureEventInputEnabled() ? (FocusState(secure: true), false) : nil
        }
        guard let raw, CFGetTypeID(raw) == AXUIElementGetTypeID() else {
            lastElement = nil
            return (FocusState(secure: IsSecureEventInputEnabled()), false)
        }
        let element = raw as! AXUIElement
        AXUIElementSetMessagingTimeout(element, 0.3)
        func attr(_ key: String) -> CFTypeRef? {
            var result: CFTypeRef?
            AXUIElementCopyAttributeValue(element, key as CFString, &result)
            return result
        }
        let role = attr(kAXRoleAttribute) as? String ?? ""
        let subrole = attr(kAXSubroleAttribute) as? String ?? ""
        let secure = IsSecureEventInputEnabled() || role == "AXSecureTextField" || subrole == "AXSecureTextField"
        var settable = DarwinBoolean(false)
        AXUIElementIsAttributeSettable(element, kAXSelectedTextRangeAttribute as CFString, &settable)
        let roles = ["AXTextField", "AXTextArea", "AXSearchField", "AXComboBox"]
        let editable = secure || roles.contains(role) || roles.contains(subrole) || settable.boolValue
        var state = FocusState(editable: editable, secure: secure)
        var p = CGPoint.zero, s = CGSize.zero
        if editable, let pos = attr(kAXPositionAttribute), let size = attr(kAXSizeAttribute),
           CFGetTypeID(pos) == AXValueGetTypeID(), CFGetTypeID(size) == AXValueGetTypeID(),
           AXValueGetValue(pos as! AXValue, .cgPoint, &p), AXValueGetValue(size as! AXValue, .cgSize, &s),
           [p.x, p.y, s.width, s.height].allSatisfy({ $0.isFinite }) {
            state.rect = WireRect(x: p.x, y: p.y, width: s.width, height: s.height)
        }
        let changed = lastElement != element
        lastElement = element
        return (state, changed)
    }
}
