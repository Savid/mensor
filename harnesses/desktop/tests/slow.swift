// An application that takes a while to start. As `org.example.behind` it cannot come to the front, and as
// `org.example.asks` macOS asks a person something meanwhile.
import AppKit

final class Slow: NSObject, NSApplicationDelegate {
    let window = NSWindow(contentRect: NSRect(x: 100, y: 100, width: 400, height: 200),
                          styleMask: [.titled], backing: .buffered, defer: false)

    func applicationDidFinishLaunching(_ notification: Notification) { window.makeKeyAndOrderFront(nil) }
}

let id = Bundle.main.bundleIdentifier
if id == "org.example.asks" { _ = AXIsProcessTrustedWithOptions(["AXTrustedCheckOptionPrompt": true] as CFDictionary) }
sleep(5)
let app = NSApplication.shared
let slow = Slow()
app.setActivationPolicy(id == "org.example.behind" ? .prohibited : .regular)
app.delegate = slow
app.run()
