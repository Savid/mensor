import AppKit
import ScreenCaptureKit

struct CaptureTimeout: Error {}

// A disconnected capture service may never call back. A structured task
// group would wait for its cancelled child even after the deadline.
@MainActor
func boundedCapture<T>(until deadline: ContinuousClock.Instant,
                       _ operation: @escaping @MainActor () async throws -> T) async throws -> T {
    guard .now < deadline else { throw CaptureTimeout() }
    let (values, output) = AsyncThrowingStream<T, Error>.makeStream()
    let worker = Task {
        do {
            let value = try await operation()
            output.yield(value)
            output.finish()
        } catch { output.finish(throwing: error) }
    }
    let timer = Task {
        try await Task.sleep(until: deadline, clock: .continuous)
        output.finish(throwing: CaptureTimeout())
    }
    defer { worker.cancel(); timer.cancel() }
    for try await value in values {
        guard .now < deadline else { throw CaptureTimeout() }
        return value
    }
    throw CancellationError()
}

// What may blink without being a change, in screen points, and how far a colour may be off without
// being a difference. Keys go to what has the focus, where the caret is, of any width. A click can go
// to anything, so beside one only a narrow caret may blink, not as low as what makes another digit or sign
// of one, and all else has to be the same.
struct Caret {
    static let typing = Caret(size: CGSize(width: 16, height: 32), least: 0, faint: 32)
    static let pointing = Caret(size: CGSize(width: 5, height: 32), least: 12, faint: 0)
    let size: CGSize
    /// The height that it has at least.
    let least: CGFloat
    let faint: Int
}

struct Frame {
    let token: String
    let front: Window?
    let focus: AXUIElement?
    let display: CGDirectDisplayID
    let native: CGRect
    let image: CGImage
    var desktopOwner: pid_t?
    var stack = PointerStack()
    /// Whether what follows from it may find its target changed, and the window renamed.
    var moving = false

    func point(_ args: Object) throws -> CGPoint {
        guard let x = args["x"] as? Int, let y = args["y"] as? Int,
              (0..<image.width).contains(x), (0..<image.height).contains(y) else {
            throw Refusal("Point outside the frame")
        }
        return CGPoint(x: native.minX + (CGFloat(x) + 0.5) * native.width / CGFloat(image.width),
                       y: native.minY + (CGFloat(y) + 0.5) * native.height / CGFloat(image.height))
    }

    // Pointer input needs the 16 points around its target as they were, and keys the focused
    // element, both but for a caret. The rest of the screen may move.
    func matches(_ newer: Frame, at point: CGPoint) -> Bool {
        func around(_ margin: CGFloat) -> CGRect {
            CGRect(x: point.x, y: point.y, width: 0, height: 0).insetBy(dx: -margin, dy: -margin)
        }
        // The edge of something wide, just within reach, is as narrow as a caret there, but not
        // with more around it.
        return sameWindow(as: newer) && (newer.pixelsChanged(from: self, within: around(16)) == false ||
            newer.pixelsChanged(from: self, within: around(24), caret: .pointing) == false)
    }

    func matches(_ newer: Frame, typingIn element: CGRect?) -> Bool {
        guard sameWindow(as: newer), let area = element ?? front?.rect else { return false }
        return newer.pixelsChanged(from: self, within: area, caret: .typing) == false
    }

    func sameWindow(as newer: Frame) -> Bool {
        Window.same(front, newer.front, renamed: moving) && desktopOwner == newer.desktopOwner &&
            display == newer.display && native == newer.native
    }

    // Compare visible bytes only, inside an area in screen points. A caret is a change that
    // fits its size and fills its bounds, as another letter or a moved marker does not. For
    // keys, a difference too faint to read is no change: a caret has soft edges, and an app
    // redraws a line it has just taken.
    func pixelsChanged(from old: Frame, within area: CGRect? = nil, caret: Caret? = nil) -> Bool? {
        let w = image.width, h = image.height
        let oldStride = old.image.bytesPerRow, stride = image.bytesPerRow
        guard w == old.image.width, h == old.image.height,
              image.bitsPerPixel == 32, old.image.bitsPerPixel == 32,
              image.bitmapInfo == old.image.bitmapInfo, oldStride >= w * 4, stride >= w * 4,
              let a = old.image.dataProvider?.data, let b = image.dataProvider?.data,
              CFDataGetLength(a) >= oldStride * h, CFDataGetLength(b) >= stride * h,
              let lhs = CFDataGetBytePtr(a), let rhs = CFDataGetBytePtr(b) else { return nil }
        defer { withExtendedLifetime((a, b)) {} }
        let sx = CGFloat(w) / native.width, sy = CGFloat(h) / native.height
        let part = (area ?? native).intersection(native)
        guard !part.isEmpty else { return nil }
        let cols = Int((part.minX - native.minX) * sx)..<min(w, Int(((part.maxX - native.minX) * sx).rounded(.up)))
        let rows = Int((part.minY - native.minY) * sy)..<min(h, Int(((part.maxY - native.minY) * sy).rounded(.up)))
        var changed = 0, bounds = CGRect.null
        for row in rows {
            let before = lhs + row * oldStride, after = rhs + row * stride
            if memcmp(before + cols.lowerBound * 4, after + cols.lowerBound * 4, cols.count * 4) == 0 { continue }
            guard let caret else { return true }
            for col in cols where (0..<4).contains(where: {
                abs(Int(before[col * 4 + $0]) - Int(after[col * 4 + $0])) > caret.faint
            }) {
                changed += 1
                bounds = bounds.union(CGRect(x: col, y: row, width: 1, height: 1))
            }
            if bounds.width > caret.size.width * sx || bounds.height > caret.size.height * sy { return true }
        }
        guard let caret, changed > 0 else { return false }
        return bounds.height < caret.least * sy || CGFloat(changed) < 0.85 * bounds.width * bounds.height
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
        "page_down":121,"left":123,"right":124,"down":125,"up":126,
        "f1":122,"f2":120,"f3":99,"f4":118,"f5":96,"f6":97,"f7":98,"f8":100,"f9":101,"f10":109,"f11":103,"f12":111
    ]

    // Names other tools and other systems use, and symbols that need Shift.
    static let aliases = [
        "esc":"escape","pageup":"page_up","prior":"page_up","pagedown":"page_down","next":"page_down",
        "arrowup":"up","arrowdown":"down","arrowleft":"left","arrowright":"right","del":"delete",
        "kp_enter":"return","-":"minus","=":"equal","/":"slash",".":"period",",":"comma"
    ]
    static let shifted = [
        "plus":"equal","underscore":"minus","question":"slash","colon":"semicolon","quotedbl":"apostrophe",
        "less":"comma","greater":"period","bar":"backslash","asciitilde":"grave","braceleft":"bracketleft",
        "braceright":"bracketright","exclam":"1","at":"2","numbersign":"3","dollar":"4","percent":"5",
        "asciicircum":"6","ampersand":"7","asterisk":"8","parenleft":"9","parenright":"0"
    ]

    static func chord(_ name: String) throws -> (CGKeyCode, CGEventFlags) {
        var keys = name.components(separatedBy: "+")
        let given = keys.popLast() ?? ""
        // A capital alone is the capital. Ctrl+A means the A key.
        let capital = keys.isEmpty && given.count == 1 && given != given.lowercased()
        var last = given.lowercased()
        last = aliases[last] ?? last
        let symbol = shifted[last]
        guard let code = codes[symbol ?? last] else {
            throw Refusal("Unknown key \(given.prefix(20)). Use names such as Return, Page_Down, F5, minus or primary+s.")
        }
        keys = keys.map { $0.lowercased() }
        var flags: CGEventFlags = capital || symbol != nil ? .maskShift : []
        for mod in keys {
            switch mod {
            case "primary", "cmd", "command", "super", "meta": flags.insert(.maskCommand)
            case "ctrl", "control": flags.insert(.maskControl)
            case "shift": flags.insert(.maskShift)
            case "alt", "option": flags.insert(.maskAlternate)
            default: throw Refusal("Unknown modifier")
            }
        }
        // These session and Force Quit chords bypass the focused target.
        if (last == "q" && flags.contains(.maskCommand) &&
            (flags.contains(.maskShift) || flags.contains(.maskControl))) ||
           (last == "escape" && flags.contains([.maskCommand, .maskAlternate])) {
            throw Refusal("System shortcut outside the focused target")
        }
        return (code, flags)
    }

    // Validate the entire line before sending any part of it. Each event
    // carries whole extended grapheme clusters, measured in UTF-16 units.
    static func chunks(_ text: String) throws -> [[UInt16]] {
        guard !text.isEmpty, !text.unicodeScalars.contains(where: {
            $0.properties.generalCategory == .control || CharacterSet.newlines.contains($0)
        }) else { throw Refusal("Insert requires one printable line") }
        var chunks: [[UInt16]] = []
        var chunk: [UInt16] = []
        for character in text {
            let units = String(character).utf16
            guard units.count <= 16 else { throw Refusal("Character exceeds one keyboard event") }
            if chunk.count + units.count > 16 {
                chunks.append(chunk)
                chunk = []
            }
            chunk.append(contentsOf: units)
        }
        chunks.append(chunk)
        return chunks
    }

    // Not where the hardware's events come in, `cghidEventTap`: what is posted there counts as the
    // use of a keyboard or mouse, so nobody could tell that a person took over.
    static func post(_ event: CGEvent) { event.post(tap: .cgSessionEventTap) }

    static func tap(_ code: CGKeyCode, _ flags: CGEventFlags = [], text: [UInt16]? = nil) throws {
        guard let down = CGEvent(keyboardEventSource: nil, virtualKey: code, keyDown: true),
              let up = CGEvent(keyboardEventSource: nil, virtualKey: code, keyDown: false) else {
            throw CocoaError(.featureUnsupported)
        }
        for event in [down, up] {
            event.flags = flags
            if let text { event.keyboardSetUnicodeString(stringLength: text.count, unicodeString: text) }
            Self.post(event)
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
        let initial = try surface()
        let before = foreground(initial.windows)
        let focus = focusedElement()
        let end = min(requestDeadline, .now + .seconds(2))
        let content = try await boundedCapture(until: end) {
            try await SCShareableContent.excludingDesktopWindows(false, onScreenWindowsOnly: true)
        }
        guard let display = content.displays.first(where: { $0.displayID == CGMainDisplayID() }),
              display.width > 0, display.height > 0 else { throw Refusal("No main display") }
        let filter = SCContentFilter(display: display, excludingWindows: [])
        let config = SCStreamConfiguration()
        // Up to the pixels of a Retina display, not just its points.
        let sharpest = Double(filter.pointPixelScale)
        let scale = min(sharpest, Double(edge) / Double(max(display.width, display.height)))
        config.width = max(1, Int((Double(display.width) * scale).rounded()))
        config.height = max(1, Int((Double(display.height) * scale).rounded()))
        config.showsCursor = false
        let image = try await boundedCapture(until: end) {
            try await SCScreenshotManager.captureImage(contentFilter: filter, configuration: config)
        }
        guard same(before, foreground(try surface().windows)), owner == regularOwner else {
            throw Refusal("Focus changed during capture")
        }
        return Frame(token: "f\(UInt32.random(in: 10000000...99999999))", front: before, focus: focus,
                     display: display.displayID, native: display.frame, image: image, desktopOwner: owner,
                     stack: initial.stack, moving: moving)
    }

    func snapshot(_ args: Object, _ extra: Object = [:]) async throws -> Object {
        frame = nil
        let next = try await capture(args["size"] as? Int ?? policy["image_size"] as? Int ?? 1600)
        let bitmap = NSBitmapImageRep(cgImage: next.image)
        guard let data = bitmap.representation(using: .jpeg, properties: [.compressionFactor: 0.86]),
              data.count <= 3 * 1024 * 1024 else { throw Refusal("Frame too large. Request a smaller size.") }
        frame = next
        lastFront = next.front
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
        await events.settle(since: beforeInput, milliseconds: 140)
        var facts: Object = ["input_sent": false]
        facts["requested_button"] = button
        var result = try await snapshot([:], facts)
        result["reason"] = "changed"
        result["detail"] = button.map { "Frame or focus changed. No \($0) click sent." }
            ?? "Frame or focus changed. No input sent."
        return result
    }

    func insert(_ text: String, submit: Bool, notes: Object = [:], focused: () -> Bool,
                post: (CGKeyCode, [UInt16]?) throws -> Void) async throws -> Object {
        let chunks = try Keyboard.chunks(text)
        var sent = 0
        func stopped(_ reason: String, _ why: String) -> Object {
            var facts = notes
            facts["characters_sent"] = sent
            facts["submitted"] = false
            facts["input_sent"] = sent > 0
            if sent > 0 { facts["sent"] = "insert" }
            if reason == "bound", images { facts["capture_skipped"] = "deadline" }
            let detail = "\(why) \(sent) of \(text.count) characters sent." + (submit ? " Return withheld." : "")
            return reply(facts, reason, detail)
        }
        // Return is a separate event, subject to the same deadline and
        // focus check. An AX probe itself can cross the deadline.
        for index in 0..<(chunks.count + (submit ? 1 : 0)) {
            let enter = index == chunks.count
            if enter { await events.settle(since: beforeInput, milliseconds: 90) }
            let ready = ContinuousClock.now < requestDeadline && focused()
            guard .now < requestDeadline else { return stopped("bound", "Insert deadline reached.") }
            guard ready else {
                if sent == 0 { return try await changed() }
                return stopped("changed", "Focus changed.")
            }
            guard !gone() else { return stopped("bound", "Nobody waits any more.") }
            do {
                if enter {
                    beforeInput = events.revision
                    try post(36, nil)
                } else {
                    let units = chunks[index]
                    try post(0, units)
                    sent += String(decoding: units, as: UTF16.self).count
                }
            } catch { return stopped("error", "Could not create keyboard event.") }
        }
        var facts = notes
        facts["sent"] = "insert"
        facts["characters_sent"] = sent
        facts["submitted"] = submit
        return await after(facts)
    }

    func input(_ cmd: String, _ args: Object) async throws -> Object {
        guard images && CGPreflightScreenCaptureAccess() && CGPreflightPostEventAccess() && AXIsProcessTrusted() else {
            throw Refusal("Input requires Accessibility, Screen Recording and images enabled")
        }
        let requested = cmd == "click" ? (args["button"] as? String ?? "left") : nil
        guard let previous = frame, previous.token == args["frame"] as? String else {
            return try await changed(button: requested)
        }
        // A name that is no key must not cost the frame.
        var enter = args["submit"] as? Bool == true
        if cmd == "key" { enter = try Keyboard.chord(args["key"] as? String ?? "") == (36, []) }
        if cmd == "insert" { _ = try Keyboard.chunks(args["text"] as? String ?? "") }
        reset()
        let next = try await capture(max(previous.image.width, previous.image.height))
        let typing = ["key", "page", "insert"].contains(cmd)
        if typing, let window = previous.front?.rect, !window.intersects(previous.native) {
            throw Refusal("The focused window is on a display that is not captured. Move it to the main one.")
        }
        // Return can press a dialog's default button, so it needs the whole window as it was.
        let still = typing
            ? previous.matches(next, typingIn: enter ? nil : previous.focus.flatMap(frameOf))
            : previous.matches(next, at: try previous.point(args))
        guard still || moving && previous.sameWindow(as: next) else { return try await changed(button: requested) }
        let notes: Object = still ? [:] : ["target_changed": true]
        var facts = notes
        facts["sent"] = cmd
        // A regular app can own the desktop while all windows are closed.
        // Permit a mouse action only if the same app still owns it.
        guard previous.front != nil || (previous.desktopOwner != nil && previous.desktopOwner == regularOwner) else {
            throw Refusal("No focused application window. Check for a system prompt or launch an app.")
        }
        func focused() -> Bool {
            guard let front = previous.front, same(try? current(), front), .now < requestDeadline else { return false }
            guard let old = previous.focus else {
                // The whole window was as it is in the picture then, unless the policy has `moving_screen`.
                // Nothing names what the keys go to, so no other window may have come that could take them.
                return nothingFocused(in: front.pid) && (try? surface())?.stack.same(as: previous.stack) == true &&
                    .now < requestDeadline
            }
            guard let now = focusedElement(), CFEqual(old, now),
                  .now < requestDeadline, !secure(now) else { return false }
            var pid: pid_t = 0
            return AXUIElementGetPid(now, &pid) == .success && pid == front.pid
        }
        if ["key", "page"].contains(cmd), !focused() { return try await changed() }
        let live = try surface()
        let rows = try live.checked()
        if !typing { try protected.check(at: previous.point(args)) }
        else if let front = previous.front { try protected.check(front.pid) }
        guard .now < requestDeadline, !gone() else {
            return reply(["input_sent": false], "bound", "Nobody waits any more, or the deadline was reached. No input sent.")
        }
        beforeInput = events.revision
        switch cmd {
        case "key", "page":
            let name = cmd == "page" ? ((args["direction"] as? String) == "up" ? "page_up" : "page_down")
                                     : args["key"] as? String ?? ""
            let (code, flags) = try Keyboard.chord(name)
            try Keyboard.tap(code, flags)
        case "insert":
            return try await insert(args["text"] as? String ?? "", submit: args["submit"] as? Bool == true,
                                    notes: notes, focused: focused) { code, units in
                try Keyboard.tap(code, text: units)
            }
        default:
            let pt = try previous.point(args)
            let stack = try previous.stack.covering(pt)
            guard same(foreground(rows), previous.front), regularOwner == previous.desktopOwner,
                  try next.stack.covering(pt) == stack, try live.stack.covering(pt) == stack else {
                return try await changed(button: requested)
            }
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
                let twice = args["double"] as? Bool == true
                facts["button"] = button
                // Allocate both button pairs before posting anything. A second
                // click also needs the same window (or empty desktop owner).
                let pairs = try (1...(twice ? 2 : 1)).map { _ in try [event(down), event(up)] }
                for (index, pair) in pairs.enumerated() {
                    if index > 0 {
                        guard let latest = try? surface(), let rows = try? latest.checked(),
                              same(foreground(rows), previous.front), regularOwner == previous.desktopOwner,
                              (try? latest.stack.covering(pt)) == stack, (try? protected.check(at: pt)) != nil,
                              !gone() else {
                            facts["double"] = false
                            return reply(facts, "changed",
                                         "Target changed after first click. Second click withheld.")
                        }
                    }
                    for e in pair {
                        e.setIntegerValueField(.mouseEventClickState, value: Int64(index + 1))
                        Keyboard.post(e)
                    }
                }
                facts["double"] = twice
                return await after(facts)
            } else if cmd == "move" {
                Keyboard.post(try event(.mouseMoved))
            } else {
                let dir = args["direction"] as? String
                let ticks = Int32(args["ticks"] as? Int ?? 3)
                guard let scroll = CGEvent(scrollWheelEvent2Source: nil, units: .line, wheelCount: 2,
                    wheel1: dir == "up" ? ticks : dir == "down" ? -ticks : 0,
                    wheel2: dir == "left" ? ticks : dir == "right" ? -ticks : 0, wheel3: 0)
                    else { throw CocoaError(.featureUnsupported) }
                Keyboard.post(try event(.mouseMoved))
                scroll.location = pt
                Keyboard.post(scroll)
            }
        }
        return await after(facts)
    }
}
