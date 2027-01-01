import AppKit
import ApplicationServices

// Geometry is in global screen points. The web area itself can be much taller
// than the window, so intersect it with every enclosing scroll viewport.
struct WebLink {
    let node: AXUIElement
    let label: String
    let destination: URL
    let rect: CGRect

    func matches(_ other: WebLink) -> Bool {
        CFEqual(node, other.node) && label == other.label &&
            destination == other.destination && rect == other.rect
    }

    // A transparent overlay, menu or sticky header can cover a visible link.
    // The hit may be on the link's text or image, so check its parents too.
    var hitPoints: [CGPoint] {
        let dx = max(0, rect.width / 2 - 6), dy = max(0, rect.height / 2 - 6)
        let center = CGPoint(x: rect.midX, y: rect.midY)
        var points = [center]
        if dy > 0 {
            points.append(CGPoint(x: center.x, y: center.y + dy))
            points.append(CGPoint(x: center.x, y: center.y - dy))
        }
        if dx > 0 {
            points.append(CGPoint(x: center.x - dx, y: center.y))
            points.append(CGPoint(x: center.x + dx, y: center.y))
        }
        return points
    }

    // These points only establish visibility. The action always goes to
    // the revalidated AX element and never to a guessed screen coordinate.
    func hit(until end: ContinuousClock.Instant) -> Bool {
        let system = AXUIElementCreateSystemWide()
        for point in hitPoints {
            guard ContinuousClock.now < end else { return false }
            var item: AXUIElement?
            guard AXUIElementCopyElementAtPosition(system, Float(point.x), Float(point.y), &item) == .success
                else { continue }
            for _ in 0..<12 {
                guard let current = item, ContinuousClock.now < end else { break }
                if CFEqual(node, current) { return true }
                item = element(current, kAXParentAttribute)
            }
        }
        return false
    }
}

struct Document {
    let root: AXUIElement
    let url: URL
    let window: Window
    /// Whether its links may lead to files.
    var files = false
    var links = [WebLink]()
    var lines = [String]()
    var headings = [String]()
    var truncated = false
    var busy: Bool { flag(root, "AXElementBusy") != false }

    func contains(_ text: String, readText: Bool) -> Bool {
        links.contains { $0.label.contains(text) } || (readText && lines.contains { $0.contains(text) })
    }

    static func webURL(_ url: URL?, files: Bool = false) -> URL? {
        guard let url, url.user == nil, url.password == nil else { return nil }
        switch url.scheme?.lowercased() {
        case "http", "https": return url.host == nil ? nil : url
        case "file": return files && ["", "localhost"].contains(url.host ?? "") && url.path.hasPrefix("/") ? url : nil
        default: return nil
        }
    }

    /// What `navigate` is to open. `files`: whether that may be a file of this Mac.
    static func address(_ text: String, files: Bool) throws -> URL {
        let full = text.contains("://") ? text : "https://" + text
        guard let url = webURL(URL(string: full, encodingInvalidCharacters: false), files: files),
              url.isFileURL || url.host?.isEmpty == false, !full.contains("\\") else {
            throw Refusal("Expected an HTTP(S) URL without credentials" + (files ? ", or file:/// and a whole path, with %20 for a space" : ""))
        }
        return url
    }

    // A browser serialises an empty HTTP path as "/". Only apply this
    // equivalence to navigation verification, never to a link's identity.
    static func sameDestination(_ observed: URL, _ requested: URL) -> Bool {
        func canonical(_ url: URL) -> String {
            guard var parts = URLComponents(url: url, resolvingAgainstBaseURL: false),
                  parts.percentEncodedPath.isEmpty else { return url.absoluteString }
            parts.percentEncodedPath = "/"
            return parts.string ?? url.absoluteString
        }
        return canonical(observed) == canonical(requested)
    }

    static func displayURL(_ url: URL) -> String {
        var parts = URLComponents(url: url, resolvingAgainstBaseURL: false)
        parts?.query = nil
        parts?.fragment = nil
        return String((parts?.string ?? "").prefix(2048))
    }

    static func text(_ value: String?, limit: Int = 512) -> String {
        guard let value else { return "" }
        return value.prefix(limit).split(whereSeparator: { $0.isWhitespace }).joined(separator: " ")
    }

    mutating func collect(_ node: AXUIElement, role: String, viewport: CGRect, readText: Bool) {
        if !readText && role != "AXLink" { return }
        guard ["AXLink", "AXStaticText", "AXHeading"].contains(role),
              let bounds = frameOf(node) else { return }
        let rect = bounds.intersection(viewport)
        guard rect.width >= 2, rect.height >= 2 else { return }
        if role == "AXLink" {
            guard links.count < 64, let url = Self.webURL(attribute(node, "AXURL") as? URL, files: files) else { return }
            let control = Control(node, role: role)
            guard control.press, !control.label.isEmpty else { return }
            links.append(WebLink(node: node, label: control.label, destination: url, rect: rect))
        } else {
            // AXValue is read only for static, non-editable text. Never read an input's value.
            let value = role == "AXStaticText" ? kAXValueAttribute : kAXTitleAttribute
            let label = Self.text(attribute(node, value) as? String)
            if label.isEmpty { return }
            if role == "AXHeading", headings.count < 32 { headings.append(label) }
            if lines.count < 128, lines.last != label { lines.append(label) }
        }
    }
}

struct DocumentDialog: Error {}

extension Desktop {
    func scanDocument(_ front: Window, until deadline: ContinuousClock.Instant) throws -> Document {
        guard AXIsProcessTrusted() else { throw Refusal("Accessibility permission required on the Mac") }
        let deadline = min(deadline, requestDeadline)
        let app = AXUIElementCreateApplication(front.pid)
        guard let window = element(app, kAXFocusedWindowAttribute), frameOf(window) == front.rect else {
            throw Refusal("No matching accessible window")
        }
        let visible = front.rect.intersection(CGDisplayBounds(CGMainDisplayID()))
        var pending: [(AXUIElement, CGRect, Bool)] = [(window, visible, false)]
        var doc: Document?
        var incomplete = false
        var remaining = 2048
        while !pending.isEmpty && remaining > 0 && ContinuousClock.now < deadline {
            let (node, clip, inside) = pending.removeLast()
            remaining -= 1
            guard let kind = Kind(node, inDocument: true) else { incomplete = true; continue }
            if kind.gone { continue }
            let role = kind.role, subrole = kind.subrole
            if role == kAXSheetRole || role == "AXDialog" || subrole == "AXDialog" ||
                subrole == "AXSystemDialog" || subrole == "AXApplicationAlertDialog" {
                throw DocumentDialog()
            }
            guard let modal = flag(node, kAXModalAttribute) else { incomplete = true; continue }
            if modal { throw DocumentDialog() }
            if subrole == kAXSecureTextFieldSubrole ||
                ["AXTextField","AXTextArea","AXComboBox","AXSearchField"].contains(role) { continue }
            var viewport = clip
            if role == "AXScrollArea" || role == "AXWebArea" {
                guard let bounds = frameOf(node) else { incomplete = true; continue }
                viewport = clip.intersection(bounds)
                if viewport.isEmpty { continue }
            }
            if role == "AXWebArea" {
                if inside { continue } // Never mix a nested document's controls into its parent.
                guard doc == nil, let url = Document.webURL(attribute(node, "AXURL") as? URL, files: files) else {
                    throw Refusal("Expected one visible HTTP(S) document")
                }
                doc = Document(root: node, url: url, window: front, files: files)
            } else if inside {
                doc?.collect(node, role: role, viewport: viewport, readText: images)
            }
            if role == "AXStaticText" { continue }
            var count: CFIndex = 0
            let result = AXUIElementGetAttributeValueCount(node, kAXChildrenAttribute as CFString, &count)
            if result == .attributeUnsupported || result == .noValue { continue }
            guard result == .success else { incomplete = true; continue }
            if count == 0 { continue }
            let limit = min(count, max(0, remaining - pending.count))
            if limit < count { incomplete = true }
            var children: CFArray?
            guard limit > 0, AXUIElementCopyAttributeValues(node, kAXChildrenAttribute as CFString,
                   0, limit, &children) == .success, let items = children as? [AXUIElement],
                   items.count == limit else { incomplete = true; continue }
            for child in items.reversed() { pending.append((child, viewport, inside || role == "AXWebArea")) }
        }
        guard var page = doc else { throw Refusal("No accessible web document in the focused window") }
        guard same(try current(), front),
              let focused = element(app, kAXFocusedWindowAttribute), CFEqual(focused, window),
              attribute(page.root, "AXURL") as? URL == page.url else { throw Refusal("Document changed during observation") }
        page.truncated = incomplete || !pending.isEmpty || .now > deadline
        return page
    }

    // A sheet can be in its dismissal animation just as the page loads.
    // Only a read may wait it out. A link press never retries a scan.
    func readBrowser() async throws -> Object {
        let end = ContinuousClock.now + .milliseconds(850)
        let initial = try windows()
        guard let original = foreground(initial) else { throw Refusal("No focused window") }
        do { return reply(try browserState(until: end)) }
        catch is DocumentDialog {
            let until = min(end, ContinuousClock.now + .milliseconds(470))
            for _ in 0..<4 {
                guard ContinuousClock.now < until else { break }
                await events.next(since: events.revision, until: min(until, .now + .milliseconds(140)))
                // A native sheet can have its own window ID. Only follow it
                // back to an existing window of the same app after it vanishes.
                let rows = try windows()
                guard let front = foreground(rows), front.pid == original.pid,
                      initial.contains(where: { $0.id == front.id }) else {
                    throw Refusal("Window changed during observation")
                }
                if front.id == original.id && front.rect != original.rect { continue }
                if front.id != original.id && rows.contains(where: { $0.id == original.id }) { continue }
                do { return reply(try browserState(until: end)) }
                catch is DocumentDialog { continue }
            }
            reset()
            let facts: Object = ["dialog_present": true, "elements": [Object]()]
            var result = reply(facts, "changed", "Dialog obscures the document. No links available.")
            if images, let shot = try? await snapshot([:], facts) {
                result["facts"] = shot["facts"]
                result["image"] = shot["image"]
            }
            return result
        }
    }

    func browserState(until deadline: ContinuousClock.Instant = .now + .milliseconds(850)) throws -> Object {
        resetTargets()
        let page = try scanDocument(current(), until: deadline)
        let busy = page.busy
        let prefix = "l\(UInt32.random(in: 100000...999999))"
        let hitDeadline = min(requestDeadline, deadline, ContinuousClock.now + .milliseconds(180))
        let elements: [Object] = page.links.enumerated().map { i, link in
            let id = "\(prefix)-\(i)"
            let allowed = !readOnly && !busy && !page.truncated && link.hit(until: hitDeadline)
            if allowed { links[id] = link }
            return ["id": id, "role": "AXLink", "name": link.label, "activate": allowed]
        }
        observedDocument = page
        lastFront = page.window
        return ["app": page.window.app, "focused": page.window.id, "window": page.window.id,
                "title": page.window.title, "url": Document.displayURL(page.url), "busy": busy,
                "document_text": images ? String(page.lines.joined(separator: "\n").prefix(4096)) : "",
                "headings": images ? page.headings : [], "elements": elements, "truncated": page.truncated]
    }

    func pressLink(_ id: String) throws -> Bool {
        guard let old = observedDocument, let link = links[id] else { throw Refusal("Stale link") }
        reset()
        guard same(try current(), old.window) else { throw Refusal("Window changed") }
        let page = try scanDocument(old.window, until: .now + .milliseconds(850))
        guard !page.truncated, !page.busy, page.url == old.url, CFEqual(old.root, page.root),
              let target = page.links.first(where: { $0.matches(link) }) else {
            throw Refusal("Link or document changed. No input sent.")
        }
        guard target.hit(until: .now + .milliseconds(180)) else {
            throw Refusal("Cannot verify an exposed part of this link. No input sent.")
        }
        guard attribute(target.node, "AXURL") as? URL == link.destination,
              attribute(page.root, "AXURL") as? URL == old.url, same(try current(), old.window) else {
            throw Refusal("Link, document or visible target changed. No input sent.")
        }
        try protected.check(old.window.pid)
        try protected.check(target.node)
        guard ContinuousClock.now < requestDeadline else { throw Refusal("Link check timed out") }
        try wanted()
        return try acknowledged(AXUIElementPerformAction(target.node, kAXPressAction as CFString))
    }
}
