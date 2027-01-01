// A window with one line of text, which it writes to the file it is given at each change. Return
// adds a line break there. A tint over the whole screen lets every click through. While there is an x in
// the line, a list is open above the window, which takes no keyboard.
import AppKit

final class Line: NSObject, NSApplicationDelegate, NSTextFieldDelegate {
    let field = NSTextField(frame: NSRect(x: 20, y: 120, width: 560, height: 30))
    let window = NSWindow(contentRect: NSRect(x: 200, y: 200, width: 600, height: 300),
                          styleMask: [.titled], backing: .buffered, defer: false)

    let tint = NSWindow(contentRect: NSScreen.main!.frame, styleMask: [.borderless], backing: .buffered, defer: false)
    let list = NSWindow(contentRect: NSRect(x: 220, y: 230, width: 300, height: 60),
                        styleMask: [.borderless], backing: .buffered, defer: false)

    func applicationDidFinishLaunching(_ notification: Notification) {
        tint.isOpaque = false
        tint.backgroundColor = NSColor(white: 0, alpha: 0.1)
        tint.level = .floating
        tint.ignoresMouseEvents = true
        tint.orderFrontRegardless()
        field.delegate = self
        field.target = self
        field.action = #selector(submit)
        window.title = "Line"
        window.contentView!.addSubview(field)
        window.makeKeyAndOrderFront(nil)
        window.makeFirstResponder(field)
        NSApp.activate(ignoringOtherApps: true)
        write(field.stringValue)
    }

    func write(_ text: String) {
        try! text.write(toFile: CommandLine.arguments[1], atomically: true, encoding: .utf8)
    }

    func controlTextDidChange(_ notification: Notification) {
        if field.stringValue.contains("x"), !list.isVisible { window.addChildWindow(list, ordered: .above) }
        write(field.stringValue)
    }

    @objc func submit() {
        window.removeChildWindow(list)
        list.orderOut(nil)
        write(field.stringValue + "\n")
        field.stringValue = ""
    }
}

let line = Line()
NSApplication.shared.setActivationPolicy(.regular)
NSApplication.shared.delegate = line
NSApplication.shared.run()
