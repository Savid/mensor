// A window with one line of text, which it writes to the file it is given at each change. Return
// adds a line break there. A tint over the whole screen lets every click through. While there is an x in
// the line, a list is open above the window, which takes no keyboard. At "moving" a strip in the window
// changes all the time, and so does its title. A click on the strip writes "clicked".
import AppKit

final class Strip: NSView {
    override func acceptsFirstMouse(for event: NSEvent?) -> Bool { true }
    override func mouseDown(with event: NSEvent) { line.write("clicked") }
}

final class Line: NSObject, NSApplicationDelegate, NSTextFieldDelegate {
    let field = NSTextField(frame: NSRect(x: 20, y: 120, width: 560, height: 30))
    let window = NSWindow(contentRect: NSRect(x: 200, y: 200, width: 600, height: 300),
                          styleMask: [.titled], backing: .buffered, defer: false)

    let tint = NSWindow(contentRect: NSScreen.main!.frame, styleMask: [.borderless], backing: .buffered, defer: false)
    let list = NSWindow(contentRect: NSRect(x: 220, y: 230, width: 300, height: 60),
                        styleMask: [.borderless], backing: .buffered, defer: false)
    let strip = Strip(frame: NSRect(x: 20, y: 200, width: 560, height: 60))
    var ticks = 0

    func move() {
        ticks += 1
        let moving = field.stringValue == "moving"
        // Each time a colour far from the last one.
        strip.layer!.backgroundColor = NSColor(hue: moving ? CGFloat(ticks * 19 % 50) / 50 : 0, saturation: 1,
                                               brightness: 1, alpha: 1).cgColor
        window.title = moving ? "Line \(ticks)" : "Line"
    }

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
        strip.wantsLayer = true
        window.contentView!.addSubview(strip)
        move()
        Timer.scheduledTimer(withTimeInterval: 0.02, repeats: true) { _ in line.move() }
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
