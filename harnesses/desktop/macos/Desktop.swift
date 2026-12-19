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
    var facts: Object {
        ["id": id, "pid": pid, "app": app, "title": title, "closeable": false,
         "at": [Int(rect.minX), Int(rect.minY)], "size": [Int(rect.width), Int(rect.height)]]
    }
}

@MainActor
final class Desktop {
    let policy: Object
    var frame: Frame?
    var controls: [String: Control] = [:]
    var observed: Window?
    var listed: [Window] = []
    var closeable = Set<String>()
    var lastFront: Window?
    var readOnly: Bool { policy["read_only"] as? Bool == true }
    var images: Bool { policy["no_images"] as? Bool != true }
    var auto: Bool { policy["auto_observe"] as? Bool == true }

    init(_ policy: Object) { self.policy = policy }

    func reset() {
        frame = nil
        controls.removeAll()
        observed = nil
        listed.removeAll()
        closeable.removeAll()
        lastFront = nil
    }

    func windows() throws -> [Window] {
        guard let rows = CGWindowListCopyWindowInfo([.optionOnScreenOnly, .excludeDesktopElements],
                                                     kCGNullWindowID) as? [Object] else {
            throw Refusal("No WindowServer session available")
        }
        return rows.compactMap { row -> Window? in
            guard row[kCGWindowLayer as String] as? Int == 0,
                  let pid = row[kCGWindowOwnerPID as String] as? pid_t,
                  let number = row[kCGWindowNumber as String] as? UInt32,
                  let bounds = row[kCGWindowBounds as String] as? NSDictionary,
                  let rect = CGRect(dictionaryRepresentation: bounds), !rect.isEmpty,
                  let app = NSRunningApplication(processIdentifier: pid) else { return nil }
            let title = row[kCGWindowName as String] as? String ?? ""
            return Window(pid: pid, number: number, app: app.bundleIdentifier ?? app.localizedName ?? "",
                          title: String(title.prefix(256)), rect: rect)
        }
    }

    func foreground(_ rows: [Window]) -> Window? {
        guard let front = NSWorkspace.shared.frontmostApplication else { return nil }
        return rows.first { $0.pid == front.processIdentifier }
    }

    func current() throws -> Window {
        guard let front = foreground(try windows()) else { throw Refusal("No focused window") }
        return front
    }

    func state() throws -> Object {
        let rows = try windows()
        let front = foreground(rows)
        listed = Array(rows.prefix(128))
        lastFront = front
        closeable.removeAll()
        let deadline = ContinuousClock.now + .milliseconds(600)
        return ["windows": listed.map { window in
            var row = window.facts
            if !readOnly && ContinuousClock.now < deadline && window.closeButton() != nil {
                closeable.insert(window.id)
                row["closeable"] = true
            }
            row["active"] = front == window
            return row
        }, "focused": front?.id as Any, "truncated": rows.count > 128]
    }

    func waitFor(_ args: Object) async throws -> Object {
        let text = args["text"] as? String
        let timeout = min(args["timeout"] as? Int ?? 3000, policy["wait_limit_ms"] as? Int ?? 15000)
        let end = ContinuousClock.now + .milliseconds(timeout)
        let first = lastFront ?? (try? current())
        repeat {
            let front = try? current()
            if let text, let front, front.title.contains(text) { return reply(try state()) }
            if let first, let front, first != front {
                return reply(try state(), "changed", "Focused window changed")
            }
            if let text, let front, AXIsProcessTrusted(),
               let (items, _) = try? scan(front), items.contains(where: { $0.label.contains(text) }) {
                return reply(try look())
            }
            if ContinuousClock.now >= end { break }
            try await Task.sleep(until: min(end, ContinuousClock.now + .milliseconds(120)), clock: .continuous)
        } while ContinuousClock.now < end
        var result = reply(try state(), "bound", "No matching window change or accessible label")
        if auto, images, CGPreflightScreenCaptureAccess(),
           let shot = try? await snapshot([:], try state()) {
            result["facts"] = shot["facts"]
            result["image"] = shot["image"]
        }
        return result
    }

    func focus(_ args: Object) async throws -> Object {
        guard let id = args["window"] as? String, let target = listed.first(where: { $0.id == id }),
              try windows().filter({ $0.pid == target.pid }) == [target],
              let app = NSRunningApplication(processIdentifier: target.pid) else {
            throw Refusal("Need a current, single-window app from state")
        }
        reset()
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

    func open(_ cmd: String, _ args: Object) async throws -> Object {
        guard let id = args["app"] as? String else { throw Refusal("Missing app ID") }
        let config = NSWorkspace.OpenConfiguration()
        let workspace = NSWorkspace.shared
        let apps = installed()
        var facts: Object = ["sent": cmd, "app": id]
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
            _ = try await workspace.open([url], withApplicationAt: app, configuration: config)
            facts["app"] = chosen
            facts["navigation"] = "submitted"
        } else {
            guard let app = apps[id] else { throw Refusal("App outside startup policy") }
            reset()
            _ = try await workspace.openApplication(at: app, configuration: config)
        }
        if auto, let expected = facts["app"] as? String {
            // LaunchServices can return before the first window is on screen.
            let end = ContinuousClock.now + .milliseconds(900)
            while (try? current())?.app != expected && ContinuousClock.now < end {
                try? await Task.sleep(for: .milliseconds(60))
            }
        }
        return await after(facts, settled: cmd == "launch")
    }

    func after(_ sent: Object, settled: Bool = false) async -> Object {
        guard auto else { return reply(sent) }
        if !settled { try? await Task.sleep(for: .milliseconds(180)) }
        var facts = (try? state()) ?? [:]
        facts.merge(sent) { _, new in new }
        if images && CGPreflightScreenCaptureAccess() {
            if let result = try? await snapshot([:], facts) { return result }
            facts["capture_failed"] = true
        }
        return reply(facts)
    }

    func handle(_ request: Object) async throws -> Object {
        if request["fresh"] as? Bool == true { reset() }
        guard let cmd = request["cmd"] as? String, let args = request["args"] as? Object else {
            throw Refusal("Invalid request")
        }
        guard (policy["allow"] as? [String] ?? []).isEmpty else {
            throw Refusal("AT-SPI application restrictions are unavailable on macOS")
        }
        switch cmd {
        case "status":
            let capture = images && CGPreflightScreenCaptureAccess()
            return reply(["backend": "macos", "read_only": readOnly, "accessibility": AXIsProcessTrusted(),
                          "capture": capture, "input": !readOnly && capture && AXIsProcessTrusted() && CGPreflightPostEventAccess(),
                          "displays": NSScreen.screens.count])
        case "state", "windows": return reply(try state())
        case "wait": return try await waitFor(args)
        case "look": return reply(try look())
        case "apps":
            let apps = installed()
            return reply(["apps": apps.keys.sorted().prefix(256).map {
                ["id": $0, "name": apps[$0]!.deletingPathExtension().lastPathComponent]
            }, "truncated": apps.count > 256])
        case "screenshot": return try await snapshot(args)
        default: break
        }
        guard !readOnly else { throw Refusal("Read-only session") }
        switch cmd {
        case "launch", "navigate": return try await open(cmd, args)
        case "focus": return try await focus(args)
        case "close": return try await closeWindows(args)
        case "activate", "type":
            try accessibleAction(cmd, args)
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
        guard let line = readLine(), let setup = try? JSONSerialization.jsonObject(with: Data(line.utf8)) as? Object,
              let policy = setup["policy"] as? Object, policy["backend"] as? String == "macos" else { return }
        let desktop = Desktop(policy)
        if setup["preview"] as? Bool == true {
            guard desktop.readOnly, desktop.images else { return }
            Task.detached {
                _ = readLine()
                exit(0)
            }
            try? await Preview().run()
            return
        }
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
                answer = try await desktop.handle(request)
            } catch let e as Refusal {
                answer = reply([:], "refused", e.message)
            } catch {
                desktop.reset()
                answer = reply([:], "error", "macOS operation unconfirmed. Inspect state before retrying.")
            }
            guard var data = try? JSONSerialization.data(withJSONObject: answer) else { break }
            data.append(10)
            do { try FileHandle.standardOutput.write(contentsOf: data) } catch { break }
        }
    }
}
#endif
