import AppKit
import ScreenCaptureKit

struct Frame {
    let token: String
    let front: Window?
    let focus: AXUIElement?
    let display: CGDirectDisplayID
    let native: CGRect
    let image: CGImage
    var desktopOwner: pid_t?

    func point(_ args: Object) throws -> CGPoint {
        guard let x = args["x"] as? Int, let y = args["y"] as? Int,
              (0..<image.width).contains(x), (0..<image.height).contains(y) else {
            throw Refusal("Point outside the frame")
        }
        return CGPoint(x: native.minX + (CGFloat(x) + 0.5) * native.width / CGFloat(image.width),
                       y: native.minY + (CGFloat(y) + 0.5) * native.height / CGFloat(image.height))
    }

    func matches(_ newer: Frame, scrollAt point: CGPoint? = nil) -> Bool {
        guard front == newer.front, desktopOwner == newer.desktopOwner,
              display == newer.display, native == newer.native,
              let changed = newer.pixelsChanged(from: self) else { return false }
        if !changed { return true }
        guard let point, let front, front.rect.contains(point), native.contains(point) else { return false }
        return smallMotion(in: newer.image, awayFrom: point)
    }

    // Only wheel events may tolerate motion. All pixels near the pointer
    // must agree, even if a single pixel changed. Ignore row padding.
    private func smallMotion(in next: CGImage, awayFrom point: CGPoint) -> Bool {
        let w = image.width, h = image.height, stride = image.bytesPerRow
        guard image.bitsPerPixel == 32, next.bitsPerPixel == 32,
              image.bitmapInfo == next.bitmapInfo, stride == next.bytesPerRow, stride >= w * 4,
              let a = image.dataProvider?.data, let b = next.dataProvider?.data,
              CFDataGetLength(a) >= stride * h, CFDataGetLength(b) >= stride * h,
              let lhs = CFDataGetBytePtr(a), let rhs = CFDataGetBytePtr(b) else { return false }
        let x = Int((point.x - native.minX) * CGFloat(w) / native.width)
        let y = Int((point.y - native.minY) * CGFloat(h) / native.height)
        var budget = w * h / 200
        for row in 0..<h {
            let left = lhs + row * stride, right = rhs + row * stride
            if memcmp(left, right, w * 4) == 0 { continue }
            for col in 0..<w where memcmp(left + col * 4, right + col * 4, 4) != 0 {
                if abs(col - x) <= 32 && abs(row - y) <= 32 { return false }
                budget -= 1
                if budget < 0 { return false }
            }
        }
        return true
    }

    func pixelsChanged(from old: Frame) -> Bool? {
        guard image.width == old.image.width, image.height == old.image.height,
              let before = old.image.dataProvider?.data, let now = image.dataProvider?.data else { return nil }
        return !CFEqual(before, now)
    }
}

// A screenshot, a focus check and a new frame ID do not break an open/close
// cycle. Count only confirmed returns from a different window.
struct ClickCycles {
    struct Target: Equatable {
        let display: CGDirectDisplayID
        let source: String?
        let point: CGPoint
        let button: String
        let double: Bool
    }
    private var target: Target?
    private var awaitingWindow = false
    private var opened: String?
    private var repeats = 0

    func blocked(_ next: Target) -> Bool { repeats >= 2 && target == next }

    mutating func clicked(_ next: Target) {
        if next != target { repeats = 0 }
        target = next
        awaitingWindow = true
        opened = nil
    }

    mutating func observed(_ front: String?) {
        guard awaitingWindow, let target, let front, front != target.source else { return }
        opened = front
        awaitingWindow = false
    }

    mutating func closed(_ ids: [String]) {
        if let opened, ids.contains(opened) { repeats += 1 }
        awaitingWindow = false
        opened = nil
    }
}

enum Keyboard {
    // US physical key positions for chords. Text goes through Unicode events.
    static let codes: [String: CGKeyCode] = [
        "a":0,"s":1,"d":2,"f":3,"h":4,"g":5,"z":6,"x":7,"c":8,"v":9,"b":11,
        "q":12,"w":13,"e":14,"r":15,"y":16,"t":17,"1":18,"2":19,"3":20,"4":21,
        "6":22,"5":23,"equal":24,"9":25,"7":26,"minus":27,"8":28,"0":29,
        "bracketright":30,"o":31,"u":32,"bracketleft":33,"i":34,"p":35,"return":36,
        "enter":36,"l":37,"j":38,"apostrophe":39,"k":40,"semicolon":41,"backslash":42,
        "comma":43,"slash":44,"n":45,"m":46,"period":47,"tab":48,"space":49,"grave":50,
        "backspace":51,"escape":53,"home":115,"page_up":116,"delete":117,"end":119,
        "page_down":121,"left":123,"right":124,"down":125,"up":126
    ]

    static func chord(_ name: String) throws -> (CGKeyCode, CGEventFlags) {
        var keys = name.lowercased().components(separatedBy: "+")
        guard let last = keys.popLast(), let code = codes[last] else { throw Refusal("Unknown key") }
        var flags: CGEventFlags = []
        for mod in keys {
            switch mod {
            case "primary", "cmd", "command", "super": flags.insert(.maskCommand)
            case "ctrl", "control": flags.insert(.maskControl)
            case "shift": flags.insert(.maskShift)
            case "alt", "option": flags.insert(.maskAlternate)
            default: throw Refusal("Unknown modifier")
            }
        }
        return (code, flags)
    }

    static func tap(_ code: CGKeyCode, _ flags: CGEventFlags = [], text: [UInt16]? = nil) throws {
        guard let down = CGEvent(keyboardEventSource: nil, virtualKey: code, keyDown: true),
              let up = CGEvent(keyboardEventSource: nil, virtualKey: code, keyDown: false) else {
            throw CocoaError(.featureUnsupported)
        }
        for event in [down, up] {
            event.flags = flags
            if let text { event.keyboardSetUnicodeString(stringLength: text.count, unicodeString: text) }
            event.post(tap: .cghidEventTap)
        }
    }
}

extension Desktop {
    private var regularOwner: pid_t? {
        guard let app = NSWorkspace.shared.frontmostApplication,
              app.activationPolicy == .regular else { return nil }
        return app.processIdentifier
    }

    func capture(_ edge: Int) async throws -> Frame {
        guard images else { throw Refusal("Images disabled by policy") }
        guard CGPreflightScreenCaptureAccess() else {
            throw Refusal("Screen Recording permission required on the Mac")
        }
        let owner = regularOwner
        let before = foreground(try surface().windows)
        let focus = focusedElement()
        let content = try await SCShareableContent.excludingDesktopWindows(false, onScreenWindowsOnly: true)
        guard content.displays.count == 1, let display = content.displays.first,
              display.width > 0, display.height > 0 else { throw Refusal("One active display required") }
        let filter = SCContentFilter(display: display, excludingWindows: [])
        let config = SCStreamConfiguration()
        let scale = min(1, Double(edge) / Double(max(display.width, display.height)))
        config.width = max(1, Int((Double(display.width) * scale).rounded()))
        config.height = max(1, Int((Double(display.height) * scale).rounded()))
        config.showsCursor = false
        let image = try await SCScreenshotManager.captureImage(contentFilter: filter, configuration: config)
        guard before == foreground(try surface().windows), owner == regularOwner else {
            throw Refusal("Focus changed during capture")
        }
        return Frame(token: "f\(UInt32.random(in: 10000000...99999999))", front: before, focus: focus,
                     display: display.displayID, native: display.frame, image: image, desktopOwner: owner)
    }

    func snapshot(_ args: Object, _ extra: Object = [:]) async throws -> Object {
        frame = nil
        let next = try await capture(args["size"] as? Int ?? policy["image_size"] as? Int ?? 1600)
        let bitmap = NSBitmapImageRep(cgImage: next.image)
        guard let data = bitmap.representation(using: .jpeg, properties: [.compressionFactor: 0.86]),
              data.count <= 3 * 1024 * 1024 else { throw Refusal("Frame too large. Request a smaller size.") }
        frame = next
        lastFront = next.front
        cycles.observed(next.front?.id)
        var facts = extra
        facts["frame"] = next.token
        facts["width"] = next.image.width
        facts["height"] = next.image.height
        facts["focused"] = next.front?.id
        var answer = reply(facts)
        answer["image"] = ["data": data.base64EncodedString(), "mediaType": "image/jpeg",
                           "width": next.image.width, "height": next.image.height] as Object
        return answer
    }

    func changed(button: String? = nil) async throws -> Object {
        reset()
        guard auto else { throw Refusal("Stale frame. Take a screenshot.") }
        await events.settle(since: beforeInput, milliseconds: 140)
        var facts: Object = ["input_sent": false]
        facts["requested_button"] = button
        var result = try await snapshot([:], facts)
        result["reason"] = "changed"
        result["detail"] = button.map { "Frame or focus changed. No \($0) click sent." }
            ?? "Frame or focus changed. No input sent."
        return result
    }

    func input(_ cmd: String, _ args: Object) async throws -> Object {
        guard images && CGPreflightScreenCaptureAccess() && CGPreflightPostEventAccess() && AXIsProcessTrusted() else {
            throw Refusal("Input requires Accessibility, Screen Recording and images enabled")
        }
        let requested = cmd == "click" ? (args["button"] as? String ?? "left") : nil
        guard let previous = frame, previous.token == args["frame"] as? String else {
            return try await changed(button: requested)
        }
        reset()
        let next = try await capture(max(previous.image.width, previous.image.height))
        let wheel = cmd == "scroll" && policy["allow_motion"] as? Bool == true
        let point = wheel ? try previous.point(args) : nil
        guard previous.matches(next, scrollAt: point) else { return try await changed(button: requested) }
        // A regular app can own the desktop while all windows are closed.
        // Permit a mouse action only if the same app still owns it.
        guard previous.front != nil || (previous.desktopOwner != nil && previous.desktopOwner == regularOwner) else {
            throw Refusal("No focused application window. Check for a system prompt or launch an app.")
        }
        func focused() -> Bool {
            guard let front = previous.front, (try? current()) == front,
                  let old = previous.focus, let now = focusedElement(), CFEqual(old, now),
                  !secure(now) else { return false }
            var pid: pid_t = 0
            return AXUIElementGetPid(now, &pid) == .success && pid == front.pid
        }
        if ["key", "insert", "page"].contains(cmd), !focused() { return try await changed() }
        _ = try windows()
        beforeInput = events.revision
        switch cmd {
        case "key", "page":
            let name = cmd == "page" ? ((args["direction"] as? String) == "up" ? "page_up" : "page_down")
                                     : args["key"] as? String ?? ""
            let (code, flags) = try Keyboard.chord(name)
            try Keyboard.tap(code, flags)
        case "insert":
            guard let text = args["text"] as? String, !text.isEmpty,
                  text.rangeOfCharacter(from: .controlCharacters.union(.newlines)) == nil else {
                throw Refusal("Insert requires one printable line")
            }
            var chunk: [UInt16] = []
            for scalar in text.unicodeScalars {
                if chunk.count + scalar.utf16.count > 16 {
                    guard focused() else { throw CocoaError(.userCancelled) }
                    try Keyboard.tap(0, text: chunk)
                    chunk.removeAll(keepingCapacity: true)
                }
                chunk.append(contentsOf: scalar.utf16)
            }
            guard focused() else { throw CocoaError(.userCancelled) }
            try Keyboard.tap(0, text: chunk)
            if args["submit"] as? Bool == true {
                await events.settle(since: beforeInput, milliseconds: 90)
                guard focused() else {
                    return reply(["sent": "insert", "submitted": false], "bound", "Focus changed. Return withheld.")
                }
                beforeInput = events.revision
                try Keyboard.tap(36)
            }
        default:
            let pt = try previous.point(args)
            let button = requested ?? "left"
            let (mouse, down, up): (CGMouseButton, CGEventType, CGEventType)
            switch button {
            case "middle": (mouse, down, up) = (.center, .otherMouseDown, .otherMouseUp)
            case "right": (mouse, down, up) = (.right, .rightMouseDown, .rightMouseUp)
            default: (mouse, down, up) = (.left, .leftMouseDown, .leftMouseUp)
            }
            func event(_ type: CGEventType) throws -> CGEvent {
                guard let e = CGEvent(mouseEventSource: nil, mouseType: type, mouseCursorPosition: pt,
                                      mouseButton: mouse) else { throw CocoaError(.featureUnsupported) }
                return e
            }
            if cmd == "click" {
                let target = ClickCycles.Target(display: previous.display, source: previous.front?.id,
                    point: pt, button: button, double: args["double"] as? Bool == true)
                if cycles.blocked(target) {
                    let facts: Object = ["input_sent": false, "requested_button": button]
                    let detail = "Repeated \(button) click and window close at the same point. No input sent."
                    guard auto, var result = try? await snapshot([:], facts) else {
                        return reply(facts, "bound", detail)
                    }
                    result["reason"] = "bound"
                    result["detail"] = detail
                    return result
                }
                cycles.clicked(target)
                for count in 1...(target.double ? 2 : 1) {
                    if count > 1, (try? windows()) == nil {
                        return reply(["sent": cmd, "button": button, "double": false], "bound", "Second click withheld.")
                    }
                    for e in try [event(down), event(up)] {
                        e.setIntegerValueField(.mouseEventClickState, value: Int64(count))
                        e.post(tap: .cghidEventTap)
                    }
                }
                return await after(["sent": cmd, "button": button, "double": target.double])
            } else if cmd == "move" {
                try event(.mouseMoved).post(tap: .cghidEventTap)
            } else {
                let dir = args["direction"] as? String
                let ticks = Int32(args["ticks"] as? Int ?? 3)
                guard let scroll = CGEvent(scrollWheelEvent2Source: nil, units: .line, wheelCount: 2,
                    wheel1: dir == "up" ? ticks : dir == "down" ? -ticks : 0,
                    wheel2: dir == "left" ? ticks : dir == "right" ? -ticks : 0, wheel3: 0)
                    else { throw CocoaError(.featureUnsupported) }
                scroll.location = pt
                scroll.post(tap: .cghidEventTap)
            }
        }
        return await after(["sent": cmd])
    }
}
