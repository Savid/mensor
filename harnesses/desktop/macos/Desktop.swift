import AppKit
import ApplicationServices
import ScreenCaptureKit

typealias Object = [String: Any]

struct Refusal: Error {
    let message: String
    init(_ message: String) { self.message = message }
}

func reply(_ facts: Object, _ reason: String = "done", _ detail: String = "") -> Object {
    ["reason": reason, "facts": facts, "detail": detail]
}

struct Window: Equatable {
    let pid: pid_t
    let number: UInt32
    let app: String
    let title: String
    let rect: CGRect
    var id: String { "w\(pid)-\(number)" }
    /// `renamed`: whether it stays the same with another title.
    static func same(_ one: Window?, _ other: Window?, renamed: Bool) -> Bool {
        guard renamed, let one, let other else { return one == other }
        return one.pid == other.pid && one.number == other.number && one.rect == other.rect
    }

    var facts: Object {
        ["id": id, "pid": pid, "app": app, "title": title, "closeable": false,
         "at": [Int(rect.minX), Int(rect.minY)], "size": [Int(rect.width), Int(rect.height)]]
    }
}

@MainActor
final class Desktop {
    let policy: Object
    private var asked: [String]
    let events = Observation()
    // Whether nobody waits for the request under way, by the daemon's word: see `Gone` in bridge.rs.
    var gone: () -> Bool = {
        var end = pollfd(fd: 1, events: Int16(POLLIN), revents: 0)
        return poll(&end, 1, 0) == 1
    }
    var requestDeadline = ContinuousClock.now + .seconds(15)
    var baseline: UInt64 = 0
    var beforeInput: UInt64 = 0
    private var expiry: Task<Void, Never>?
    var frame: Frame?
    var controls: [String: Control] = [:]
    var observed: Window?
    var observedDocument: Document?
    var links: [String: WebLink] = [:]
    var listed: [Window] = []
    var closeable: [String: AXUIElement] = [:]
    var lastFront: Window?
    var readOnly: Bool { policy["read_only"] as? Bool == true }
    var images: Bool { policy["no_images"] as? Bool != true }
    /// Whether macOS's own questions and settings may be worked, as any other window.
    var system: Bool { policy["system_windows"] as? Bool == true }
    /// Whether input also goes out where its target looks different by now.
    var moving: Bool { policy["moving_screen"] as? Bool == true }
    var protected: Protected { Protected(open: system) }

    /// Asks a person no question in `asked`.
    init(_ policy: Object, asked: [String] = []) {
        self.policy = policy
        self.asked = asked
    }

    func resetTargets() {
        controls.removeAll()
        observed = nil
        observedDocument = nil
        links.removeAll()
    }

    func reset() {
        frame = nil
        resetTargets()
        listed.removeAll()
        closeable.removeAll()
        lastFront = nil
    }

    func windows() throws -> [Window] {
        try surface().checked()
    }

    func foreground(_ rows: [Window]) -> Window? {
        guard let front = NSWorkspace.shared.frontmostApplication else { return nil }
        let own = rows.filter { $0.pid == front.processIdentifier }
        guard own.count > 1 else { return own.first }
        let app = AXUIElementCreateApplication(front.processIdentifier)
        return Self.front(own, keyboard: element(app, kAXFocusedWindowAttribute).flatMap(frameOf))
    }

    // What an application opens above its window without giving it the keyboard, such as a browser's
    // list of suggestions, is not in front. Where nothing says who has the keyboard, the topmost is.
    static func front(_ own: [Window], keyboard: CGRect?) -> Window? {
        own.first { $0.rect == keyboard } ?? own.first
    }

    func same(_ one: Window?, _ other: Window?) -> Bool { Window.same(one, other, renamed: moving) }

    func current() throws -> Window {
        guard let front = foreground(try windows()) else { throw Refusal("No focused window") }
        return front
    }

    func state() throws -> Object {
        resetTargets()
        let visible = try surface()
        let rows = try visible.checked()
        let workspace = view(visible)
        let front = foreground(rows)
        listed = Array(rows.prefix(128))
        lastFront = front
        closeable.removeAll()
        let deadline = min(requestDeadline, ContinuousClock.now + .milliseconds(600))
        var result: Object = ["windows": listed.map { window in
            var row = window.facts
            if !readOnly && ContinuousClock.now < deadline, let button = window.closeButton(until: deadline) {
                closeable[window.id] = button
                row["closeable"] = true
            }
            row["active"] = front == window
            return row
        }, "focused": front?.id as Any, "truncated": rows.count > 128,
            "running_apps": Array(workspace.running.values.sorted().prefix(128)),
            "running_apps_truncated": workspace.running.count > 128]
        result["frontmost_app"] = NSWorkspace.shared.frontmostApplication?.bundleIdentifier
        if !visible.menus.isEmpty {
            result["menu_bounds"] = visible.menus.prefix(8).map {
                [Int($0.origin.x), Int($0.origin.y), Int($0.width), Int($0.height)]
            }
        }
        if let front, ContinuousClock.now < deadline { describeFocus(front, in: &result, until: deadline) }
        return result
    }

    func waitFor(_ args: Object) async throws -> Object {
        let text = args["text"] as? String
        let timeout = min(args["timeout"] as? Int ?? 3000, policy["wait_limit_ms"] as? Int ?? 15000)
        let end = min(requestDeadline, ContinuousClock.now + .milliseconds(timeout))
        let first = lastFront ?? (try? current())
        repeat {
            let revision = events.revision
            let front = try? current()
            if let text, let front, front.title.contains(text) { return reply(try state()) }
            if first?.id != front?.id {
                return reply(try state(), "changed", "Focused window changed")
            }
            if let text, front != nil, AXIsProcessTrusted() {
                if let page = try? browserState(until: min(end, .now + .milliseconds(700))),
                   let doc = observedDocument, doc.contains(text, readText: images) {
                    return reply(page)
                }
                if ContinuousClock.now < end, let controls = try? look(until: end),
                   let items = controls["elements"] as? [Object],
                   items.contains(where: { ($0["name"] as? String)?.contains(text) == true }) {
                    return reply(controls)
                }
            } else if text == nil, first != front || baseline != revision {
                return reply(try state(), "changed", "Desktop activity observed")
            }
            guard ContinuousClock.now < end, !gone() else { break }
            // Some apps omit AX notifications. Bound the fallback to this request.
            await events.next(since: revision, until: min(end, .now + .milliseconds(400)))
        } while true
        let facts = try state()
        var result = reply(facts, "bound", "No matching desktop change or accessible label")
        if images, ContinuousClock.now < requestDeadline, CGPreflightScreenCaptureAccess(), let shot = try? await snapshot([:], facts) {
            result["facts"] = shot["facts"]
            result["image"] = shot["image"]
        }
        return result
    }

    /// Asked right before anything is done, as what comes first can take a while.
    func wanted() throws {
        guard !gone() else { throw Refusal("Nobody waits for this any more") }
    }

    func focus(_ args: Object) async throws -> Object {
        guard let id = args["window"] as? String, let target = listed.first(where: { $0.id == id }),
              let app = NSRunningApplication(processIdentifier: target.pid) else {
            throw Refusal("Need a current window ID from state")
        }
        let siblings = try windows().filter { $0.pid == target.pid }
        guard siblings.contains(target) else { throw Refusal("Window changed. Check state.") }
        // Activating an app brings back the window it had in front, so raise this one first.
        if siblings.count > 1 {
            let window = target.accessible(until: requestDeadline)
            try wanted()
            guard let window, AXUIElementPerformAction(window, kAXRaiseAction as CFString) == .success else {
                throw Refusal("Cannot tell this window from the app's others. Click it in a screenshot.")
            }
        }
        reset()
        try wanted()
        guard app.activate(options: []) else { throw Refusal("App declined focus") }
        var result = await after(["sent": "focus"])
        if (try? current()) != target {
            result["reason"] = "bound"
            result["detail"] = "Focus unconfirmed. Check state."
        }
        return result
    }

    func installed() -> [String: URL] {
        guard !readOnly else { return [:] }
        let allow = Set(policy["launch"] as? [String] ?? [])
        let all = policy["launch_installed"] as? Bool == true
        var apps: [String: URL] = [:]
        // Some system GUI apps live outside the usual Applications folders.
        for app in NSWorkspace.shared.runningApplications where app.activationPolicy == .regular {
            guard let id = app.bundleIdentifier, let url = app.bundleURL, id.count <= 200,
                  url.resolvingSymlinksInPath().path.hasPrefix("/System/Library/CoreServices/"),
                  all || allow.contains(id) else { continue }
            apps[id] = url.resolvingSymlinksInPath()
        }
        for dir in ["/System/Applications", "/System/Applications/Utilities", "/Applications"] {
            let base = URL(fileURLWithPath: dir, isDirectory: true)
            // /Applications can contain hidden symlinks to system apps on a Cryptex.
            let urls = try? FileManager.default.contentsOfDirectory(at: base, includingPropertiesForKeys: nil)
            for url in urls ?? [] where url.pathExtension == "app" && !url.lastPathComponent.hasPrefix(".") {
                guard let bundle = Bundle(url: url), let id = bundle.bundleIdentifier,
                      all || allow.contains(id), id.count <= 200,
                      bundle.object(forInfoDictionaryKey: "LSBackgroundOnly") as? Bool != true else { continue }
                if apps[id] == nil { apps[id] = url.resolvingSymlinksInPath() }
            }
        }
        return apps
    }

    // Resolve only inside the startup policy. A display name is never a
    // path, and an ambiguous name must not silently choose a different app.
    static func resolveApp(_ request: String, in apps: [String: URL]) throws -> String {
        if apps[request] != nil { return request }
        let matches = apps.filter { id, url in
            id.caseInsensitiveCompare(request) == .orderedSame ||
                url.deletingPathExtension().lastPathComponent.caseInsensitiveCompare(request) == .orderedSame
        }
        guard let id = matches.keys.first else { throw Refusal("Unknown or disallowed app. Expected an ID from apps.") }
        guard matches.count == 1 else { throw Refusal("Ambiguous app name. Expected a bundle ID from apps.") }
        return id
    }

    func open(_ cmd: String, _ args: Object) async throws -> Object {
        guard let request = args["app"] as? String else { throw Refusal("Missing app ID") }
        let config = NSWorkspace.OpenConfiguration()
        let workspace = NSWorkspace.shared
        let apps = installed()
        let id = cmd == "navigate" && request == "default" ? request : try Self.resolveApp(request, in: apps)
        var facts: Object = ["sent": cmd, "app": id]
        var destination: URL?
        let opened: NSRunningApplication
        if cmd == "navigate" {
            guard var text = args["url"] as? String else { throw Refusal("Missing URL") }
            if !text.contains("://") { text = "https://" + text }
            guard let url = URL(string: text, encodingInvalidCharacters: false),
                  let scheme = url.scheme?.lowercased(), ["https", "http"].contains(scheme),
                  let host = url.host, !host.isEmpty, url.user == nil, url.password == nil,
                  !text.contains("\\") else { throw Refusal("Expected an HTTP(S) URL without credentials") }
            let handler = id == "default" ? workspace.urlForApplication(toOpen: url) : apps[id]
            guard let app = handler, let chosen = Bundle(url: app)?.bundleIdentifier,
                  apps[chosen]?.resolvingSymlinksInPath() == app.resolvingSymlinksInPath(),
                  workspace.urlsForApplications(toOpen: url).contains(where: {
                      $0.resolvingSymlinksInPath() == app.resolvingSymlinksInPath()
                  }) else { throw Refusal("No permitted browser for this URL") }
            reset()
            _ = try windows()
            try wanted()
            opened = try await workspace.open([url], withApplicationAt: app, configuration: config)
            facts["app"] = chosen
            facts["navigation"] = "submitted"
            destination = url
        } else {
            guard let app = apps[id] else { throw Refusal("App outside startup policy") }
            reset()
            _ = try windows()
            try wanted()
            opened = try await workspace.openApplication(at: app, configuration: config)
        }
        func isInFront() -> Bool {
            NSWorkspace.shared.frontmostApplication?.processIdentifier == opened.processIdentifier
        }
        func wait(until end: ContinuousClock.Instant, for done: () -> Bool) async {
            let end = min(requestDeadline, end)
            while !done(), ContinuousClock.now < end, !gone() {
                await events.next(since: events.revision, until: min(end, .now + .milliseconds(100)))
            }
        }
        // It has started by now. macOS leaves it behind for good if a key was pressed elsewhere meanwhile.
        await wait(until: .now + .milliseconds(500), for: isInFront)
        // Not over a question of macOS's or a lock, which would lose what a person types to it.
        // An app that is not ready yet cannot be activated, so this asks until it can, and then only waits.
        let end = ContinuousClock.now + .seconds(3)
        var activated: Bool?
        while activated != true, !isInFront(), .now < min(end, requestDeadline), !gone(),
              let latest = try? surface(), latest.panel == nil {
            activated = opened.activate(options: [])
            await wait(until: activated == true ? end : min(end, .now + .milliseconds(200)), for: isInFront)
        }
        // Its first window can come later still.
        if isInFront() { await wait(until: .now + .milliseconds(900)) { (try? current())?.pid == opened.processIdentifier } }
        var result = await after(facts, destination: destination)
        if !isInFront(), result["reason"] as? String == "done" {
            let front = NSWorkspace.shared.frontmostApplication?.bundleIdentifier ?? "another application"
            result["reason"] = "bound"
            let said = activated.map { "activate returned \($0)" } ?? "activate was not called"
            result["detail"] = "It was opened, but \(front) is still in front and would get the keys (\(said)). " +
                "Do not open it again: use focus with its window from state."
        }
        return result
    }

    func after(_ sent: Object, destination: URL? = nil) async -> Object {
        func expired(_ facts: Object) -> Object {
            var result = facts
            if images { result["capture_skipped"] = "deadline" }
            return reply(result)
        }
        guard .now < requestDeadline, !gone() else { return expired(sent) }
        await events.settle(since: beforeInput)
        guard .now < requestDeadline, !gone() else { return expired(sent) }
        var facts = (try? state()) ?? [:]
        facts.merge(sent) { _, new in new }
        if let destination {
            let end = ContinuousClock.now + .milliseconds(950)
            repeat {
                let revision = events.revision
                if let page = try? browserState(until: end), let doc = observedDocument,
                   Document.sameDestination(doc.url, destination), page["busy"] as? Bool == false,
                   (sent["app"] as? String ?? doc.window.app) == doc.window.app {
                    facts.merge(page) { _, new in new }
                    facts["navigation"] = "url_matched"
                    if images && !doc.lines.isEmpty && !doc.truncated { return reply(facts) }
                    break
                }
                resetTargets()
                await events.next(since: revision, until: min(end, .now + .milliseconds(300)))
            } while ContinuousClock.now < end && !gone()
            // A redirect or a slow load is not confirmation of the requested URL.
            if facts["navigation"] as? String != "url_matched", let current = try? state() {
                facts.merge(current) { _, new in new }
            }
        } else if ["scroll", "page"].contains(sent["sent"] as? String ?? ""),
                  let page = try? browserState() {
            facts.merge(page) { _, new in new }
        }
        guard .now < requestDeadline, !gone() else { return expired(facts) }
        if images && CGPreflightScreenCaptureAccess() {
            if let result = try? await snapshot([:], facts) { return result }
            // A window opened or took focus during the capture.
            await events.next(since: events.revision, until: min(requestDeadline, .now + .milliseconds(150)))
            if let current = try? state() { facts.merge(current) { _, new in new } }
            if let result = try? await snapshot([:], facts) { return result }
            facts["capture_failed"] = true
        }
        return reply(facts)
    }

    func handle(_ request: Object) async throws -> Object {
        requestDeadline = .now + .seconds(15)
        let fresh = request["fresh"] as? Bool == true
        if fresh { stopObserving() }
        guard let cmd = request["cmd"] as? String, let args = request["args"] as? Object else {
            throw Refusal("Invalid request")
        }
        guard (policy["allow"] as? [String] ?? []).isEmpty else {
            throw Refusal("AT-SPI application restrictions are unavailable on macOS")
        }
        // Reject policy violations before touching AppKit, observers or the display.
        if cmd == "screenshot" && !images { throw Refusal("Images disabled") }
        if readOnly && !["status", "apps", "state", "look", "browser_state", "wait", "screenshot"].contains(cmd) {
            throw Refusal("Read-only session")
        }
        expiry?.cancel()
        let inspect = ["state", "look", "browser_state", "wait", "screenshot"].contains(cmd)
        let action = !readOnly && !["status", "apps"].contains(cmd)
        let watching = inspect || action
        if watching, let answer = withheld() { return answer }
        if watching { await events.start(visual: images, until: requestDeadline) }
        beforeInput = events.revision
        defer {
            if fresh && cmd == "status" { stopObserving() }
            else { armExpiry() }
        }
        do {
            let initial = inspect || action ? try surface() : nil
            if let panel = initial?.guarding { return await guarded(panel) }
            let prior = action && !inspect ? initial.map(view) : nil
            let oldFrame = prior == nil ? nil : frame
            var answer = try await perform(cmd, args)
            if initial != nil, let latest = try? surface() {
                if let panel = latest.guarding { return await guarded(panel, after: answer) }
                if system, var facts = answer["facts"] as? Object {
                    facts["system_panel"] = latest.panel?.owner
                    if latest.panel?.personal == true || settingsWantPassword { facts["human_action_required"] = true }
                    answer["facts"] = facts
                }
                if let prior, var facts = answer["facts"] as? Object, facts["sent"] != nil {
                    facts["workspace_changes"] = view(latest).changes(from: prior)
                    if let oldFrame, let frame, oldFrame.token == args["frame"] as? String,
                       oldFrame.display == frame.display && oldFrame.native == frame.native,
                       let changed = frame.pixelsChanged(from: oldFrame) {
                        facts["pixels_changed"] = changed
                    }
                    answer["facts"] = facts
                }
            }
            if watching { baseline = events.revision }
            return answer
        } catch let panel as SystemPanel {
            return await guarded(panel)
        } catch is DocumentDialog {
            reset()
            throw Refusal("Dialog present. No input sent.")
        } catch {
            if fresh { stopObserving() }
            throw error
        }
    }

    /// System Settings asks for one in a sheet of its own, which no other program's window tells of.
    /// The field for it need not have the focus.
    private var settingsWantPassword: Bool {
        guard AXIsProcessTrusted(), let front = NSWorkspace.shared.frontmostApplication,
              front.bundleIdentifier == "com.apple.systempreferences",
              let window = element(AXUIElementCreateApplication(front.processIdentifier), kAXFocusedWindowAttribute)
        else { return false }
        let end = min(requestDeadline, .now + .milliseconds(300))
        let inside = roleOf(window) == kAXSheetRole ? window : try? sheet(in: window, until: end)
        var pending = inside.map { [$0] } ?? []
        var remaining = 200
        while remaining > 0, ContinuousClock.now < end, let node = pending.popLast() {
            remaining -= 1
            if subroleOf(node) == kAXSecureTextFieldSubrole { return true }
            pending += attribute(node, kAXChildrenAttribute) as? [AXUIElement] ?? []
        }
        return false
    }

    // From macOS 27.3 on, Accessibility is for assistive programs, and others are listed under the first name.
    static let control = ProcessInfo.processInfo.isOperatingSystemAtLeast(.init(majorVersion: 27, minorVersion: 3, patchVersion: 0))
        ? "System & App Protection Override or Accessibility" : "Accessibility"

    // The dialogs outlive the helper, so nothing waits for the answers.
    private func withheld() -> Object? {
        var missing: [String] = []
        let trusted = AXIsProcessTrusted()
        // macOS can let a program use some applications' controls, and still drop the keys and clicks it posts.
        let posts = readOnly || !images || CGPreflightPostEventAccess()
        if !trusted || !posts {
            missing.append(Self.control)
        }
        if images && !CGPreflightScreenCaptureAccess() { missing.append("Screen Recording") }
        guard !missing.isEmpty else { return nil }
        let more = trusted && !posts ? "It may use some applications, but not send keys and clicks. " : ""
        var answer = Self.withheld(missing, more)
        // macOS shows one of these questions at a time and drops a second one, so that waits for the first access, and
        // for whatever is asked on the screen now.
        let question = !trusted ? "Accessibility" : !posts ? "Keys and clicks" : "Screen Recording"
        if !asked.contains(question), (try? surface())?.panel == nil {
            asked.append(question)
            if !trusted { _ = AXIsProcessTrustedWithOptions(["AXTrustedCheckOptionPrompt": true] as CFDictionary) }
            else if !posts { CGRequestPostEventAccess() }
            else { CGRequestScreenCaptureAccess() }
            var facts = answer["facts"] as? Object ?? [:]
            facts["asked"] = question
            answer["facts"] = facts
        }
        return answer
    }

    static func withheld(_ missing: [String], _ more: String = "") -> Object {
        reply(["missing_permissions": missing, "human_action_required": true, "input_sent": false], "guard",
              "macOS withholds \(missing.joined(separator: " and ")) from desktop-harness. \(more)A person allows it in " +
                  "System Settings, Privacy & Security. If it is on there already, desktop-harness was rebuilt: " +
                  "remove its entry with - and add desktop-harness.app again.")
    }

    // NSScreen keeps the count from when the helper started.
    private func activeDisplays() -> Int {
        var count: UInt32 = 0
        return CGGetActiveDisplayList(0, nil, &count) == .success ? Int(count) : 0
    }

    private func armExpiry() {
        let idle = policy["screen_idle_ms"] as? Int ?? 60000
        expiry = Task { [weak self] in
            do { try await Task.sleep(for: .milliseconds(idle)) } catch { return }
            guard !Task.isCancelled else { return }
            self?.stopObserving()
        }
    }

    private func stopObserving() {
        expiry?.cancel()
        events.stop()
        baseline = events.revision
        reset()
    }

    private func perform(_ cmd: String, _ args: Object) async throws -> Object {
        switch cmd {
        case "status":
            let capture = images && CGPreflightScreenCaptureAccess()
            return reply(["backend": "macos", "read_only": readOnly, "accessibility": AXIsProcessTrusted(),
                          "capture": capture, "input": !readOnly && capture && AXIsProcessTrusted() && CGPreflightPostEventAccess(),
                          "displays": activeDisplays()])
        case "state": return reply(try state())
        case "wait": return try await waitFor(args)
        case "look": return reply(try look())
        case "browser_state": return try await readBrowser()
        case "apps":
            let apps = installed()
            return reply(["apps": apps.keys.sorted().prefix(256).map {
                ["id": $0, "name": apps[$0]!.deletingPathExtension().lastPathComponent]
            }, "truncated": apps.count > 256])
        case "screenshot": return try await snapshot(args)
        default: break
        }
        guard !readOnly else { throw Refusal("Read-only session") }
        try wanted()
        switch cmd {
        case "launch", "navigate": return try await open(cmd, args)
        case "focus": return try await focus(args)
        case "close": return try await closeWindows(args)
        case "activate", "type":
            if cmd == "activate", let id = args["element"] as? String, let link = links[id] {
                guard try pressLink(id) else { return await unconfirmed(cmd) }
                return await after(["sent": cmd, "navigation": "submitted"], destination: link.destination)
            }
            guard try accessibleAction(cmd, args) else { return await unconfirmed(cmd) }
            return await after(["sent": cmd])
        case "key", "insert", "click", "move", "page", "scroll":
            return try await input(cmd, args)
        default: throw Refusal("Operation unavailable on macOS. Use state, look or screenshot.")
        }
    }
}

#if !TESTING
@main
struct Helper {
    @MainActor static func main() async {
        // Before a line is read, as the program that takes this one's place has to read them.
        let own = Own.answersForItself()
        guard let line = readLine(), let setup = try? JSONSerialization.jsonObject(with: Data(line.utf8)) as? Object,
              let policy = setup["policy"] as? Object, policy["backend"] as? String == "macos" else { return }
        guard let asked = setup["asked"] as? [String], setup.count == 2,
              AXUIElementSetMessagingTimeout(AXUIElementCreateSystemWide(), 0.10) == .success else { return }
        let desktop = Desktop(policy, asked: asked)
        while let line = await Task.detached(operation: { readLine() }).value {
            // ScreenCaptureKit can stall indefinitely on service disconnect.
            let watchdog = DispatchWorkItem { exit(1) }
            DispatchQueue.global().asyncAfter(deadline: .now() + 21, execute: watchdog)
            defer { watchdog.cancel() }
            let answer: Object
            do {
                guard let request = try JSONSerialization.jsonObject(with: Data(line.utf8)) as? Object else {
                    throw Refusal("Malformed request")
                }
                guard own else {
                    throw Refusal("This macOS does not let the helper answer for itself, so the access would be another program's. Nothing ran.")
                }
                answer = try await desktop.handle(request)
            } catch let e as SCStreamError where e.code == .userDeclined || e.code == .missingEntitlements {
                desktop.reset()
                answer = Desktop.withheld(["Screen Recording"])
            } catch is CaptureTimeout {
                desktop.reset()
                answer = reply([:], "bound", "Capture deadline expired")
            } catch let e as Refusal {
                answer = reply([:], "refused", e.message)
            } catch {
                desktop.reset()
                answer = reply([:], "error", "macOS operation unconfirmed. Inspect state before retrying.")
            }
            guard var data = try? JSONSerialization.data(withJSONObject: answer) else { break }
            data.append(10)
            // It is asked and answers on one socket. Standard output is the end that `gone` looks at.
            do { try FileHandle.standardInput.write(contentsOf: data) } catch { break }
        }
    }
}
#endif
