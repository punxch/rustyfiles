import AppKit
import os

@MainActor
final class GridPreviewView: NSImageView {
    private let pane = UUID().uuidString
    private var request: Task<Void, Never>?
    private var deadline: Task<Void, Never>?
    private static let log = Logger(subsystem: "rustyfiles", category: "gridthumb")

    func clear() {
        deadline?.cancel()
        request?.cancel()
        deadline = nil
        request = nil
        image = nil
        isHidden = true
    }

    func show(load: @escaping @MainActor (String) async throws -> CGImage, fallback: @escaping @MainActor () -> Void) {
        clear()
        isHidden = false
        imageScaling = .scaleProportionallyUpOrDown
        image = NSImage(systemSymbolName: "film", accessibilityDescription: nil)
        deadline = Task { [weak self] in
            try? await Task.sleep(for: .seconds(8))
            guard !Task.isCancelled, let self else { return }
            Self.log.info("Preview timed out")
            self.clear()
            fallback()
        }
        request = Task { [weak self, pane] in
            do {
                try await Task.sleep(for: .milliseconds(100))
                let cg = try await load(pane)
                guard !Task.isCancelled, let self else { return }
                self.deadline?.cancel()
                self.image = NSImage(cgImage: cg, size: .zero)
            } catch {
                guard !Task.isCancelled, let self else { return }
                let reason = (error as? GridFailure).map { String(describing: $0) } ?? "service error"
                Self.log.info("Preview unavailable: \(reason, privacy: .public)")
                self.clear()
                fallback()
            }
        }
    }

    deinit {
        request?.cancel()
        deadline?.cancel()
    }
}
