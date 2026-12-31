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
    // Public Accessibility APIs expose no WindowServer ID. Two windows of an app
    // with the same bounds are ambiguous.
    func accessible(until end: ContinuousClock.Instant) -> AXUIElement? {
        guard ContinuousClock.now < end, AXIsProcessTrusted(), !app.isEmpty else { return nil }
        let owner = AXUIElementCreateApplication(pid)
        guard let all = attribute(owner, kAXWindowsAttribute) as? [AXUIElement], all.count <= 64 else { return nil }
        var match: AXUIElement?
        for candidate in all {
            guard ContinuousClock.now < end, let bounds = frameOf(candidate) else { return nil }
            if bounds == rect {
                guard match == nil else { return nil }
                match = candidate
            }
        }
        return match
    }

    // Edited documents, modal sheets and utility windows stay out of a batch.
    func closeButton(until end: ContinuousClock.Instant) -> AXUIElement? {
        // CG can omit titles without Screen Recording. Still require a unique
        // AX window in this process and the very same button at action time.
        guard let window = accessible(until: end), ContinuousClock.now < end,
              subroleOf(window) == kAXStandardWindowSubrole,
              (title.isEmpty && !CGPreflightScreenCaptureAccess()) ||
                  attribute(window, kAXTitleAttribute) as? String == title,
              flag(window, kAXModalAttribute) == false, flag(window, "AXEdited") == false else { return nil }
        do {
            guard try sheet(in: window, until: end) == nil else { return nil }
        } catch { return nil }
        guard ContinuousClock.now < end, let button = element(window, kAXCloseButtonAttribute),
              attribute(button, kAXEnabledAttribute) as? Bool == true, ContinuousClock.now < end else { return nil }
        return button
    }
}

extension Desktop {
    func closeWindows(_ args: Object) async throws -> Object {
        guard let ids = args["windows"] as? [String], (1...16).contains(ids.count),
              Set(ids).count == ids.count, ids.allSatisfy({ closeable[$0] != nil }) else {
            throw Refusal("Expected distinct closeable window IDs from state")
        }
        let observed = listed
        let buttons = closeable
        for id in ids {
            if let window = observed.first(where: { $0.id == id }) { try Protected.check(window.pid) }
            if let button = buttons[id] { try Protected.check(button) }
        }
        reset()
        var closed: [String] = []
        var pending: [String] = []
        let deadline = min(requestDeadline, ContinuousClock.now + .seconds(4))
        for id in ids {
            guard ContinuousClock.now < deadline,
                  let target = observed.first(where: { $0.id == id }),
                  let prior = buttons[id], let button = target.closeButton(until: deadline), CFEqual(button, prior),
                  (try? windows())?.contains(target) == true, ContinuousClock.now < deadline, !gone() else { break }
            pending = [id]
            // Closing the last window can terminate the app before AX replies.
            // Verify disappearance even then, but never send a second press.
            let acknowledged = AXUIElementPerformAction(button, kAXPressAction as CFString) == .success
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
            if !acknowledged || !pending.isEmpty { break }
        }
        let skipped = Array(ids.dropFirst(closed.count + pending.count))
        var facts: Object = ["closed": closed, "pending": pending, "skipped": skipped]
        if !closed.isEmpty || !pending.isEmpty { facts["sent"] = "close" }
        if let current = try? state() { facts.merge(current) { first, _ in first } }
        if closed.count == ids.count { return reply(facts) }
        return reply(facts, "bound", "Close stopped. A window changed or needs attention. No dialog answered.")
    }
}
