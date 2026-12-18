import Foundation
import ImageIO

enum GridPresentation {
    case still(CGImage)
    case animation(GridAnimation)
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
