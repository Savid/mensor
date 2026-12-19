import AppKit
import CoreImage
import ScreenCaptureKit

// The viewer keeps one image. A change observer only receives a signal.
// Neither stream can issue an input token.
final class Preview: NSObject, SCStreamOutput, SCStreamDelegate, @unchecked Sendable {
    private let lock = NSLock()
    private let queue = DispatchQueue(label: "desktop.preview")
    private let context = CIContext(options: [.cacheIntermediates: false])
    private var latest: CGImage?
    private var failed = false
    private var stream: SCStream?
    private let changed: (@Sendable () -> Void)?
    private var lastPixels: Int?
    private let events = AsyncStream.makeStream(of: Void.self, bufferingPolicy: .bufferingNewest(1))

    init(changed: (@Sendable () -> Void)? = nil) {
        self.changed = changed
    }

    func stop() {
        stream?.stopCapture(completionHandler: nil)
        stream = nil
    }

    func start() async throws {
        guard CGPreflightScreenCaptureAccess() else { throw Refusal("Screen Recording required") }
        let content = try await SCShareableContent.excludingDesktopWindows(false, onScreenWindowsOnly: true)
        guard content.displays.count == 1, let display = content.displays.first else {
            throw Refusal("One active display required")
        }
        let config = SCStreamConfiguration()
        let scale = min(1, (changed == nil ? 1440.0 : 320.0) / Double(max(display.width, display.height)))
        config.width = max(1, Int((Double(display.width) * scale).rounded()))
        config.height = max(1, Int((Double(display.height) * scale).rounded()))
        config.minimumFrameInterval = CMTime(value: 1, timescale: 12)
        config.showsCursor = changed == nil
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
        events.continuation.finish()
    }

    func stream(_ stream: SCStream, didOutputSampleBuffer sample: CMSampleBuffer,
                of type: SCStreamOutputType) {
        guard type == .screen, sample.isValid,
              let attachments = CMSampleBufferGetSampleAttachmentsArray(sample, createIfNecessary: false)
                as? [[SCStreamFrameInfo: Any]],
              let raw = attachments.first?[.status] as? Int,
              let status = SCFrameStatus(rawValue: raw), status != .idle else { return }
        guard status == .complete, let pixels = sample.imageBuffer else {
            lock.withLock { latest = nil }
            return
        }
        if let changed {
            // A VM can deliver complete buffers even on a static display.
            // Hash visible rows only. Padding can change between buffers.
            guard let next = Self.fingerprint(pixels) else { return }
            if let lastPixels, lastPixels != next { changed() }
            lastPixels = next
            return
        }
        let input = CIImage(cvPixelBuffer: pixels)
        let image = context.createCGImage(input, from: input.extent)
        lock.withLock { latest = image }
        events.continuation.yield()
    }

    static func fingerprint(_ pixels: CVPixelBuffer) -> Int? {
        guard CVPixelBufferGetPixelFormatType(pixels) == kCVPixelFormatType_32BGRA,
              CVPixelBufferLockBaseAddress(pixels, .readOnly) == kCVReturnSuccess else { return nil }
        defer { CVPixelBufferUnlockBaseAddress(pixels, .readOnly) }
        guard let base = CVPixelBufferGetBaseAddress(pixels) else { return nil }
        let stride = CVPixelBufferGetBytesPerRow(pixels)
        let width = CVPixelBufferGetWidth(pixels) * 4
        var hash = Hasher()
        for y in 0..<CVPixelBufferGetHeight(pixels) {
            hash.combine(bytes: UnsafeRawBufferPointer(start: base + y * stride, count: width))
        }
        return hash.finalize()
    }

    @MainActor func run() async throws {
        try await start()
        var previous: CGImage?
        var sent = ContinuousClock.now
        let heartbeat = Task {
            while !Task.isCancelled {
                try await Task.sleep(for: .seconds(2))
                events.continuation.yield()
            }
        }
        defer { heartbeat.cancel() }
        for await _ in events.stream {
            let (image, ended) = lock.withLock { (latest, failed) }
            if ended { return }
            guard let image else { continue }
            if image === previous {
                if ContinuousClock.now - sent >= .seconds(1) {
                    try FileHandle.standardOutput.write(contentsOf: Data(count: 4))
                    sent = .now
                }
                continue
            }
            guard let data = NSBitmapImageRep(cgImage: image).representation(
                using: .jpeg, properties: [.compressionFactor: 0.78]), data.count <= 4_194_304 else { return }
            var length = UInt32(data.count).bigEndian
            var output = withUnsafeBytes(of: &length) { Data($0) }
            output.append(data)
            try FileHandle.standardOutput.write(contentsOf: output)
            previous = image
            sent = ContinuousClock.now
        }
    }
}
