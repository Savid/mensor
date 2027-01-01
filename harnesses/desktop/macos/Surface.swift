import AppKit

// Consent and authentication panels can stay above a reactivated app.
// Inspect their owners at every layer, independently of keyboard focus.
struct SystemPanel: Error {
    let owner: String
    static func protected(_ name: String) -> Bool {
        switch name.lowercased() {
        case "com.apple.loginwindow", "loginwindow",
             "com.apple.usernotificationcenter", "com.apple.usernotificationcenteragent",
             "com.apple.securityagent", "com.apple.authorizationhost", "com.apple.coreservices.uiagent",
             "com.apple.coreservicesuiagent", "com.apple.localauthentication.uiagent",
             "com.apple.localauthenticationremoteuiservice", "com.apple.tccui",
             "com.apple.accessibility.universalaccessauthwarn", "universalaccessauthwarn",
             "usernotificationcenter", "securityagent", "authorizationhost", "coreservicesuiagent",
             "localauthenticationremoteuiservice", "tccui": return true
        default: return false
        }
    }

    /// Whether it is the login and lock window, which is a person's whatever the policy says.
    var locks: Bool { owner.lowercased().hasSuffix("loginwindow") }

    /// Whether it may want a password or a finger, which only a person has: all but those known not to.
    var personal: Bool {
        let name = owner.lowercased()
        return !["usernotificationcenter", "coreservicesuiagent", "coreservices.uiagent", "tccui", "universalaccessauthwarn"]
            .contains { name.contains($0) }
    }
}

// WindowServer bounds are a conservative indication of what can cover a
// point. Preserve order and include non-app layers, even with identical pixels.
struct PointerStack {
    struct Layer: Equatable {
        let pid: pid_t
        let number: UInt32
        let level: Int
        let bounds: CGRect
    }

    private var layers: [Layer]? = []

    mutating func append(_ layer: Layer) {
        if layers?.count == 512 { layers = nil }
        layers?.append(layer)
    }

    /// Whether no window has come, gone or moved.
    func same(as other: Self) -> Bool { layers != nil && layers == other.layers }

    func covering(_ point: CGPoint) throws -> [Layer] {
        guard let layers else { throw Refusal("Incomplete WindowServer layer list") }
        return layers.filter { $0.bounds.contains(point) }
    }
}

struct Surface {
    var stack = PointerStack()
    var windows: [Window] = []
    var panel: SystemPanel?
    /// Whether that stops nothing, and its window is one like any other.
    var open = false
    var menus: [CGRect] = []
    /// What stops everything.
    var guarding: SystemPanel? { panel.flatMap { open && !$0.locks ? nil : $0 } }

    func checked() throws -> [Window] {
        if let guarding { throw guarding }
        return windows
    }
}

struct WorkspaceView {
    let windows: [Window]
    let running: [pid_t: String]
    let focused: String?

    func changes(from old: Self) -> Object {
        let byID = Dictionary(old.windows.map { ($0.id, $0) }, uniquingKeysWith: { first, _ in first })
        let previous = Set(byID.keys)
        let current = Set(windows.map(\.id))
        var changes: Object = [:]
        func add(_ key: String, _ values: [String]) {
            if !values.isEmpty { changes[key] = Array(values.sorted().prefix(32)) }
        }
        add("windows_appeared", Array(current.subtracting(previous)))
        add("windows_disappeared", Array(previous.subtracting(current)))
        add("windows_updated", windows.compactMap { window in
            guard let prior = byID[window.id], prior != window else { return nil }
            return window.id
        })
        add("apps_started", running.compactMap { old.running[$0.key] != $0.value ? $0.value : nil })
        add("apps_exited", old.running.compactMap { running[$0.key] != $0.value ? $0.value : nil })
        if focused != old.focused { changes["focus_changed"] = true }
        return changes
    }
}

extension Desktop {
    func surface() throws -> Surface {
        guard let rows = CGWindowListCopyWindowInfo([.optionOnScreenOnly, .excludeDesktopElements],
                                                     kCGNullWindowID) as? [Object] else {
            throw Refusal("No WindowServer session available")
        }
        return Self.decodeSurface(rows, open: system) { pid in
            guard let app = NSRunningApplication(processIdentifier: pid) else { return nil }
            return app.bundleIdentifier ?? app.localizedName ?? ""
        }
    }

    static func decodeSurface(_ rows: [Object], open: Bool = false, identify: (pid_t) -> String?) -> Surface {
        var result = Surface(open: open)
        for row in rows {
            guard let pid = row[kCGWindowOwnerPID as String] as? pid_t else { continue }
            let name = row[kCGWindowOwnerName as String] as? String ?? ""
            let app = identify(pid)
            let owner = app ?? name
            let panel = [owner, name].first(where: SystemPanel.protected).map(SystemPanel.init)
            // The one that most needs a person is told of.
            if let panel, panel.locks || result.panel?.personal != true { result.panel = panel }
            guard let layer = row[kCGWindowLayer as String] as? Int,
                  let number = row[kCGWindowNumber as String] as? UInt32,
                  let bounds = row[kCGWindowBounds as String] as? NSDictionary,
                  let rect = CGRect(dictionaryRepresentation: bounds), !rect.isEmpty else { continue }
            result.stack.append(.init(pid: pid, number: number, level: layer, bounds: rect))
            if layer == CGWindowLevelForKey(.popUpMenuWindow) { result.menus.append(rect) }
            // These are above the others, and in front while they ask.
            guard layer == 0 || open && panel != nil, let app else { continue }
            let title = row[kCGWindowName as String] as? String ?? ""
            result.windows.append(Window(pid: pid, number: number, app: app,
                                         title: String(title.prefix(256)), rect: rect))
        }
        return result
    }

    func view(_ surface: Surface) -> WorkspaceView {
        var running: [pid_t: String] = [:]
        for app in NSWorkspace.shared.runningApplications where app.activationPolicy == .regular && !app.isTerminated {
            running[app.processIdentifier] = String((app.bundleIdentifier ?? app.localizedName ?? "").prefix(200))
        }
        return WorkspaceView(windows: surface.windows, running: running, focused: foreground(surface.windows)?.id)
    }

    func guarded(_ panel: SystemPanel, after answer: Object? = nil) async -> Object {
        var facts = answer?["facts"] as? Object ?? [:]
        if answer == nil { facts["input_sent"] = false }
        facts["system_panel"] = panel.owner
        facts["human_action_required"] = true
        facts.removeValue(forKey: "frame")
        let detail = "System dialog requires a human decision. No dialog response sent."
        var result = reply(facts, "guard", detail)
        // No target or usable input reference survives a guarded observation.
        reset()
        if images, let shot = try? await snapshot([:]) {
            result["image"] = shot["image"]
            reset()
        }
        return result
    }
}
