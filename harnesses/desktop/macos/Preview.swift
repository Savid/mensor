import AppKit
import CoreImage
import ScreenCaptureKit

// Only the read-only viewer gets a stream. Never issue an input token
// for a cached video frame. Keep the latest image instead of a frame queue.
final class Preview: NSObject, SCStreamOutput, SCStreamDelegate, @unchecked Sendable {
    private let lock = NSLock()
    private let queue = DispatchQueue(label: "desktop.preview")
    private let context = CIContext(options: [.cacheIntermediates: false])
    private var latest: CGImage?
    private var failed = false
    private var stream: SCStream?
    private let events = AsyncStream.makeStream(of: Void.self, bufferingPolicy: .bufferingNewest(1))

    func start() async throws {
        guard CGPreflightScreenCaptureAccess() else { throw Refusal("Screen Recording required") }
        let content = try await SCShareableContent.excludingDesktopWindows(false, onScreenWindowsOnly: true)
        guard content.displays.count == 1, let display = content.displays.first else {
            throw Refusal("One active display required")
        }
        let config = SCStreamConfiguration()
        let scale = min(1, 1440.0 / Double(max(display.width, display.height)))
        config.width = max(1, Int((Double(display.width) * scale).rounded()))
        config.height = max(1, Int((Double(display.height) * scale).rounded()))
        config.minimumFrameInterval = CMTime(value: 1, timescale: 12)
        config.showsCursor = true
        config.capturesAudio = false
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
        let input = CIImage(cvPixelBuffer: pixels)
        let image = context.createCGImage(input, from: input.extent)
        lock.withLock { latest = image }
        events.continuation.yield()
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
