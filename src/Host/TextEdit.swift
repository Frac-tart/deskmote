import AppKit
import ApplicationServices
import Carbon

enum TextEditRules {
    struct IDs {
        private(set) var current: UInt32 = 0
        private var latest: UInt32

        init(latest: UInt32 = 0) { self.latest = latest }

        mutating func issue() -> UInt32 {
            latest = latest == .max ? 1 : latest + 1
            current = latest
            return current
        }

        mutating func clear() { current = 0 }

        func accepts(_ id: UInt32) -> Bool { id != 0 && id == current }
    }

    static func same(_ lhs: String, _ rhs: String) -> Bool {
        lhs.utf8.elementsEqual(rhs.utf8)
    }

    static func lineEndings(_ text: String, matching original: String) -> String {
        let newline = original.first(where: isLineEnding) ?? "\n"
        var result = ""
        result.reserveCapacity(text.utf8.count)
        for character in text { result.append(isLineEnding(character) ? newline : character) }
        return result
    }

    static func isLineEnding(_ character: Character) -> Bool {
        character == "\r\n" || character == "\r" || character == "\n"
    }
}

actor TextEditor {
    private struct Field {
        let pid: pid_t
        let element: AXUIElement
    }

    private struct Saved {
        let field: Field
        let value: String
    }

    private enum SelectionEdit {
        case done, changed
        case failed(value: String?)
    }

    private var ids = TextEditRules.IDs()
    private var saved: Saved?

    func invalidate() {
        ids.clear()
        saved = nil
    }

    func read(pid: pid_t) -> TextSnapshot {
        invalidate()
        let unavailable = TextSnapshot(id: 0, text: "", selectionStart: 0, selectionLength: 0, multiline: false)
        guard let field = focused(pid: pid), let value = value(of: field),
              value.utf8.count <= TextSnapshot.limit else { return unavailable }

        let role = attribute(field.element, kAXRoleAttribute).value as? String
        let selected = selection(in: field.element, length: value.utf16.count)
        guard let confirmed = currentValue(of: field), TextEditRules.same(value, confirmed) else {
            return unavailable
        }
        saved = Saved(field: field, value: value)
        return TextSnapshot(id: ids.issue(), text: value,
                            selectionStart: selected.location, selectionLength: selected.length,
                            multiline: role == "AXTextArea" || role == "AXTextEntryArea"
                                || value.contains(where: TextEditRules.isLineEnding))
    }

    func replace(id: UInt32, text: String) -> TextResult {
        guard ids.accepts(id), let saved else { return .changed }
        guard let current = currentValue(of: saved.field), TextEditRules.same(current, saved.value) else {
            invalidate()
            return .changed
        }
        guard text.utf8.count <= TextSnapshot.limit else { return .tooLarge }
        let desired = TextEditRules.lineEndings(text, matching: saved.value)
        guard desired.utf8.count <= TextSnapshot.limit else { return .tooLarge }
        invalidate()
        if TextEditRules.same(desired, current) { return .done }

        let element = saved.field.element
        var after = current
        if settable(element, kAXValueAttribute) {
            guard matches(saved.field, current) else { return .changed }
            set(element, kAXValueAttribute, desired as CFString)
            guard let observed = currentValue(of: saved.field) else { return .unsupported }
            if TextEditRules.same(observed, desired) { return .done }
            after = observed
        }

        switch replaceSelection(in: saved.field, from: after, to: desired) {
        case .done:
            return .done
        case .changed:
            // A later edit or focus change takes precedence over the snapshot.
            return TextEditRules.same(after, current) ? .changed : .unsupported
        case .failed(let value):
            if let observed = value, !TextEditRules.same(observed, current) {
                restore(saved, from: observed)
            }
            return .unsupported
        }
    }

    private func restore(_ saved: Saved, from observed: String) {
        var after = observed
        let element = saved.field.element
        if settable(element, kAXValueAttribute) {
            guard matches(saved.field, after) else { return }
            set(element, kAXValueAttribute, saved.value as CFString)
            guard let result = currentValue(of: saved.field) else { return }
            after = result
        }
        guard !TextEditRules.same(after, saved.value) else { return }
        _ = replaceSelection(in: saved.field, from: after, to: saved.value)
    }

    private func replaceSelection(in field: Field, from old: String, to text: String) -> SelectionEdit {
        let element = field.element
        guard settable(element, kAXSelectedTextRangeAttribute),
              settable(element, kAXSelectedTextAttribute) else { return .failed(value: old) }
        guard matches(field, old) else { return .changed }
        var range = CFRange(location: 0, length: old.utf16.count)
        guard let value = AXValueCreate(.cfRange, &range),
              set(element, kAXSelectedTextRangeAttribute, value) == .success,
              let selected = selectedRange(of: element),
              selected.location == range.location, selected.length == range.length else { return .failed(value: old) }
        guard matches(field, old) else { return .changed }
        set(element, kAXSelectedTextAttribute, text as CFString)
        guard let observed = currentValue(of: field) else { return .failed(value: nil) }
        return TextEditRules.same(observed, text) ? .done : .failed(value: observed)
    }

    private func focused(pid: pid_t) -> Field? {
        guard pid > 0, AXIsProcessTrusted(), !IsSecureEventInputEnabled(),
              NSWorkspace.shared.frontmostApplication?.processIdentifier == pid else { return nil }
        let app = AXUIElementCreateApplication(pid)
        guard AXUIElementSetMessagingTimeout(app, 0.05) == .success,
              let raw = attribute(app, kAXFocusedUIElementAttribute).value,
              CFGetTypeID(raw) == AXUIElementGetTypeID() else { return nil }
        let element = raw as! AXUIElement
        guard AXUIElementSetMessagingTimeout(element, 0.05) == .success else { return nil }
        return Field(pid: pid, element: element)
    }

    private func value(of field: Field) -> String? {
        let element = field.element
        guard !IsSecureEventInputEnabled(),
              let role = attribute(element, kAXRoleAttribute).value as? String,
              role != "AXSecureTextField" else { return nil }
        let subrole = attribute(element, kAXSubroleAttribute)
        switch subrole.status {
        case .success:
            guard let name = subrole.value as? String, name != "AXSecureTextField" else { return nil }
        case .attributeUnsupported, .noValue: break
        default: return nil
        }
        guard !IsSecureEventInputEnabled(),
              NSWorkspace.shared.frontmostApplication?.processIdentifier == field.pid else { return nil }
        let value = attribute(element, kAXValueAttribute).value as? String
        return IsSecureEventInputEnabled() ? nil : value
    }

    private func currentValue(of field: Field) -> String? {
        guard let focus = focused(pid: field.pid), CFEqual(focus.element, field.element) else { return nil }
        return value(of: focus)
    }

    private func matches(_ field: Field, _ expected: String) -> Bool {
        currentValue(of: field).map { TextEditRules.same($0, expected) } ?? false
    }

    private func selectedRange(of element: AXUIElement) -> CFRange? {
        guard let raw = attribute(element, kAXSelectedTextRangeAttribute).value,
              CFGetTypeID(raw) == AXValueGetTypeID() else { return nil }
        var range = CFRange()
        return AXValueGetValue(raw as! AXValue, .cfRange, &range) ? range : nil
    }

    private func selection(in element: AXUIElement, length: Int) -> CFRange {
        guard let range = selectedRange(of: element),
              range.location >= 0, range.location <= length,
              range.length >= 0, range.length <= length - range.location else {
            return CFRange(location: 0, length: 0)
        }
        return range
    }

    private func attribute(_ element: AXUIElement, _ key: String) -> (status: AXError, value: CFTypeRef?) {
        var value: CFTypeRef?
        let status = AXUIElementCopyAttributeValue(element, key as CFString, &value)
        return (status, status == .success ? value : nil)
    }

    private func settable(_ element: AXUIElement, _ key: String) -> Bool {
        var flag = DarwinBoolean(false)
        return AXUIElementIsAttributeSettable(element, key as CFString, &flag) == .success && flag.boolValue
    }

    @discardableResult
    private func set(_ element: AXUIElement, _ key: String, _ value: CFTypeRef) -> AXError {
        guard !IsSecureEventInputEnabled() else { return .cannotComplete }
        return AXUIElementSetAttributeValue(element, key as CFString, value)
    }
}
