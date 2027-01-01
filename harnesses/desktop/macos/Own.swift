import AppKit
import Darwin

// macOS holds whoever started a program responsible for it: the access is asked for in that
// program's name, and given to all that it runs. This has the helper answer for itself, so that
// the access is tied to its own signature and a program put in its place has none. The two calls
// are in no header of Apple's. LLDB, Chromium and Qt Creator use them too.
enum Own {
    private typealias Responsible = @convention(c) (pid_t) -> pid_t
    private typealias Disclaim = @convention(c) (UnsafeMutablePointer<posix_spawnattr_t?>, Int32) -> Int32

    private static func find(_ name: String) -> UnsafeMutableRawPointer? {
        dlsym(UnsafeMutableRawPointer(bitPattern: -2), name) // RTLD_DEFAULT
    }

    /// Says whether this process answers for itself. If not, it starts the program again in its
    /// place, with the same pid and files and no environment, and returns only when that failed.
    static func answersForItself() -> Bool {
        guard let responsible = find("responsibility_get_pid_responsible_for_pid"),
              let disclaim = find("responsibility_spawnattrs_setdisclaim") else { return false }
        if unsafeBitCast(responsible, to: Responsible.self)(getpid()) == getpid() { return true }
        let again = "--again"
        guard !CommandLine.arguments.contains(again), let program = Bundle.main.executablePath else { return false }
        var attributes: posix_spawnattr_t?
        guard posix_spawnattr_init(&attributes) == 0,
              posix_spawnattr_setflags(&attributes, Int16(POSIX_SPAWN_SETEXEC)) == 0,
              unsafeBitCast(disclaim, to: Disclaim.self)(&attributes, 1) == 0 else { return false }
        var arguments = [strdup(program), strdup(again), nil]
        var environment: [UnsafeMutablePointer<CChar>?] = [nil]
        _ = posix_spawn(nil, program, nil, &attributes, &arguments, &environment)
        return false
    }
}

// A click or key must not answer what macOS asks a person, nor change what macOS allows. SystemPanel
// knows the usual prompts and stops everything. This also covers those it does not know, by whose
// window the input would go to. With `system_windows` in the policy only the login and lock window
// stops anything.
struct Protected {
    let open: Bool

    // Parts of the system that ask nothing: the bar, the Dock, the switchers and the panels of apps.
    // Not NotificationCenter, whose banners have Allow and Accept buttons.
    static let harmless: Set = [
        "WindowServer", "Dock", "SystemUIServer", "ControlCenter", "WindowManager", "Spotlight",
        "TextInputMenuAgent", "TextInputSwitcher", "CursorUIViewService", "CharacterPalette", "WallpaperAgent",
        "com.apple.appkit.xpc.openAndSavePanelService", "QuickLookUIService"
    ]

    static func why(app: String?, program: String, regular: Bool) -> String? {
        if app == "com.apple.systempreferences" || program.contains("/System Settings.app/") {
            return "System Settings can change what macOS allows. Only a person may use it."
        }
        let name = (program as NSString).lastPathComponent
        if program.hasPrefix("/System/"), harmless.contains(name) { return nil }
        let system = ["/System/", "/usr/"].contains { program.hasPrefix($0) }
        if program.isEmpty || system && !regular {
            return "This is of \(program.isEmpty ? "an unknown program" : name), a part of macOS that may be asking a person."
        }
        return nil
    }

    func check(_ pid: pid_t) throws {
        if open { return }
        var path = [UInt8](repeating: 0, count: 4096)
        let length = max(0, Int(proc_pidpath(pid, &path, UInt32(path.count))))
        let program = String(decoding: path.prefix(length), as: UTF8.self)
        let app = NSRunningApplication(processIdentifier: pid)
        if let why = Self.why(app: app?.bundleIdentifier, program: program, regular: app?.activationPolicy == .regular) {
            throw Refusal(why + " No input sent.")
        }
    }

    /// A control can be of another process than the window it is in.
    func check(_ node: AXUIElement) throws {
        var pid: pid_t = 0
        guard AXUIElementGetPid(node, &pid) == .success else {
            throw Refusal("Cannot tell whose control this is. No input sent.")
        }
        try check(pid)
    }

    /// Checks the window that takes a click at `point`. AppKit passes over those that let it through, as an overlay or
    /// the Dock's window over the whole screen does, so none of them hides what is below.
    @MainActor func check(at point: CGPoint) throws {
        let screen = CGDisplayBounds(CGMainDisplayID())
        guard NSScreen.screens.first?.frame.size == screen.size else {
            throw Refusal("The display has changed. Use release, then look again. No input sent.")
        }
        let place = NSPoint(x: point.x, y: screen.height - point.y - 0.5)
        let number = NSWindow.windowNumber(at: place, belowWindowWithWindowNumber: 0)
        guard number > 0,
              let rows = CGWindowListCopyWindowInfo([.optionIncludingWindow], CGWindowID(number)) as? [Object],
              let pid = rows.first?[kCGWindowOwnerPID as String] as? pid_t else {
            throw Refusal("macOS does not say which window is there. No input sent.")
        }
        try check(pid)
    }
}
