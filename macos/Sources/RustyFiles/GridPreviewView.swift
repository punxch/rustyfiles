import AppKit
import os

@MainActor
final class GridPreviewView: NSImageView {
    typealias Load = @MainActor (GridPane, @escaping GridInterim) async throws -> GridPresentation
    private let pane = GridPane()
    private var pending: (load: Load, fallback: @MainActor () -> Void)?
    private var displayed = false
    private var request: Task<Void, Never>?
    private var deadline: Task<Void, Never>?
    private static let log = Logger(subsystem: "rustyfiles", category: "gridthumb")

    var active = true {
        didSet {
            guard active != oldValue else { return }
            if active { start() } else { stop() }
        }
    }

    private func stop() {
        deadline?.cancel()
        request?.cancel()
        deadline = nil
        request = nil
    }

    func clear() {
        stop()
        pending = nil
        displayed = false
        image = nil
        isHidden = true
    }

    func show(load: @escaping Load, fallback: @escaping @MainActor () -> Void) {
        clear()
        isHidden = false
        imageScaling = .scaleProportionallyUpOrDown
        image = NSImage(systemSymbolName: "film", accessibilityDescription: nil)
        pending = (load, fallback)
        if active { start() }
    }

    private func fail(_ error: Error) {
        let reason = (error as? GridFailure).map { String(describing: $0) } ?? "service error"
        Self.log.info("Preview unavailable: \(reason, privacy: .public)")
        let fallback = pending?.fallback
        pending = nil
        stop()
        if !displayed || (error as? GridFailure) == .sourceChanged {
            clear()
            fallback?()
        }
    }

    private func setDeadline(seconds: Int) {
        deadline?.cancel()
        deadline = Task { [weak self] in
            try? await Task.sleep(for: .seconds(seconds))
            if !Task.isCancelled { self?.fail(GridFailure.timeout) }
        }
    }

    private func start() {
        guard let load = pending?.load else { return }
        setDeadline(seconds: 8)
        request = Task { [weak self, pane] in
            do {
                try await Task.sleep(for: .milliseconds(100))
                let result = try await load(pane) { [weak self] jpeg in
                    try Task.checkCancellation()
                    self?.image = NSImage(cgImage: jpeg, size: .zero)
                    self?.displayed = true
                    self?.setDeadline(seconds: 12)
                }
                try Task.checkCancellation()
                self?.deadline?.cancel()
                self?.displayed = true
                switch result {
                case .still(let image):
                    self?.image = NSImage(cgImage: image, size: .zero)
                    self?.pending = nil
                case .animation(let animation):
                    let frames = animation.frames.map { NSImage(cgImage: $0, size: .zero) }
                    let start = DispatchTime.now().uptimeNanoseconds
                    while !Task.isCancelled {
                        let elapsed = DispatchTime.now().uptimeNanoseconds - start
                        let position = animation.position(afterNanoseconds: elapsed)
                        self?.image = frames[position.index]
                        try await Task.sleep(nanoseconds: position.delay)
                    }
                }
            } catch {
                if !Task.isCancelled { self?.fail(error) }
            }
        }
    }

    deinit {
        request?.cancel()
        deadline?.cancel()
    }
}
