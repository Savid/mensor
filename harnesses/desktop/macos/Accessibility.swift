import ApplicationServices
import Foundation

func attribute(_ node: AXUIElement, _ key: String) -> CFTypeRef? {
    var value: CFTypeRef?
    return AXUIElementCopyAttributeValue(node, key as CFString, &value) == .success ? value : nil
}

func element(_ node: AXUIElement, _ key: String) -> AXUIElement? {
    guard let value = attribute(node, key), CFGetTypeID(value) == AXUIElementGetTypeID() else { return nil }
    return (value as! AXUIElement)
}

func secure(_ node: AXUIElement) -> Bool {
    attribute(node, kAXSubroleAttribute) as? String == kAXSecureTextFieldSubrole
}

func focusedElement() -> AXUIElement? {
    guard AXIsProcessTrusted() else { return nil }
    let system = AXUIElementCreateSystemWide()
    AXUIElementSetMessagingTimeout(system, 0.25)
    return element(system, kAXFocusedUIElementAttribute)
}

struct Control {
    let node: AXUIElement
    let role: String
    let label: String
    let press: Bool
    let editable: Bool
    let enabled: Bool

    init?(_ node: AXUIElement) {
        guard let role = attribute(node, kAXRoleAttribute) as? String, !secure(node) else { return nil }
        self.node = node
        self.role = role
        let title = attribute(node, kAXTitleAttribute) as? String
        let description = attribute(node, kAXDescriptionAttribute) as? String
        label = Document.text(title?.isEmpty == false ? title : description, limit: 240)
        enabled = attribute(node, kAXEnabledAttribute) as? Bool ?? true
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
         "disabled": !enabled, "focused": attribute(node, kAXFocusedAttribute) as? Bool == true]
    }
}

extension Desktop {
    func scan(_ front: Window, until deadline: ContinuousClock.Instant = .now + .milliseconds(1200)) throws -> ([Control], Bool) {
        guard AXIsProcessTrusted() else { throw Refusal("Accessibility permission required on the Mac") }
        let app = AXUIElementCreateApplication(front.pid)
        AXUIElementSetMessagingTimeout(app, 0.25)
        guard let window = element(app, kAXFocusedWindowAttribute), frameOf(window) == front.rect else {
            throw Refusal("Accessible window does not match the foreground. A popup may cover it.")
        }
        let children = attribute(window, kAXChildrenAttribute) as? [AXUIElement] ?? []
        let sheets = children.filter { attribute($0, kAXRoleAttribute) as? String == kAXSheetRole }
        guard sheets.count <= 1 else { throw Refusal("Multiple sheets. Inspect a screenshot.") }
        var pending = [sheets.first ?? window]
        var controls: [Control] = []
        let end = min(deadline, ContinuousClock.now + .milliseconds(1200))
        var remaining = 320
        var clipped = false
        while !pending.isEmpty, remaining > 0, controls.count < 100, ContinuousClock.now < end {
            let node = pending.removeLast()
            remaining -= 1
            guard let control = Control(node) else { continue }
            // Web content needs document identity, viewport clipping and hit testing.
            if control.role == "AXWebArea" { continue }
            if control.press || control.editable || !control.label.isEmpty { controls.append(control) }
            if control.editable { continue }
            var count: CFIndex = 0
            guard AXUIElementGetAttributeValueCount(node, kAXChildrenAttribute as CFString, &count) == .success,
                  count > 0 else { continue }
            let limit = max(0, min(count, remaining - pending.count))
            if limit < count { clipped = true }
            var values: CFArray?
            if limit > 0, AXUIElementCopyAttributeValues(node, kAXChildrenAttribute as CFString,
                                                        0, limit, &values) == .success,
               let children = values as? [AXUIElement] {
                pending.append(contentsOf: children.reversed())
            }
        }
        guard try current() == front else { throw Refusal("Focus changed. Look again.") }
        return (controls, clipped || !pending.isEmpty)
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

    func accessibleAction(_ cmd: String, _ args: Object) throws {
        guard let id = args["element"] as? String, let previous = controls[id],
              let front = observed, try current() == front else { throw Refusal("Stale element. Look again.") }
        reset()
        let (items, truncated) = try scan(front)
        guard !truncated, let target = items.first(where: { CFEqual($0.node, previous.node) }),
              target.label == previous.label, target.role == previous.role, target.enabled,
              !secure(target.node) else { throw Refusal("Control changed. Look again.") }
        _ = try windows()
        let result: AXError
        if cmd == "activate", previous.press && target.press {
            result = AXUIElementPerformAction(target.node, kAXPressAction as CFString)
        } else if cmd == "type", previous.editable && target.editable, let text = args["text"] as? String {
            result = AXUIElementSetAttributeValue(target.node, kAXValueAttribute as CFString, text as CFString)
        } else { throw Refusal("Control does not support this operation") }
        if result != .success { throw CocoaError(.featureUnsupported) }
    }
}

extension Desktop {
    // Never read a field's value. AX reports sheets separately from the
    // containing top-level window, including when both share one CG window.
    func describeFocus(_ front: Window, in facts: inout Object, until end: ContinuousClock.Instant) {
        guard AXIsProcessTrusted(), ContinuousClock.now < end else { return }
        let app = AXUIElementCreateApplication(front.pid)
        AXUIElementSetMessagingTimeout(app, 0.10)
        guard let window = element(app, kAXFocusedWindowAttribute), frameOf(window) == front.rect else { return }
        let subrole = attribute(window, kAXSubroleAttribute) as? String
        if subrole == kAXDialogSubrole || subrole == kAXSystemDialogSubrole ||
            attribute(window, kAXModalAttribute) as? Bool == true {
            facts["dialog"] = subrole ?? "modal"
        }
        if let sheets = attribute(window, "AXSheets") as? [AXUIElement], !sheets.isEmpty {
            facts["dialog"] = kAXSheetRole
        }
        if let field = element(app, kAXFocusedUIElementAttribute), !secure(field) {
            facts["focused_role"] = attribute(field, kAXRoleAttribute) as? String
        }
        if let bar = element(app, kAXMenuBarAttribute),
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
