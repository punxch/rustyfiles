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
    case unavailable, incompatible, invalidResponse, invalidArtifact, timeout, failed
}

enum GridRPC {
    static let limit = 64 * 1024
    static let jpeg = "image/jpeg"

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

        func check() throws {
            guard protocolMajor == 1, !version.isEmpty, formats.contains(jpeg) else { throw GridFailure.incompatible }
        }
    }

    struct Accepted: Decodable { let accepted: Bool }
    struct Cancelled: Decodable { let cancelled: Bool }

    struct Subscription {
        let pane: String
        let seq: Int
        let ticket: String

        var params: [String: Any] { ["pane": pane, "seq": seq, "ticket": ticket] }

        func submit(_ url: URL) -> [String: Any] {
            params.merging(["path": url.path, "mode": "static", "formats": [jpeg]]) { old, _ in old }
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
        let artifact: Artifact?

        func result(for request: Subscription, after: Int) throws -> Artifact? {
            guard ticket == request.ticket, seq == request.seq, rev >= after, rev <= 9_007_199_254_740_991
            else { throw GridFailure.invalidResponse }
            switch state {
            case "queued", "running":
                guard !final, artifact == nil else { throw GridFailure.invalidResponse }
                return nil
            case "ready":
                guard final, rev > after, let artifact else { throw GridFailure.invalidResponse }
                try artifact.validate()
                return artifact
            case "cancelled": throw CancellationError()
            case "failed": throw GridFailure.failed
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
            guard format == jpeg, (1...8192).contains(width), (1...8192).contains(height),
                width * height <= 16 * 1024 * 1024,
                relativePath.hasPrefix("assets/"), relativePath.hasSuffix(".jpg"),
                components.allSatisfy({ part in
                    !part.isEmpty && !part.hasPrefix(".") && !part.hasSuffix(".") &&
                        part.allSatisfy { $0.isASCII && ($0.isLetter || $0.isNumber || "._-".contains($0)) }
                })
            else { throw GridFailure.invalidArtifact }
        }

        func read(in directory: URL) throws -> CGImage {
            try validate()
            // Have the kernel reject a link in any component during the open itself.
            let fd = open(directory.path + "/" + relativePath, O_CLOEXEC | O_NOFOLLOW_ANY | O_RDONLY | O_NONBLOCK)
            guard fd >= 0 else { throw GridFailure.invalidArtifact }
            defer { close(fd) }
            var info = stat()
            guard fstat(fd, &info) == 0, (info.st_mode & S_IFMT) == S_IFREG, info.st_nlink == 1,
                info.st_size > 0, info.st_size <= 16 * 1024 * 1024,
                let data = try FileHandle(fileDescriptor: fd, closeOnDealloc: false).read(upToCount: Int(info.st_size)),
                data.count == info.st_size, data.suffix(2) == Data([0xff, 0xd9]),
                let source = CGImageSourceCreateWithData(data as CFData, nil),
                CGImageSourceGetType(source) as String? == UTType.jpeg.identifier,
                CGImageSourceGetCount(source) == 1, CGImageSourceGetStatus(source) == .statusComplete,
                let props = CGImageSourceCopyPropertiesAtIndex(source, 0, nil) as? [CFString: Any],
                props[kCGImagePropertyPixelWidth] as? Int == width, props[kCGImagePropertyPixelHeight] as? Int == height,
                let image = CGImageSourceCreateImageAtIndex(source, 0, [kCGImageSourceShouldCacheImmediately: true] as CFDictionary),
                image.width == width, image.height == height, CGImageSourceGetStatusAtIndex(source, 0) == .statusComplete
            else { throw GridFailure.invalidArtifact }
            return image
        }
    }
}
