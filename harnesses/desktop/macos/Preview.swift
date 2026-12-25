import AppKit
import ScreenCaptureKit

// A lease-scoped change detector. Only the previous fingerprint is retained.
final class Preview: NSObject, SCStreamOutput, SCStreamDelegate, @unchecked Sendable {
    private let lock = NSLock()
    private let queue = DispatchQueue(label: "desktop.preview")
    private var failed = false
    private var stream: SCStream?
    private let changed: @Sendable () -> Void
    private var lastPixels: Int?
    var stopped: Bool { lock.withLock { failed } }

    init(changed: @escaping @Sendable () -> Void) {
        self.changed = changed
    }

    @MainActor
    func stop() {
        stream?.stopCapture(completionHandler: nil)
        stream = nil
    }

    @MainActor func start() async throws {
        guard CGPreflightScreenCaptureAccess() else { throw Refusal("Screen Recording required") }
        let content = try await SCShareableContent.excludingDesktopWindows(false, onScreenWindowsOnly: true)
        guard let display = content.displays.first(where: { $0.displayID == CGMainDisplayID() }) else {
            throw Refusal("No main display")
        }
        try Task.checkCancellation()
        let config = SCStreamConfiguration()
        let scale = min(1, 320.0 / Double(max(display.width, display.height)))
        config.width = max(1, Int((Double(display.width) * scale).rounded()))
        config.height = max(1, Int((Double(display.height) * scale).rounded()))
        config.minimumFrameInterval = CMTime(value: 1, timescale: 12)
        config.showsCursor = false
        config.capturesAudio = false
        config.pixelFormat = kCVPixelFormatType_32BGRA
        config.queueDepth = 3
        let filter = SCContentFilter(display: display, excludingWindows: [])
        let stream = SCStream(filter: filter, configuration: config, delegate: self)
        try stream.addStreamOutput(self, type: .screen, sampleHandlerQueue: queue)
        self.stream = stream
        try await stream.startCapture()
    }

    func stream(_ stream: SCStream, didStopWithError error: Error) {
        lock.withLock { failed = true }
        changed()
    }

    func stream(_ stream: SCStream, didOutputSampleBuffer sample: CMSampleBuffer,
                of type: SCStreamOutputType) {
        guard type == .screen, sample.isValid,
              let attachments = CMSampleBufferGetSampleAttachmentsArray(sample, createIfNecessary: false)
                as? [[SCStreamFrameInfo: Any]],
              let raw = attachments.first?[.status] as? Int,
              let status = SCFrameStatus(rawValue: raw), status != .idle else { return }
        guard status == .complete, let pixels = sample.imageBuffer,
              let next = Self.fingerprint(pixels) else { return }
        if let lastPixels, lastPixels != next { changed() }
        lastPixels = next
    }

    static func fingerprint(_ pixels: CVPixelBuffer) -> Int? {
        guard CVPixelBufferGetPixelFormatType(pixels) == kCVPixelFormatType_32BGRA,
              CVPixelBufferLockBaseAddress(pixels, .readOnly) == kCVReturnSuccess else { return nil }
        defer { CVPixelBufferUnlockBaseAddress(pixels, .readOnly) }
        guard let base = CVPixelBufferGetBaseAddress(pixels) else { return nil }
        let stride = CVPixelBufferGetBytesPerRow(pixels)
        let width = CVPixelBufferGetWidth(pixels) * 4
        guard stride >= width else { return nil }
        var hash = Hasher()
        for y in 0..<CVPixelBufferGetHeight(pixels) {
            hash.combine(bytes: UnsafeRawBufferPointer(start: base + y * stride, count: width))
        }
        return hash.finalize()
    }
}
