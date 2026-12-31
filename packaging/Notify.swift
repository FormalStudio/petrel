import AppKit
import ScreenCaptureKit
import Vision

// The composer can overlap the bottom of the link. Aim inside the visible lettering.
struct Target: Codable {
    let pid: pid_t
    let window: CGWindowID
    let x: CGFloat
    let y: CGFloat
}

@main
struct Notify {
    static func words(_ text: String) -> String {
        text.replacingOccurrences(of: "’", with: "'")
            .replacingOccurrences(of: "“", with: "\"")
            .replacingOccurrences(of: "”", with: "\"")
            .lowercased().split(whereSeparator: { $0.isWhitespace }).joined(separator: " ")
    }

    static func locate(in window: SCWindow, expected: String) async throws -> CGPoint? {
        let filter = SCContentFilter(desktopIndependentWindow: window)
        let config = SCStreamConfiguration()
        let frame = window.frame
        config.width = Int(frame.width * 2)
        config.height = Int(frame.height * 2)
        config.scalesToFit = true
        config.showsCursor = false
        config.ignoreShadowsSingleWindow = true
        let image = try await SCScreenshotManager.captureImage(contentFilter: filter, configuration: config)
        let request = VNRecognizeTextRequest()
        request.recognitionLanguages = ["en-US"]
        request.usesLanguageCorrection = false
        try VNImageRequestHandler(cgImage: image).perform([request])
        var labels = [CGRect]()
        var receipts = [CGRect]()
        var outgoing = [(String, CGRect)]()
        for observation in request.results ?? [] {
            guard let match = observation.topCandidates(1).first, match.confidence >= 0.7 else { continue }
            let box = observation.boundingBox
            let rect = CGRect(x: box.minX * frame.width, y: (1 - box.maxY) * frame.height,
                              width: box.width * frame.width, height: box.height * frame.height)
            guard rect.minX > frame.width * 0.3, rect.midY > frame.height * 0.45 else { continue }
            let text = words(match.string)
            switch text {
            case "notify anyway": labels.append(rect)
            case "delivered quietly": receipts.append(rect)
            default: outgoing.append((text, rect))
            }
        }
        guard labels.count == 1, let label = labels.first,
              receipts.count == 1, let receipt = receipts.first,
              receipt.maxX > frame.width * 0.85, label.maxX < receipt.minX,
              (15...100).contains(label.midY - receipt.midY),
              (40...180).contains(frame.height - label.midY) else { return nil }
        // The sidebar selection can update before the transcript does.
        let lines = outgoing.filter { _, box in
            box.maxX > frame.width * 0.75 && box.maxY <= receipt.minY + 2 && receipt.minY - box.maxY < 48
        }
        guard let last = lines.max(by: { $0.1.maxY < $1.1.maxY }),
              !last.0.isEmpty, expected == last.0 || expected.hasSuffix(" " + last.0) else { return nil }
        return CGPoint(x: label.midX, y: label.minY + label.height * 0.4)
    }

    static func main() async {
        alarm(6)
        _ = CGMainDisplayID()
        guard CGPreflightScreenCaptureAccess() else { exit(2) }
        let expected = words(String(decoding: FileHandle.standardInput.readDataToEndOfFile(), as: UTF8.self))
        guard !expected.isEmpty else { exit(3) }
        do {
            let content = try await SCShareableContent.excludingDesktopWindows(true, onScreenWindowsOnly: true)
            let windows = content.windows.filter {
                $0.owningApplication?.bundleIdentifier == "com.apple.MobileSMS" && $0.windowLayer == 0
            }
            guard windows.count == 1, let window = windows.first, let app = window.owningApplication,
                  window.frame.width > 400, window.frame.height > 300,
                  let point = try await locate(in: window, expected: expected),
                  let again = try await locate(in: window, expected: expected),
                  abs(point.x - again.x) < 2, abs(point.y - again.y) < 2 else { exit(3) }
            let target = Target(pid: app.processID, window: window.windowID, x: point.x, y: point.y)
            FileHandle.standardOutput.write(try JSONEncoder().encode(target))
        } catch {
            exit(4)
        }
    }
}
