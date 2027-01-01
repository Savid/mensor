// An application that takes a while to start. As `org.example.behind` it cannot come to the front, and as
// `org.example.asks` macOS asks a person something meanwhile. Two others want to control Finder, and say in their title
// whether they may.
import AppKit

final class Slow: NSObject, NSApplicationDelegate {
    let window = NSWindow(contentRect: NSRect(x: 100, y: 100, width: 400, height: 200),
                          styleMask: [.titled], backing: .buffered, defer: false)

    func applicationDidFinishLaunching(_ notification: Notification) {
        window.makeKeyAndOrderFront(nil)
        guard let name = wants else { return }
        DispatchQueue.global().async {
            var error: NSDictionary?
            _ = NSAppleScript(source: "tell application \"Finder\" to get name of startup disk")!.executeAndReturnError(&error)
            DispatchQueue.main.async { self.window.title = "\(name): \(error == nil ? "allowed" : "refused")" }
        }
    }
}

let id = Bundle.main.bundleIdentifier
let wants = id == "org.example.wants" ? "Wants" : id == "org.example.needs" ? "Needs" : nil
if id == "org.example.asks" { _ = AXIsProcessTrustedWithOptions(["AXTrustedCheckOptionPrompt": true] as CFDictionary) }
if wants == nil { sleep(5) }
let app = NSApplication.shared
let slow = Slow()
app.setActivationPolicy(id == "org.example.behind" ? .prohibited : .regular)
app.delegate = slow
app.run()
