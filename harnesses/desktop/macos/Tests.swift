#if TESTING
import AppKit
import CoreVideo

@main
struct Tests {
    static func expectRefusal(_ operation: () async throws -> Void) async throws {
        do { try await operation() } catch is Refusal { return }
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
        precondition(Document.webURL(URL(string: "file:///tmp/x")) == nil)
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

    static func checkClickCycles() {
        func click(_ button: String) -> ClickCycles.Target {
            .init(display: 1, source: nil, point: CGPoint(x: 100, y: 120), button: button, double: false)
        }
        var cycles = ClickCycles()
        let left = click("left")
        for _ in 0..<4 {
            cycles.clicked(left)
            cycles.observed(nil)
            cycles.closed(["unrelated"])
        }
        for id in ["w1", "w2"] {
            precondition(!cycles.blocked(left))
            cycles.clicked(left)
            cycles.observed(id)
            cycles.observed(id)
            cycles.closed([id])
        }
        precondition(cycles.blocked(left) && !cycles.blocked(click("right")))
        cycles.clicked(click("right"))
        precondition(!cycles.blocked(left))
    }

    @MainActor static func main() async throws {
        precondition(SystemPanel.protected("com.apple.UserNotificationCenter"))
        precondition(SystemPanel.protected("SecurityAgent"))
        precondition(!SystemPanel.protected("com.apple.notificationcenterui"))
        let blocked = Surface(panel: SystemPanel(owner: "SecurityAgent"))
        do {
            _ = try blocked.checked()
            fatalError("A system panel remains protected even without an app window")
        } catch is SystemPanel {}
        let example = Window(pid: 1, number: 1, app: "test", title: "", rect: .zero)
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
        try await expectRefusal { _ = try Desktop.resolveApp("Viewer", in: apps) }
        try await expectRefusal { _ = try Desktop.resolveApp("Missing", in: apps) }
        let explicit = try Desktop.resolveApp("lab.Viewer", in: apps)
        precondition(explicit == "lab.Viewer")
        let root = URL(string: "https://example.test/?a=1#top")!
        precondition(Document.sameDestination(root, URL(string: "https://example.test?a=1#top")!))
        for other in ["https://example.test/?a=2#top", "https://example.test/?a=1",
                      "https://example.test/news?a=1#top", "https://other.test/?a=1#top"] {
            precondition(!Document.sameDestination(root, URL(string: other)!))
        }
        checkClickCycles()
        await checkObservation()
        checkDocument()
        // None of these requests may inspect or control a real desktop.
        let readOnly = Desktop(["read_only": true, "no_images": true, "launch_installed": true])
        for cmd in ["insert", "click", "activate", "focus", "close", "launch", "navigate", "screenshot"] {
            try await expectRefusal {
                _ = try await readOnly.handle(["cmd": cmd, "args": ["app": "com.apple.TextEdit"]])
            }
        }
        precondition(readOnly.installed().isEmpty)
        let writable = Desktop([:])
        try await expectRefusal { _ = try await writable.closeWindows(["windows": ["unseen"]]) }
        writable.closeable.insert("w1")
        try await expectRefusal { _ = try await writable.closeWindows(["windows": ["w1","w1"]]) }
        writable.reset()
        precondition(writable.closeable.isEmpty)
        let restricted = Desktop(["allow": ["Example"]])
        try await expectRefusal { _ = try await restricted.handle(["cmd": "state", "args": Object()]) }
        let keyboard = try Keyboard.chord("primary+shift+s")
        precondition(keyboard.0 == 1 && keyboard.1 == [.maskShift, .maskCommand])
        try await expectRefusal { _ = try Keyboard.chord("unknown+a") }
        let space = CGColorSpaceCreateDeviceRGB()
        let context = CGContext(data: nil, width: 320, height: 180, bitsPerComponent: 8, bytesPerRow: 1280,
                                space: space, bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue)!
        let native = CGRect(x: 10, y: 20, width: 1280, height: 720)
        func makeFrame(_ display: CGDirectDisplayID) -> Frame {
            Frame(token: "f1", front: nil, focus: nil, display: display, native: native, image: context.makeImage()!)
        }
        let first = makeFrame(1)
        let point = try first.point(["x": 0, "y": 0])
        precondition(point.x == 12 && point.y == 22)
        try await expectRefusal { _ = try first.point(["x": 320, "y": 0]) }
        precondition(first.matches(makeFrame(1)) && !first.matches(makeFrame(2)))
        var changedOwner = makeFrame(1)
        changedOwner.desktopOwner = 2
        precondition(!first.matches(changedOwner))
        context.setFillColor(red: 1, green: 0, blue: 0, alpha: 1)
        context.fill(CGRect(x: 0, y: 0, width: 1, height: 1))
        precondition(!first.matches(makeFrame(1)))
        let target = Window(pid: 1, number: 1, app: "test", title: "", rect: native)
        func wheelFrame(_ image: CGImage, _ front: Window = target) -> Frame {
            Frame(token: "wheel", front: front, focus: nil, display: 1, native: native, image: image)
        }
        let initial = wheelFrame(first.image)
        let middle = CGPoint(x: native.midX, y: native.midY)
        let changed = wheelFrame(context.makeImage()!)
        precondition(!initial.matches(changed))
        precondition(initial.matches(changed, scrollAt: middle))
        precondition(!initial.matches(changed, scrollAt: CGPoint(x: native.minX + 1, y: native.maxY - 1)))
        precondition(!first.matches(makeFrame(1), scrollAt: middle))
        precondition(!initial.matches(wheelFrame(changed.image, example), scrollAt: middle))
        context.fill(CGRect(x: 1, y: 1, width: 20, height: 20))
        precondition(!initial.matches(wheelFrame(context.makeImage()!), scrollAt: middle))
        readOnly.frame = first
        readOnly.reset()
        precondition(readOnly.frame == nil)
        print("PASS macOS policy, input, frames, document bindings, change signals and lease reset")
    }
}
#endif
