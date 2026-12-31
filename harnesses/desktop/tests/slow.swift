// An application that takes a while to start, and as `org.example.behind` one that cannot come to the front.
import AppKit

final class Slow: NSObject, NSApplicationDelegate {
    let window = NSWindow(contentRect: NSRect(x: 100, y: 100, width: 400, height: 200),
                          styleMask: [.titled], backing: .buffered, defer: false)

    func applicationDidFinishLaunching(_ notification: Notification) { window.makeKeyAndOrderFront(nil) }
}

sleep(3)
let app = NSApplication.shared
let slow = Slow()
app.setActivationPolicy(Bundle.main.bundleIdentifier == "org.example.behind" ? .prohibited : .regular)
app.delegate = slow
app.run()
