import ApplicationServices
import Carbon.HIToolbox
import Foundation

func attribute(_ node: AXUIElement, _ key: String) -> CFTypeRef? {
    var value: CFTypeRef?
    return AXUIElementCopyAttributeValue(node, key as CFString, &value) == .success ? value : nil
}

func element(_ node: AXUIElement, _ key: String) -> AXUIElement? {
    guard let value = attribute(node, key), CFGetTypeID(value) == AXUIElementGetTypeID() else { return nil }
    return (value as! AXUIElement)
}

// An ordinary AX control often has no subrole. Distinguish a definite
// absence from a timeout, malformed response or disappearing element.
func subroleValue(_ result: AXError, _ value: String?) -> String? {
    switch result {
    case .noValue, .attributeUnsupported: return ""
    case .success:
        guard let value, value.utf8.count <= 128 else { return nil }
        return value
    default: return nil
    }
}

func subroleOf(_ node: AXUIElement) -> String? {
    var value: CFTypeRef?
    let result = AXUIElementCopyAttributeValue(node, kAXSubroleAttribute as CFString, &value)
    return subroleValue(result, value as? String)
}

// Missing optional flags can use the control's default. A failed read
// must not authorise input or closing a potentially edited document.
func flag(_ node: AXUIElement, _ key: String, ifAbsent fallback: Bool = false) -> Bool? {
    var value: CFTypeRef?
    switch AXUIElementCopyAttributeValue(node, key as CFString, &value) {
    case .attributeUnsupported, .noValue: return fallback
    case .success: return value as? Bool
    default: return nil
    }
}

func roleOf(_ node: AXUIElement) -> String? {
    guard let role = attribute(node, kAXRoleAttribute) as? String, role.utf8.count <= 128 else { return nil }
    return role
}

// What a node is, as far as a scan has to know. Nil when it did not say and
// what it hides could matter.
struct Kind {
    var role = ""
    var subrole = ""
    var gone = false

    // Some buttons and groups never answer for a subrole. In a native window only a text
    // field's matters, which may be secure. In a document one may also say it is a dialog.
    static let plain: Set = ["AXButton", "AXMenuButton", "AXPopUpButton", "AXCheckBox", "AXRadioButton",
                             "AXImage", "AXStaticText", "AXLink"]
    static let textual: Set = [kAXTextFieldRole, kAXTextAreaRole, kAXComboBoxRole]

    init?(_ node: AXUIElement, inDocument: Bool) {
        var value: CFTypeRef?
        switch AXUIElementCopyAttributeValue(node, kAXRoleAttribute as CFString, &value) {
        case .success: break
        case .invalidUIElement: // It went after its parent listed it.
            gone = true
            return
        default: return nil
        }
        guard let role = value as? String, role.utf8.count <= 128 else { return nil }
        let vouched = inDocument ? Self.plain.contains(role) : !Self.textual.contains(role)
        guard let subrole = subroleOf(node) ?? (vouched ? "" : nil) else { return nil }
        self.role = role
        self.subrole = subrole
    }
}

func secure(_ node: AXUIElement) -> Bool {
    guard let subrole = subroleOf(node) else { return true }
    return subrole == kAXSecureTextFieldSubrole
}

// A sheet and its parent can share a CG window. Inspect all direct
// children before allowing a native action against that window.
func sheet(in window: AXUIElement, until end: ContinuousClock.Instant) throws -> AXUIElement? {
    let unknown = Refusal("Cannot verify window sheets")
    var count: CFIndex = 0
    guard ContinuousClock.now < end,
          AXUIElementGetAttributeValueCount(window, kAXChildrenAttribute as CFString, &count) == .success,
          (0...320).contains(count) else { throw unknown }
    if count == 0 { return nil }
    var items: CFArray?
    guard AXUIElementCopyAttributeValues(window, kAXChildrenAttribute as CFString, 0, count, &items) == .success,
          let children = items as? [AXUIElement], children.count == count else { throw unknown }
    var sheet: AXUIElement?
    for child in children {
        guard ContinuousClock.now < end, let role = roleOf(child) else { throw unknown }
        if role == kAXSheetRole {
            guard sheet == nil else { throw Refusal("Multiple sheets") }
            sheet = child
        }
    }
    return sheet
}

func focusedElement() -> AXUIElement? {
    guard AXIsProcessTrusted() else { return nil }
    let system = AXUIElementCreateSystemWide()
    return element(system, kAXFocusedUIElementAttribute)
}

// Whether macOS says that nothing has the keyboard's focus, as in a game that draws itself, and that the
// application has the keyboard: another's panel can take it without being in front. macOS may also say
// nothing at all, and a password field that is not named still turns on secure input.
func nothingFocused(in front: pid_t) -> Bool {
    let system = AXUIElementCreateSystemWide()
    var focus: CFTypeRef?, app: CFTypeRef?, pid: pid_t = 0
    let result = AXUIElementCopyAttributeValue(system, kAXFocusedUIElementAttribute as CFString, &focus)
    // Where nothing has the focus, macOS 15 says "no value" to this too, but fills in the application all the
    // same, also one whose panel has just taken the keyboard. Apple doesn't document that, and no other
    // version was looked at: if it fills in none, no key goes.
    let named = AXUIElementCopyAttributeValue(system, kAXFocusedApplicationAttribute as CFString, &app)
    guard let app, CFGetTypeID(app) == AXUIElementGetTypeID(),
          AXUIElementGetPid(app as! AXUIElement, &pid) == .success else { return false }
    return pid == front && nothingFocused(result, application: named, secureInput: IsSecureEventInputEnabled())
}

func nothingFocused(_ result: AXError, application named: AXError, secureInput: Bool) -> Bool {
    result == .noValue && [.success, .noValue].contains(named) && !secureInput
}

func acknowledged(_ result: AXError) throws -> Bool {
    switch result {
    case .success: return true
    case .cannotComplete: return false
    default: throw CocoaError(.featureUnsupported)
    }
}

struct Control {
    let node: AXUIElement
    let role: String
    let label: String
    let press: Bool
    let editable: Bool
    let enabled: Bool
    let focused: Bool

    init(_ node: AXUIElement, role: String) {
        self.node = node
        self.role = role
        let title = attribute(node, kAXTitleAttribute) as? String
        let description = attribute(node, kAXDescriptionAttribute) as? String
        label = Document.text(title?.isEmpty == false ? title : description, limit: 240)
        focused = attribute(node, kAXFocusedAttribute) as? Bool == true
        enabled = flag(node, kAXEnabledAttribute, ifAbsent: true) == true
        var actions: CFArray?
        AXUIElementCopyActionNames(node, &actions)
        press = enabled && (actions as? [String])?.contains(kAXPressAction) == true
        var settable = DarwinBoolean(false)
        editable = enabled && [kAXTextFieldRole, kAXTextAreaRole].contains(role)
            && AXUIElementIsAttributeSettable(node, kAXValueAttribute as CFString, &settable) == .success
            && settable.boolValue
    }

    func facts(_ id: String) -> Object {
        ["id": id, "role": role, "name": label, "editable": editable, "activate": press,
         "disabled": !enabled, "focused": focused]
    }
}

extension Desktop {
    func scan(_ front: Window, until deadline: ContinuousClock.Instant = .now + .milliseconds(1200)) throws -> ([Control], Bool) {
        guard AXIsProcessTrusted() else { throw Refusal("Accessibility permission required on the Mac") }
        let app = AXUIElementCreateApplication(front.pid)
        guard let window = element(app, kAXFocusedWindowAttribute), frameOf(window) == front.rect else {
            throw Refusal("Accessible window does not match the foreground. A popup may cover it.")
        }
        let end = min(requestDeadline, deadline, ContinuousClock.now + .milliseconds(1200))
        var pending = [try sheet(in: window, until: end) ?? window]
        var controls: [Control] = []
        var remaining = 320
        var clipped = false
        while !pending.isEmpty, remaining > 0, controls.count < 100, ContinuousClock.now < end {
            let node = pending.removeLast()
            remaining -= 1
            guard let kind = Kind(node, inDocument: false) else { clipped = true; continue }
            if kind.gone { continue }
            let role = kind.role, subrole = kind.subrole
            // Web content needs document identity, viewport clipping and hit testing.
            if role == "AXWebArea" || subrole == kAXSecureTextFieldSubrole { continue }
            let control = Control(node, role: role)
            if control.press || control.editable || !control.label.isEmpty { controls.append(control) }
            if control.editable { continue }
            var count: CFIndex = 0
            let result = AXUIElementGetAttributeValueCount(node, kAXChildrenAttribute as CFString, &count)
            if result == .attributeUnsupported || result == .noValue { continue }
            guard result == .success else { clipped = true; continue }
            if count == 0 { continue }
            let limit = max(0, min(count, remaining - pending.count))
            if limit < count { clipped = true }
            var values: CFArray?
            if limit > 0, AXUIElementCopyAttributeValues(node, kAXChildrenAttribute as CFString,
                                                        0, limit, &values) == .success,
               let children = values as? [AXUIElement], children.count == limit {
                pending.append(contentsOf: children.reversed())
            } else { clipped = true }
        }
        guard same(try current(), front) else { throw Refusal("Focus changed. Look again.") }
        return (controls, clipped || !pending.isEmpty || ContinuousClock.now >= end)
    }

    func look(until deadline: ContinuousClock.Instant = .now + .milliseconds(1200)) throws -> Object {
        resetTargets()
        let front = try current()
        let (nodes, truncated) = try scan(front, until: deadline)
        lastFront = front
        observed = front
        let prefix = UUID().uuidString.prefix(10)
        let elements = nodes.enumerated().map { index, control in
            let id = "e\(prefix)-\(index)"
            var facts = control.facts(id)
            if truncated {
                facts["activate"] = false
                facts["editable"] = false
            } else { controls[id] = control }
            return facts
        }
        return ["app": front.app, "title": front.title, "window": front.id,
                "elements": elements, "truncated": truncated]
    }

    func accessibleAction(_ cmd: String, _ args: Object) throws -> Bool {
        guard let id = args["element"] as? String, let previous = controls[id],
              let front = observed, same(try current(), front) else { throw Refusal("Stale element. Look again.") }
        try protected.check(front.pid)
        reset()
        let (items, truncated) = try scan(front)
        guard !truncated, let target = items.first(where: { CFEqual($0.node, previous.node) }),
              target.label == previous.label, target.role == previous.role, target.enabled,
              !secure(target.node), same(try current(), front), ContinuousClock.now < requestDeadline
        else { throw Refusal("Control changed. Look again.") }
        try protected.check(target.node)
        try wanted()
        let result: AXError
        if cmd == "activate", previous.press && target.press {
            result = AXUIElementPerformAction(target.node, kAXPressAction as CFString)
        } else if cmd == "type", previous.editable && target.editable, let text = args["text"] as? String {
            result = AXUIElementSetAttributeValue(target.node, kAXValueAttribute as CFString, text as CFString)
        } else { throw Refusal("Control does not support this operation") }
        return try acknowledged(result)
    }

    // A modal can block the reply after the app has received AXPress.
    // Capture its effects once without treating it as a confirmed action.
    func unconfirmed(_ cmd: String) async -> Object {
        var result = await after(["sent": cmd, "confirmed": false])
        result["reason"] = "bound"
        result["detail"] = "Accessibility request sent. Completion unconfirmed."
        return result
    }
}

extension Desktop {
    // Never read a field's value. AX reports sheets separately from the
    // containing top-level window, including when both share one CG window.
    func describeFocus(_ front: Window, in facts: inout Object, until end: ContinuousClock.Instant) {
        guard AXIsProcessTrusted(), ContinuousClock.now < end else { return }
        let app = AXUIElementCreateApplication(front.pid)
        guard let window = element(app, kAXFocusedWindowAttribute), frameOf(window) == front.rect else { return }
        guard ContinuousClock.now < end else { return }
        let subrole = subroleOf(window) ?? ""
        if subrole == kAXDialogSubrole || subrole == kAXSystemDialogSubrole ||
            attribute(window, kAXModalAttribute) as? Bool == true {
            facts["dialog"] = subrole.isEmpty ? "modal" : subrole
        }
        // The sheet itself can be the focused window.
        if roleOf(window) == kAXSheetRole || (try? sheet(in: window, until: end)) != nil {
            facts["dialog"] = kAXSheetRole
        }
        if ContinuousClock.now < end, let field = element(app, kAXFocusedUIElementAttribute), !secure(field) {
            facts["focused_role"] = roleOf(field)
        }
        if ContinuousClock.now < end, let bar = element(app, kAXMenuBarAttribute),
           let items = attribute(bar, kAXChildrenAttribute) as? [AXUIElement] {
            var titles: [String] = []
            for item in items.prefix(24) {
                guard ContinuousClock.now < end else { break }
                if let title = attribute(item, kAXTitleAttribute) as? String, !title.isEmpty {
                    titles.append(String(title.prefix(48)))
                }
            }
            if !titles.isEmpty { facts["menu_bar"] = titles }
        }
    }
}
