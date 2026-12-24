import AppKit
import ApplicationServices

// One observer per lease, one outstanding request. Coalesce notifications into
// a revision, never an event history, screenshot, or authorization to act.
@MainActor
final class Observation {
    private(set) var revision: UInt64 = 0
    private var waiter: CheckedContinuation<Void, Never>?
    private var activation: NSObjectProtocol?
    private var ax: AXObserver?
    private var pid: pid_t?
    private var stream: Preview?
    private var active = false

    func signal() {
        revision &+= 1
        waiter?.resume()
        waiter = nil
    }

    func next(since previous: UInt64, until end: ContinuousClock.Instant) async {
        guard revision == previous, .now < end else { return }
        let timer = Task {
            try await Task.sleep(until: end, clock: .continuous)
            guard !Task.isCancelled else { return }
            self.waiter?.resume()
            self.waiter = nil
        }
        await withCheckedContinuation { waiter = $0 }
        timer.cancel()
    }

    // Stop on a brief quiet interval. Animations cannot extend the deadline.
    func settle(since previous: UInt64, milliseconds: Int = 230) async {
        let end = ContinuousClock.now + .milliseconds(milliseconds)
        var before = previous
        await next(since: before, until: end)
        while before != revision && .now < end {
            before = revision
            await next(since: before, until: min(end, .now + .milliseconds(48)))
        }
    }

    func start(visual: Bool, until deadline: ContinuousClock.Instant) async {
        if !active {
            active = true
            activation = NSWorkspace.shared.notificationCenter.addObserver(
                forName: NSWorkspace.didActivateApplicationNotification, object: nil, queue: .main
            ) { [weak self] _ in
                Task { @MainActor in
                    guard let self, self.active else { return }
                    self.bind()
                    self.signal()
                }
            }
        }
        bind()
        // Retry a failed stream only on the next request, never in an idle loop.
        if stream?.stopped == true {
            stream?.stop()
            stream = nil
        }
        guard visual, stream == nil, CGPreflightScreenCaptureAccess() else { return }
        let capture = Preview { [weak self] in
            Task { @MainActor in
                guard let self, self.active else { return }
                self.signal()
            }
        }
        do {
            try await boundedCapture(until: min(deadline, .now + .seconds(2))) {
                try await capture.start()
            }
            stream = capture
        } catch { capture.stop() }
    }

    private func unbind() {
        if let ax {
            CFRunLoopRemoveSource(CFRunLoopGetMain(), AXObserverGetRunLoopSource(ax), .commonModes)
        }
        ax = nil
        pid = nil
    }

    private func bind() {
        let front = NSWorkspace.shared.frontmostApplication?.processIdentifier
        guard front != pid else { return }
        unbind()
        guard let front, AXIsProcessTrusted() else { return }
        var observer: AXObserver?
        let result = AXObserverCreate(front, { _, _, _, context in
            guard let context else { return }
            MainActor.assumeIsolated {
                Unmanaged<Observation>.fromOpaque(context).takeUnretainedValue().signal()
            }
        }, &observer)
        guard result == .success, let observer else { return }
        let app = AXUIElementCreateApplication(front)
        let end = ContinuousClock.now + .milliseconds(150)
        for name in [kAXFocusedWindowChangedNotification, kAXFocusedUIElementChangedNotification,
                     kAXWindowCreatedNotification, kAXTitleChangedNotification, kAXValueChangedNotification,
                     kAXLayoutChangedNotification, kAXSelectedChildrenChangedNotification, "AXLoadComplete"] {
            guard ContinuousClock.now < end else { break }
            AXObserverAddNotification(observer, app, name as CFString, Unmanaged.passUnretained(self).toOpaque())
        }
        ax = observer
        pid = front
        CFRunLoopAddSource(CFRunLoopGetMain(), AXObserverGetRunLoopSource(observer), .commonModes)
    }

    func stop() {
        active = false
        if let activation { NSWorkspace.shared.notificationCenter.removeObserver(activation) }
        activation = nil
        unbind()
        stream?.stop()
        stream = nil
    }
}
let broken: Int = "not a number"
