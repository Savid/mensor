import AppKit

func frameOf(_ window: AXUIElement) -> CGRect? {
    guard let pos = attribute(window, kAXPositionAttribute),
          let size = attribute(window, kAXSizeAttribute),
          CFGetTypeID(pos) == AXValueGetTypeID(), CFGetTypeID(size) == AXValueGetTypeID() else { return nil }
    var p = CGPoint.zero
    var s = CGSize.zero
    guard AXValueGetValue(pos as! AXValue, .cgPoint, &p),
          AXValueGetValue(size as! AXValue, .cgSize, &s) else { return nil }
    return CGRect(origin: p, size: s)
}

extension Window {
    // Public Accessibility APIs expose no WindowServer ID. Ambiguous matches,
    // edited documents, modal sheets and utility windows stay out of a batch.
    func closeButton() -> AXUIElement? {
        guard AXIsProcessTrusted(), !app.isEmpty else { return nil }
        let owner = AXUIElementCreateApplication(pid)
        AXUIElementSetMessagingTimeout(owner, 0.18)
        guard let all = attribute(owner, kAXWindowsAttribute) as? [AXUIElement], all.count <= 64 else { return nil }
        let matches = all.filter { frameOf($0) == rect }
        guard matches.count == 1, let window = matches.first,
              attribute(window, kAXSubroleAttribute) as? String == kAXStandardWindowSubrole,
              attribute(window, kAXTitleAttribute) as? String == title,
              attribute(window, kAXModalAttribute) as? Bool != true,
              attribute(window, "AXEdited") as? Bool != true,
              let children = attribute(window, kAXChildrenAttribute) as? [AXUIElement],
              !children.contains(where: { attribute($0, kAXRoleAttribute) as? String == kAXSheetRole }),
              let button = element(window, kAXCloseButtonAttribute),
              attribute(button, kAXEnabledAttribute) as? Bool == true else { return nil }
        return button
    }
}

extension Desktop {
    func closeWindows(_ args: Object) async throws -> Object {
        guard let ids = args["windows"] as? [String], (1...16).contains(ids.count),
              Set(ids).count == ids.count, ids.allSatisfy({ closeable.contains($0) }) else {
            throw Refusal("Expected distinct closeable window IDs from state")
        }
        let observed = listed
        reset()
        var closed: [String] = []
        var pending: [String] = []
        let deadline = ContinuousClock.now + .seconds(4)
        for id in ids {
            guard ContinuousClock.now < deadline,
                  let target = observed.first(where: { $0.id == id }),
                  let button = target.closeButton(), (try? windows())?.contains(target) == true else { break }
            pending = [id]
            guard AXUIElementPerformAction(button, kAXPressAction as CFString) == .success else { break }
            let end = min(deadline, ContinuousClock.now + .milliseconds(800))
            repeat {
                if let current = try? windows(), !current.contains(where: { $0.id == id }) {
                    closed.append(id)
                    pending = []
                    break
                }
                guard ContinuousClock.now < end else { break }
                await events.next(since: events.revision, until: min(end, .now + .milliseconds(200)))
            } while true
            if !pending.isEmpty { break }
        }
        let skipped = Array(ids.dropFirst(closed.count + pending.count))
        cycles.closed(closed)
        var facts: Object = ["closed": closed, "pending": pending, "skipped": skipped]
        if !closed.isEmpty || !pending.isEmpty { facts["sent"] = "close" }
        if let current = try? state() { facts.merge(current) { first, _ in first } }
        if closed.count == ids.count { return reply(facts) }
        return reply(facts, "bound", "Close stopped. A window changed or needs attention. No dialog answered.")
    }
}
