import Foundation
import ImageIO
import UniformTypeIdentifiers

struct GridSource: Equatable {
    static func supports(_ url: URL) -> Bool {
        url.isFileURL && (url.host ?? "").isEmpty &&
            ["mp4", "mkv", "mov", "avi", "webm"].contains(url.pathExtension.lowercased())
    }

    let device: dev_t
    let inode: ino_t
    let size: off_t
    let seconds: Int
    let nanos: Int

    init?(_ url: URL) {
        var info = stat()
        guard Self.supports(url), lstat(url.path, &info) == 0,
            (info.st_mode & S_IFMT) == S_IFREG,
            info.st_flags & 0x4000_0000 == 0, // SF_DATALESS, including File Provider placeholders
            let values = try? url.resourceValues(forKeys: [.volumeIsLocalKey, .ubiquitousItemDownloadingStatusKey]),
            values.volumeIsLocal == true, values.ubiquitousItemDownloadingStatus != .notDownloaded
        else { return nil }
        device = info.st_dev
        inode = info.st_ino
        size = info.st_size
        seconds = info.st_mtimespec.tv_sec
        nanos = info.st_mtimespec.tv_nsec
    }
}

enum GridFailure: Error {
    case unavailable, incompatible, invalidResponse, invalidArtifact, timeout, failed, sourceChanged, animationUnavailable
}

enum GridRPC {
    static let limit = 64 * 1024
    static let jpeg = "image/jpeg"
    static let sequence = "image/avif-sequence"

    static func openFile(_ relativePath: String, in directory: URL, flags: Int32) -> Int32 {
        let root = open(directory.path, O_RDONLY | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC)
        guard root >= 0 else { return -1 }
        defer { close(root) }
        return openat(root, relativePath, flags | O_CLOEXEC | O_NOFOLLOW_ANY | O_NONBLOCK)
    }

    enum Mode: String {
        case still = "static", auto
    }

    struct Hello: Decodable {
        let protocolMajor: Int
        let session: String
        let port: UInt16

        func endpoint(for expected: String) throws -> URL {
            guard protocolMajor == 1, session == expected, port > 0,
                let url = URL(string: "http://127.0.0.1:\(port)/rpc")
            else { throw GridFailure.incompatible }
            return url
        }
    }

    struct Reply<Value: Decodable>: Decodable {
        let jsonrpc: String
        let id: String
        let result: Value
        let error: RPCError?
        struct RPCError: Decodable { let code: Int }
    }

    static func decode<Value: Decodable>(_ type: Value.Type, from data: Data, id: String) throws -> Value {
        guard data.count <= limit else { throw GridFailure.invalidResponse }
        let reply = try JSONDecoder().decode(Reply<Value>.self, from: data)
        guard reply.id == id, reply.jsonrpc == "2.0", reply.error == nil else { throw GridFailure.invalidResponse }
        return reply.result
    }

    struct Capabilities: Decodable {
        let protocolMajor: Int
        let version: String
        let formats: [String]

        @discardableResult
        func check(allowAnimation: Bool = false) throws -> Mode {
            guard protocolMajor == 1, !version.isEmpty, formats.contains(jpeg) else { throw GridFailure.incompatible }
            return allowAnimation && formats.contains(sequence) ? .auto : .still
        }
    }

    struct Accepted: Decodable { let accepted: Bool }
    struct Cancelled: Decodable { let cancelled: Bool }

    struct Subscription {
        let pane: String
        let seq: Int
        let ticket: String
        var mode: Mode = .still

        var params: [String: Any] { ["pane": pane, "seq": seq, "ticket": ticket] }

        func submit(_ url: URL) -> [String: Any] {
            let formats = mode == .auto ? [jpeg, sequence] : [jpeg]
            return params.merging(["path": url.path, "mode": mode.rawValue, "formats": formats]) { old, _ in old }
        }

        func wait(after: Int) -> [String: Any] {
            ["ticket": ticket, "after": after, "waitMs": 1000]
        }
    }

    struct Status: Decodable {
        let ticket: String
        let seq: Int
        let rev: Int
        let state: String
        let final: Bool
        let paused: Bool?
        let artifact: Artifact?
        let reason: String?

        func result(for request: Subscription, after: Int) throws -> Artifact? {
            guard ticket == request.ticket, seq == request.seq, rev >= after, rev <= 9_007_199_254_740_991
            else { throw GridFailure.invalidResponse }
            switch state {
            case "queued", "running":
                guard !final, artifact == nil else { throw GridFailure.invalidResponse }
                return nil
            case "ready":
                guard let artifact, final || (request.mode == .auto && artifact.format == jpeg),
                    request.mode == .auto || artifact.format == jpeg
                else { throw GridFailure.invalidResponse }
                try artifact.validate()
                if rev == after && !final && after > 0 { return nil }
                guard rev > after else { throw GridFailure.invalidResponse }
                return artifact
            case "cancelled": throw CancellationError()
            case "failed": throw reason == "source_changed" ? GridFailure.sourceChanged : GridFailure.failed
            default: throw GridFailure.invalidResponse
            }
        }
    }

    struct Artifact: Decodable {
        let relativePath: String
        let format: String
        let width: Int
        let height: Int

        private var components: [String] { relativePath.components(separatedBy: "/") }

        fileprivate func validate() throws {
            guard (1...8192).contains(width), (1...8192).contains(height),
                width * height <= 16 * 1024 * 1024,
                relativePath.hasPrefix("assets/"),
                (format == jpeg && relativePath.hasSuffix(".jpg")) ||
                    (format == sequence && relativePath.hasSuffix(".avif")),
                components.allSatisfy({ part in
                    !part.isEmpty && !part.hasPrefix(".") && !part.hasSuffix(".") &&
                        part.allSatisfy { $0.isASCII && ($0.isLetter || $0.isNumber || "._-".contains($0)) }
                })
            else { throw GridFailure.invalidArtifact }
        }

        func read(in directory: URL) throws -> GridPresentation {
            try validate()
            let fd = GridRPC.openFile(relativePath, in: directory, flags: O_RDONLY)
            guard fd >= 0 else { throw GridFailure.invalidArtifact }
            defer { close(fd) }
            var info = stat()
            guard fstat(fd, &info) == 0, (info.st_mode & S_IFMT) == S_IFREG, info.st_nlink == 1,
                info.st_size > 0, info.st_size <= 16 * 1024 * 1024,
                let data = try FileHandle(fileDescriptor: fd, closeOnDealloc: false).read(upToCount: Int(info.st_size)),
                data.count == info.st_size
            else { throw GridFailure.invalidArtifact }
            if format == sequence {
                return .animation(try GridAnimation(data: data, width: width, height: height))
            }
            guard data.suffix(2) == Data([0xff, 0xd9]),
                let source = CGImageSourceCreateWithData(data as CFData, nil),
                CGImageSourceGetType(source) as String? == UTType.jpeg.identifier,
                CGImageSourceGetCount(source) == 1, CGImageSourceGetStatus(source) == .statusComplete,
                let props = CGImageSourceCopyPropertiesAtIndex(source, 0, nil) as? [CFString: Any],
                props[kCGImagePropertyPixelWidth] as? Int == width, props[kCGImagePropertyPixelHeight] as? Int == height,
                let image = CGImageSourceCreateImageAtIndex(source, 0, [kCGImageSourceShouldCacheImmediately: true] as CFDictionary),
                image.width == width, image.height == height, CGImageSourceGetStatusAtIndex(source, 0) == .statusComplete
            else { throw GridFailure.invalidArtifact }
            return .still(image)
        }
    }
}
