#if TESTING
import AppKit

@main
struct Tests {
    static func expectRefusal(_ operation: () async throws -> Void) async throws {
        do { try await operation() } catch is Refusal { return }
        fatalError("Operation should have been refused")
    }

    @MainActor static func main() async throws {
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
        readOnly.frame = first
        readOnly.reset()
        precondition(readOnly.frame == nil)
        print("PASS macOS policy, key mapping, scaled coordinates, frame checks and lease reset")
    }
}
#endif
