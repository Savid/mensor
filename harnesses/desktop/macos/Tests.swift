#if TESTING
import AppKit
import CoreVideo

@main
struct Tests {
    @MainActor static func expectRefusal(_ expected: String, _ operation: () async throws -> Void) async throws {
        do { try await operation() } catch let refusal as Refusal {
            precondition(refusal.message == expected, "Unexpected refusal: \(refusal.message)")
            return
        }
        fatalError("Operation should have been refused")
    }

    @MainActor static func checkObservation() async {
        let monitor = Observation()
        let before = monitor.revision
        monitor.signal()
        await monitor.next(since: before, until: .now + .milliseconds(10))
        precondition(monitor.revision == before + 1)
        let revision = monitor.revision
        Task { monitor.signal() }
        await monitor.next(since: revision, until: .now + .milliseconds(100))
        precondition(monitor.revision == revision + 1)
        await monitor.next(since: monitor.revision, until: .now + .milliseconds(5))
        precondition(monitor.revision == revision + 1)

        var buffer: CVPixelBuffer?
        precondition(CVPixelBufferCreate(nil, 3, 2, kCVPixelFormatType_32BGRA, nil, &buffer) == kCVReturnSuccess)
        let pixels = buffer!
        func paint(_ offset: Int) {
            CVPixelBufferLockBaseAddress(pixels, [])
            let base = CVPixelBufferGetBaseAddress(pixels)!
            base.storeBytes(of: UInt8(123), toByteOffset: offset, as: UInt8.self)
            CVPixelBufferUnlockBaseAddress(pixels, [])
        }
        paint(0)
        let first = Preview.fingerprint(pixels)
        if CVPixelBufferGetBytesPerRow(pixels) > 12 { paint(12) }
        precondition(first != nil && first == Preview.fingerprint(pixels))
        CVPixelBufferLockBaseAddress(pixels, [])
        CVPixelBufferGetBaseAddress(pixels)!.storeBytes(of: UInt8(0), as: UInt8.self)
        CVPixelBufferUnlockBaseAddress(pixels, [])
        precondition(first != Preview.fingerprint(pixels))
    }

    @MainActor static func checkDocument() {
        let url = URL(string: "https://example.test/news?private=yes#part")!
        precondition(Document.displayURL(url) == "https://example.test/news")
        precondition(Document.webURL(url) == url)
        let file = URL(string: "file:///tmp/a%20page.html")!
        precondition(Document.webURL(file) == nil && Document.webURL(file, files: true) == file)
        precondition(Document.webURL(URL(string: "file://server/share"), files: true) == nil)
        precondition(Document.webURL(URL(string: "https://user@example.test")) == nil)
        precondition(Document.text("  Hello\n  there ") == "Hello there")
        // Construct inert handles without querying any running application.
        let root = AXUIElementCreateApplication(0)
        let window = Window(pid: 0, number: 1, app: "fixture", title: "Test", rect: .zero)
        var doc = Document(root: root, url: url, window: window)
        let link = WebLink(node: root, label: "Story", destination: url, rect: .zero)
        let partial = WebLink(node: root, label: "Test", destination: url,
                              rect: CGRect(x: 10, y: 20, width: 100, height: 140))
        let points = partial.hitPoints
        precondition(points.allSatisfy { partial.rect.contains($0) })
        precondition(points.contains { $0.y > 140 } && points.contains { $0.y < 40 })
        doc.links = [link]
        doc.lines = ["Visible text"]
        precondition(doc.contains("Story", readText: false))
        precondition(doc.contains("Visible", readText: true) && !doc.contains("Visible", readText: false))
        precondition(link.matches(link))
        precondition(!link.matches(WebLink(node: root, label: "Story",
                                          destination: URL(string: "https://example.test/news")!, rect: .zero)))
        let desktop = Desktop([:])
        desktop.links = ["l1": link]
        desktop.observedDocument = doc
        desktop.reset()
        precondition(desktop.links.isEmpty && desktop.observedDocument == nil)
    }

    @MainActor static func checkInput() async throws {
        for key in ["alt+shift+cmd+q", "primary+shift+q", "ctrl+command+q", "super+option+escape", "cmd+alt+Esc"] {
            try await expectRefusal("System shortcut outside the focused target") { _ = try Keyboard.chord(key) }
        }
        let text = String(repeating: "a", count: 15) + "👩‍💻e\u{301}"
        let chunks = try Keyboard.chunks(text)
        precondition(chunks.count == 2 && chunks[0].count == 15 && chunks.flatMap { $0 } == Array(text.utf16))
        try await expectRefusal("Character exceeds one keyboard event") {
            _ = try Keyboard.chunks("e" + String(repeating: "\u{301}", count: 16))
        }
        let desktop = Desktop([:])
        desktop.gone = { false }
        var posted = 0
        let partial = try await desktop.insert(String(repeating: "x", count: 17), submit: true, focused: { true }) { _, units in
            precondition(units?.count == 16)
            posted += 1
            desktop.requestDeadline = .now
        }
        let counts = partial["facts"] as! Object
        precondition(partial["reason"] as? String == "bound" && posted == 1)
        precondition(counts["characters_sent"] as? Int == 16 && counts["submitted"] as? Bool == false)
        precondition(counts["capture_skipped"] as? String == "deadline")
        let complete = await desktop.after(["sent": "insert", "characters_sent": 16])
        let facts = complete["facts"] as! Object
        precondition(facts["capture_skipped"] as? String == "deadline" && facts["capture_failed"] == nil)
        precondition(facts["characters_sent"] as? Int == 16 && complete["image"] == nil)
        desktop.requestDeadline = .now + .seconds(2)
        let changed = try await desktop.insert("A", submit: true, focused: { posted == 1 }) { _, units in
            precondition(units != nil)
            posted += 1
        }
        precondition(changed["reason"] as? String == "changed" && posted == 2)
        desktop.gone = { posted == 4 }
        let left = try await desktop.insert(String(repeating: "x", count: 100), submit: true, focused: { true }) { _, units in
            precondition(units?.count == 16)
            posted += 1
        }
        let typed = left["facts"] as! Object
        precondition(left["reason"] as? String == "bound" && posted == 4)
        precondition(typed["characters_sent"] as? Int == 32 && typed["submitted"] as? Bool == false)
        do {
            _ = try await boundedCapture(until: .now + .milliseconds(10)) {
                try await Task.sleep(for: .seconds(2))
                return true
            }
            fatalError("Capture exceeded its deadline")
        } catch is CaptureTimeout {}
    }

    @MainActor static func checkWindowLayers() async throws {
        func row(_ number: UInt32, _ level: Int, _ rect: CGRect) -> Object {
            [kCGWindowOwnerPID as String: pid_t(number),
             kCGWindowNumber as String: number,
             kCGWindowLayer as String: level,
             kCGWindowBounds as String: rect.dictionaryRepresentation]
        }
        let target = CGPoint(x: 40, y: 60)
        let bounds = CGRect(x: 0, y: 0, width: 100, height: 100)
        let front = row(1, 0, bounds)
        let overlay = row(2, 5, bounds)
        let other = row(3, 7, bounds.offsetBy(dx: 110, dy: 0))
        func layers(_ rows: [Object]) throws -> [PointerStack.Layer] {
            try Desktop.decodeSurface(rows) { _ in "fixture" }.stack.covering(target)
        }
        let initial = try layers([front])
        let distant = try layers([other, front])
        let covered = try layers([overlay, front])
        let reordered = try layers([front, overlay])
        precondition(initial.count == 1 && initial == distant)
        precondition(covered.count == 2 && covered != initial && reordered != covered)
        try await expectRefusal("Incomplete WindowServer layer list") {
            _ = try layers(Array(repeating: other, count: 513))
        }
        for owner in ["com.apple.loginwindow", "loginwindow", "SecurityAgent", "com.apple.UserNotificationCenter"] {
            let blocked = Desktop.decodeSurface([overlay, front]) { $0 == 2 ? owner : "fixture" }
            do {
                _ = try blocked.checked()
                fatalError("A non-app layer belonging to a system panel must block input")
            } catch let panel as SystemPanel {
                precondition(panel.owner == owner && blocked.windows.count == 1)
            }
        }
        // With `system_windows` they stop nothing and are windows too. One for a person alone is told of first.
        let opened = Desktop.decodeSurface([overlay, other, front], open: true) {
            [2: "SecurityAgent", 3: "com.apple.UserNotificationCenter"][$0] ?? "fixture"
        }
        let shown = try opened.checked()
        precondition(shown.count == 3 && opened.panel?.owner == "SecurityAgent" && opened.panel?.personal == true)
        precondition(!SystemPanel(owner: "com.apple.UserNotificationCenter").personal)
        // A program without an ID or a name of its own goes by its window's.
        let nameless = overlay.merging([kCGWindowOwnerName as String: "SecurityAgent"]) { _, name in name }
        let panel = Desktop.decodeSurface([nameless, front], open: true) { $0 == 2 ? "" : "fixture" }.panel
        precondition(panel?.owner == "SecurityAgent" && panel?.personal == true && SystemPanel(owner: "").personal)
        // The login and lock window stops everything all the same, whatever else is there.
        for rows in [[overlay, other, front], [other, overlay, front]] {
            let locked = Desktop.decodeSurface(rows, open: true) { [2: "com.apple.loginwindow", 3: "SecurityAgent"][$0] ?? "fixture" }
            precondition(locked.guarding?.owner == "com.apple.loginwindow" && (try? locked.checked()) == nil)
        }
        precondition(Desktop(["system_windows": true]).protected.open && !Desktop([:]).protected.open)
        func refused(_ app: String?, _ program: String, regular: Bool) -> Bool {
            Protected.why(app: app, program: program, regular: regular) != nil
        }
        precondition(refused("com.apple.systempreferences", "/System/Applications/System Settings.app/Contents/MacOS/System Settings", regular: true))
        precondition(refused(nil, "/System/Library/CoreServices/NewPrompt.app/Contents/MacOS/NewPrompt", regular: false))
        precondition(refused(nil, "/System/Library/CoreServices/NotificationCenter.app/Contents/MacOS/NotificationCenter", regular: false))
        precondition(!refused("com.apple.dock", "/System/Library/CoreServices/Dock.app/Contents/MacOS/Dock", regular: false))
        precondition(refused(nil, "", regular: true))
        precondition(!refused("com.apple.TextEdit", "/System/Applications/TextEdit.app/Contents/MacOS/TextEdit", regular: true))
        precondition(!refused("org.example.menu", "/Applications/Menu.app/Contents/MacOS/Menu", regular: false))
        let allowed = Desktop.decodeSurface([overlay, front]) { $0 == 2 ? "com.apple.notificationcenterui" : "fixture" }
        let windows = try allowed.checked()
        precondition(windows.count == 1)
    }

    @MainActor static func checkWorkspace() async throws {
        let example = Window(pid: 1, number: 1, app: "test", title: "", rect: .zero)
        let list = Window(pid: 1, number: 2, app: "test", title: "", rect: CGRect(x: 5, y: 5, width: 50, height: 20))
        precondition(Desktop.front([list, example], keyboard: example.rect) == example)
        precondition(Desktop.front([list, example], keyboard: list.rect) == list)
        precondition(Desktop.front([list, example], keyboard: nil) == list)
        precondition(Desktop.front([list, example], keyboard: CGRect(x: 1, y: 1, width: 1, height: 1)) == list)
        let open = WorkspaceView(windows: [example], running: [1: "test"], focused: example.id)
        let closed = WorkspaceView(windows: [], running: open.running, focused: nil)
        let quit = WorkspaceView(windows: [], running: [:], focused: nil)
        precondition(closed.changes(from: open)["apps_exited"] == nil)
        precondition(closed.changes(from: open)["windows_disappeared"] as? [String] == [example.id])
        precondition(quit.changes(from: closed)["apps_exited"] as? [String] == ["test"])
        var apps = ["lab.Viewer": URL(fileURLWithPath: "/Applications/Viewer.app")]
        let resolved = try Desktop.resolveApp("viewer", in: apps)
        precondition(resolved == "lab.Viewer")
        apps["other.Viewer"] = URL(fileURLWithPath: "/Other/Viewer.app")
        try await expectRefusal("Ambiguous app name. Expected a bundle ID from apps.") { _ = try Desktop.resolveApp("Viewer", in: apps) }
        try await expectRefusal("Unknown or disallowed app. Expected an ID from apps.") { _ = try Desktop.resolveApp("Missing", in: apps) }
        let explicit = try Desktop.resolveApp("lab.Viewer", in: apps)
        precondition(explicit == "lab.Viewer")
        let page = "file:///tmp/a%20page.html"
        let site = try Document.address("example.test/news", files: false), opened = try Document.address(page, files: true)
        precondition(site.absoluteString == "https://example.test/news" && opened.absoluteString == page)
        for text in [page, "https://user:word@example.test", "javascript://x", "https://"] {
            try await expectRefusal("Expected an HTTP(S) URL without credentials") { _ = try Document.address(text, files: false) }
        }
        for text in ["/tmp/page.html", "file://server/share", "file:///tmp/a page", "file:///tmp\\x"] {
            try await expectRefusal("Expected an HTTP(S) URL without credentials, or file:/// and a whole path, with %20 for a space") {
                _ = try Document.address(text, files: true)
            }
        }
        let root = URL(string: "https://example.test/?a=1#top")!
        precondition(Document.sameDestination(root, URL(string: "https://example.test?a=1#top")!))
        for other in ["https://example.test/?a=2#top", "https://example.test/?a=1",
                      "https://example.test/news?a=1#top", "https://other.test/?a=1#top"] {
            precondition(!Document.sameDestination(root, URL(string: other)!))
        }
    }

    @MainActor static func checkPolicy() async throws {
        precondition(subroleValue(.cannotComplete, nil) == nil && subroleValue(.success, nil) == nil)
        precondition(subroleValue(.attributeUnsupported, nil) == "")
        precondition(subroleValue(.success, "AXSecureTextField") == "AXSecureTextField")
        let pressed = try acknowledged(.success)
        let uncertain = try acknowledged(.cannotComplete)
        precondition(pressed && !uncertain)
        // None of these requests may inspect or control a real desktop.
        let readOnly = Desktop(["read_only": true, "no_images": true, "launch_installed": true])
        for cmd in ["insert", "click", "activate", "focus", "close", "launch", "navigate", "screenshot"] {
            try await expectRefusal(cmd == "screenshot" ? "Images disabled" : "Read-only session") {
                _ = try await readOnly.handle(["cmd": cmd, "args": ["app": "com.apple.TextEdit"]])
            }
        }
        precondition(readOnly.installed().isEmpty)
        let writable = Desktop([:])
        try await expectRefusal("Expected distinct closeable window IDs from state") { _ = try await writable.closeWindows(["windows": ["unseen"]]) }
        writable.closeable["w1"] = AXUIElementCreateApplication(0)
        try await expectRefusal("Expected distinct closeable window IDs from state") { _ = try await writable.closeWindows(["windows": ["w1","w1"]]) }
        writable.reset()
        precondition(writable.closeable.isEmpty)
        let restricted = Desktop(["allow": ["Example"]])
        try await expectRefusal("AT-SPI application restrictions are unavailable on macOS") { _ = try await restricted.handle(["cmd": "state", "args": Object()]) }
        let keyboard = try Keyboard.chord("primary+shift+s")
        precondition(keyboard.0 == 1 && keyboard.1 == [.maskShift, .maskCommand])
        let named = try ["PageDown", "F5", "plus", "A", "ctrl+A"].map(Keyboard.chord)
        precondition(named.map(\.0) == [121, 96, 24, 0, 0])
        precondition(named.map(\.1) == [[], [], .maskShift, .maskShift, .maskControl])
        try await expectRefusal("Unknown modifier") { _ = try Keyboard.chord("unknown+a") }
    }

    @MainActor static func checkFrames() async throws {
        let space = CGColorSpaceCreateDeviceRGB()
        let context = CGContext(data: nil, width: 320, height: 180, bitsPerComponent: 8, bytesPerRow: 1280,
                                space: space, bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue)!
        let native = CGRect(x: 10, y: 20, width: 1280, height: 720)
        func makeFrame(_ display: CGDirectDisplayID) -> Frame {
            Frame(token: "f1", front: nil, focus: nil, display: display, native: native, image: context.makeImage()!)
        }
        let first = makeFrame(1)
        let padded = CGContext(data: nil, width: 320, height: 180, bitsPerComponent: 8, bytesPerRow: 1296,
                               space: space, bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue)!
        padded.data!.storeBytes(of: UInt8(42), toByteOffset: 1280, as: UInt8.self)
        let other = Frame(token: "f2", front: nil, focus: nil, display: 1, native: native, image: padded.makeImage()!)
        precondition(other.pixelsChanged(from: first) == false)
        let point = try first.point(["x": 0, "y": 0])
        precondition(point.x == 12 && point.y == 22)
        try await expectRefusal("Point outside the frame") { _ = try first.point(["x": 320, "y": 0]) }
        for named in [AXError.success, .noValue] {
            precondition(nothingFocused(.noValue, application: named, secureInput: false))
            precondition(!nothingFocused(.noValue, application: named, secureInput: true))
            precondition(!nothingFocused(.cannotComplete, application: named, secureInput: false))
            precondition(!nothingFocused(.success, application: named, secureInput: false))
        }
        for named in [AXError.cannotComplete, .attributeUnsupported, .failure, .apiDisabled] {
            precondition(!nothingFocused(.noValue, application: named, secureInput: false))
        }
        let middle = CGPoint(x: native.midX, y: native.midY)
        precondition(first.matches(makeFrame(1), at: middle) && !first.matches(makeFrame(2), at: middle))
        var changedOwner = makeFrame(1)
        changedOwner.desktopOwner = 2
        precondition(!first.matches(changedOwner, at: middle))
        // One image pixel is four screen points. The bottom left corner changes, by two and then by one.
        context.setFillColor(red: 1, green: 0, blue: 0, alpha: 1)
        context.fill(CGRect(x: 0, y: 0, width: 2, height: 2))
        let corner = CGPoint(x: native.minX + 1, y: native.maxY - 1)
        precondition(first.matches(makeFrame(1), at: middle) && !first.matches(makeFrame(1), at: corner))
        context.clear(CGRect(x: 0, y: 0, width: 2, height: 2))
        // A caret beside a click, or right under it, is no change, but another on a tint is.
        context.fill(CGRect(x: 0, y: 0, width: 1, height: 5))
        precondition(first.matches(makeFrame(1), at: corner))
        // What is lower can be a part of a digit or a sign.
        context.clear(CGRect(x: 0, y: 2, width: 1, height: 3))
        precondition(!first.matches(makeFrame(1), at: corner))
        context.setFillColor(red: 0, green: 0, blue: 0, alpha: 0.02)
        context.fill(CGRect(x: 0, y: 0, width: 20, height: 20))
        precondition(!first.matches(makeFrame(1), at: corner))
        context.clear(CGRect(x: 0, y: 0, width: 20, height: 20))
        context.setFillColor(red: 1, green: 0, blue: 0, alpha: 1)
        // A button whose edge comes within 16 points looks as narrow as a caret there.
        context.fill(CGRect(x: 4, y: 0, width: 10, height: 6))
        precondition(!first.matches(makeFrame(1), at: corner))
        context.clear(CGRect(x: 4, y: 0, width: 10, height: 6))
        context.fill(CGRect(x: 0, y: 0, width: 1, height: 1))
        let target = Window(pid: 1, number: 1, app: "test", title: "", rect: native)
        func windowFrame(_ image: CGImage, _ front: Window = target) -> Frame {
            Frame(token: "window", front: front, focus: nil, display: 1, native: native, image: image)
        }
        let initial = windowFrame(first.image)
        let caret = windowFrame(context.makeImage()!)
        precondition(initial.matches(caret, typingIn: native) && initial.matches(caret, typingIn: nil))
        let otherWindow = Window(pid: 2, number: 1, app: "other", title: "", rect: native)
        precondition(!initial.matches(windowFrame(caret.image, otherWindow), typingIn: native))
        // Where the screen may move, its window may be renamed, but not another, elsewhere or on another display.
        precondition(initial.sameWindow(as: caret))
        let renamed = Window(pid: 1, number: 1, app: "test", title: "2", rect: native)
        let resized = Window(pid: 1, number: 1, app: "test", title: "", rect: native.insetBy(dx: 1, dy: 0))
        let second = Window(pid: 1, number: 2, app: "test", title: "", rect: native)
        precondition(!initial.sameWindow(as: windowFrame(caret.image, renamed)))
        var moving = initial
        moving.moving = true
        precondition(moving.sameWindow(as: windowFrame(caret.image, renamed)))
        for other in [resized, second, otherWindow] {
            precondition(!moving.sameWindow(as: windowFrame(caret.image, other)))
        }
        precondition(!moving.sameWindow(as: makeFrame(1)))
        precondition(!moving.sameWindow(as: Frame(token: "window", front: target, focus: nil, display: 2, native: native,
                                                  image: caret.image)))
        // A short prompt is wider than a caret, and two lines are taller.
        for prompt in [CGRect(x: 0, y: 0, width: 6, height: 2), CGRect(x: 0, y: 0, width: 1, height: 10)] {
            context.fill(prompt)
            precondition(!initial.matches(windowFrame(context.makeImage()!), typingIn: native))
            precondition(initial.matches(windowFrame(context.makeImage()!),
                                         typingIn: CGRect(x: native.minX, y: native.minY, width: 1280, height: 400)))
            context.clear(prompt)
        }
        // Two strokes of a letter, no larger than a caret.
        context.fill([CGRect(x: 0, y: 0, width: 1, height: 3), CGRect(x: 2, y: 0, width: 1, height: 3)])
        precondition(!initial.matches(windowFrame(context.makeImage()!), typingIn: native))
        let readOnly = Desktop(["read_only": true])
        readOnly.frame = first
        readOnly.reset()
        precondition(readOnly.frame == nil)
    }

    @MainActor static func main() async throws {
        try await checkWindowLayers()
        try await checkWorkspace()
        try await checkPolicy()
        try await checkFrames()
        try await checkInput()
        await checkObservation()
        checkDocument()
        print("PASS macOS policy, input, frames, document bindings, change signals and lease reset")
    }
}
#endif
