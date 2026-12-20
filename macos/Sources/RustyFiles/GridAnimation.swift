import Foundation
import ImageIO

final class GridFrameCache: @unchecked Sendable {
    private struct Settings: Decodable {
        let frames_mb: Int
        let epoch: UInt64
    }

    private struct Entry {
        let url: URL
        let source: GridSource
        let image: GridPresentation
        let bytes: Int
    }

    enum Hit {
        case ready(GridPresentation)
        case poster(CGImage)
    }

    private let settings: URL
    private let lock = NSLock()
    private var limit = 128 * 1024 * 1024
    private var epoch: UInt64 = 0
    private var entries = [Entry]()
    private var watcher: Task<Void, Never>?

    init(settings: URL) {
        self.settings = settings
        watcher = Task.detached(priority: .utility) { [weak self] in
            while !Task.isCancelled {
                try? await Task.sleep(for: .seconds(1))
                guard let self else { break }
                self.lock.withLock { if !self.entries.isEmpty { self.refresh() } }
            }
        }
    }

    deinit { watcher?.cancel() }

    private func refresh() {
        guard let file = try? FileHandle(forReadingFrom: settings) else { return }
        defer { try? file.close() }
        guard let data = try? file.read(upToCount: 4096), let next = try? JSONDecoder().decode(Settings.self, from: data),
              (0...1024).contains(next.frames_mb) else { return }
        if next.epoch != epoch { entries.removeAll() }
        epoch = next.epoch
        limit = next.frames_mb * 1024 * 1024
        reserve(0, animated: true)
    }

    private func budget(animated: Bool) -> Int { animated ? limit : 16 * 1024 * 1024 }

    private func reserve(_ count: Int, animated: Bool) {
        var used = entries.reduce(0) { $0 + ($1.image.animated == animated ? $1.bytes : 0) }
        while used + count > budget(animated: animated),
              let i = entries.lastIndex(where: { $0.image.animated == animated }) {
            used -= entries.remove(at: i).bytes
        }
    }

    func generation() -> UInt64 {
        lock.withLock {
            refresh()
            return epoch
        }
    }

    func lookup(_ url: URL, source: GridSource, mode: GridRPC.Mode) -> Hit? {
        lock.withLock {
            refresh()
            func take(animated: Bool) -> GridPresentation? {
                guard let i = entries.firstIndex(where: {
                    $0.url == url && $0.source == source && $0.image.animated == animated
                }) else { return nil }
                let match = entries.remove(at: i)
                entries.insert(match, at: 0)
                return match.image
            }
            let animated = mode == .auto
            if let exact = take(animated: animated) { return .ready(exact) }
            switch take(animated: !animated) {
            case .still(let jpeg): return .poster(jpeg)
            case .animation(let movie): return .ready(.still(movie.frames[0]))
            case nil: return nil
            }
        }
    }

    func store(_ image: GridPresentation, for url: URL, source: GridSource, generation: UInt64) {
        lock.withLock {
            refresh()
            // A request already rendering when Clear was pressed cannot refill the cache.
            guard generation == epoch, !Task.isCancelled else { return }
            let bytes: Int
            switch image {
            case .still(let jpeg): bytes = jpeg.bytesPerRow * jpeg.height
            case .animation(let movie): bytes = movie.frames.reduce(0) { $0 + $1.bytesPerRow * $1.height }
            }
            guard bytes <= budget(animated: image.animated) else { return }
            entries.removeAll { $0.url == url && ($0.source != source || $0.image.animated == image.animated) }
            reserve(bytes, animated: image.animated)
            entries.insert(Entry(url: url, source: source, image: image, bytes: bytes), at: 0)
        }
    }
}

enum GridPresentation {
    case still(CGImage)
    case animation(GridAnimation)

    var animated: Bool {
        if case .animation = self { return true }
        return false
    }
}

struct GridAnimation {
    static let count = 30
    static let maxBytes = 64 * 1024 * 1024
    static let fps = 20
    let frames: [CGImage]

    func position(afterNanoseconds elapsed: UInt64) -> (index: Int, delay: UInt64) {
        let interval = UInt64(1_000_000_000 / Self.fps)
        return (Int((elapsed / interval) % UInt64(frames.count)), interval - elapsed % interval)
    }

    init(width: Int, height: Int, decode: (Int) throws -> CGImage) throws {
        guard (1...8192).contains(width), (1...8192).contains(height),
            width * height * 4 * Self.count <= Self.maxBytes
        else { throw GridFailure.invalidArtifact }
        var remaining = Self.maxBytes
        var frames = [CGImage]()
        for index in 0..<Self.count {
            try Task.checkCancellation()
            let image = try autoreleasepool { try decode(index) }
            guard image.width == width, image.height == height,
                image.bytesPerRow <= remaining / height
            else { throw GridFailure.invalidArtifact }
            remaining -= image.bytesPerRow * height
            frames.append(image)
        }
        self.frames = frames
    }

    init(data: Data, width: Int, height: Int) throws {
        try Self.checkTiming(data)
        guard let source = CGImageSourceCreateWithData(data as CFData, [kCGImageSourceShouldCache: false] as CFDictionary),
            CGImageSourceGetStatus(source) == .statusComplete, CGImageSourceGetCount(source) == Self.count
        else { throw GridFailure.invalidArtifact }
        try self.init(width: width, height: height) { index in
            guard let props = CGImageSourceCopyPropertiesAtIndex(source, index, nil) as? [CFString: Any],
                props[kCGImagePropertyPixelWidth] as? Int == width,
                props[kCGImagePropertyPixelHeight] as? Int == height,
                let image = CGImageSourceCreateImageAtIndex(source, index,
                    [kCGImageSourceShouldCacheImmediately: true] as CFDictionary),
                CGImageSourceGetStatusAtIndex(source, index) == .statusComplete
            else { throw GridFailure.invalidArtifact }
            return image
        }
    }

    // Accept only gridthumb's single AV1 track with one constant sample duration.
    // The cover item in the AVIF metadata has no playback timestamps.
    static func checkTiming(_ data: Data) throws {
        let file = try boxes(data)
        guard file["ftyp"]?.starts(with: "avis".utf8) == true,
            let movie = file["moov"], let track = try boxes(movie)["trak"],
            let media = try boxes(track)["mdia"]
        else { throw GridFailure.invalidArtifact }
        let fields = try boxes(media)
        guard let header = fields["mdhd"], header.count == 24, header.first == 0,
            let info = fields["minf"], let table = try boxes(info)["stbl"]
        else { throw GridFailure.invalidArtifact }
        let samples = try boxes(table)
        guard let description = samples["stsd"], description.dropFirst(12).starts(with: "av01".utf8),
            samples["ctts"] == nil,
            let times = samples["stts"], times.count == 16,
            word(times, 0) == 0, word(times, 4) == 1, word(times, 8) == count,
            word(times, 12) > 0, word(times, 12) * fps == word(header, 12),
            word(times, 12) * count == word(header, 16)
        else { throw GridFailure.invalidArtifact }
    }

    private static func boxes(_ data: Data) throws -> [String: Data] {
        var rest = data
        var fields: [String: Data] = [:]
        while !rest.isEmpty {
            guard rest.count >= 8, fields.count < 32 else { throw GridFailure.invalidArtifact }
            let length = word(rest, 0)
            let name = String(decoding: rest.dropFirst(4).prefix(4), as: UTF8.self)
            guard length >= 8, length <= rest.count, fields[name] == nil else { throw GridFailure.invalidArtifact }
            fields[name] = rest.prefix(length).dropFirst(8)
            rest = rest.dropFirst(length)
        }
        return fields
    }

    private static func word(_ data: Data, _ offset: Int) -> Int {
        data.dropFirst(offset).prefix(4).reduce(0) { ($0 << 8) | Int($1) }
    }
}
