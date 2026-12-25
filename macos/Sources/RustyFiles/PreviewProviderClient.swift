import Foundation
import ImageIO
import os

typealias GridInterim = @MainActor (CGImage) throws -> Void

@MainActor
final class GridPane {
    var paused: (() -> Void)?
    private let id = UUID().uuidString
    private var seq = 0

    func load(_ mode: GridRPC.Mode,
              fetch: (GridRPC.Subscription) async throws -> GridPresentation) async throws -> GridPresentation {
        func next(_ mode: GridRPC.Mode) throws -> GridRPC.Subscription {
            try Task.checkCancellation()
            seq += 1
            return GridRPC.Subscription(pane: id, seq: seq, ticket: UUID().uuidString, mode: mode)
        }
        do {
            return try await fetch(next(mode))
        } catch GridFailure.animationUnavailable where mode == .auto {
            return try await fetch(next(.still))
        }
    }
}

@MainActor
final class PreviewProviderClient {
    static let shared = PreviewProviderClient { Addons.program("gridthumb") }
    private let locate: @Sendable () -> URL?
    private var launch: Task<GridSession, Error>?
    private weak var connected: GridSession?
    private var stopping: Task<Void, Never>?
    private var epoch = 0
    private var desktop: GridEndpoint?

    init(locate: @escaping @Sendable () -> URL?) { self.locate = locate }

    var hasSession: Bool { launch != nil || stopping != nil }

    @discardableResult
    func stop() -> Task<Void, Never> {
        epoch += 1
        connected = nil
        if let launch {
            self.launch = nil
            launch.cancel()
            stopping = Task.detached {
                let session = try? await launch.value
                session?.close()
            }
        }
        return stopping ?? Task {}
    }

    private func connect() async throws -> GridSession {
        try Task.checkCancellation()
        let before = epoch
        let found = try await Task.detached(priority: .userInitiated) { try GridEndpoint.discover() }.value
        guard before == epoch else { throw CancellationError() }
        if found != desktop {
            stop()
            // A desktop quit must not bring up an independent renderer.
            guard let found else { throw GridFailure.unavailable }
            desktop = found
        }
        let current = epoch
        if launch == nil {
            launch = Task.detached(priority: .userInitiated) { [locate, stopping] in
                await stopping?.value
                try Task.checkCancellation()
                guard let program = locate() else { throw GridFailure.unavailable }
                return try await GridSession.start(program, desktop: found)
            }
        }
        guard let launch else { throw GridFailure.unavailable }
        do {
            let session = try await launch.value
            guard epoch == current else { throw CancellationError() }
            connected = session
            return session
        } catch {
            if epoch == current {
                self.launch = nil
                epoch += 1
            }
            throw error
        }
    }

    func preview(_ url: URL, pane: GridPane, interim: @escaping GridInterim) async throws -> GridPresentation {
        let startingEpoch = epoch
        let selected = ContinuousClock.now
        let animate = AppSettings.gridAnimation
        let (source, hit) = try await Task.detached(priority: .userInitiated) { [connected, desktop] () throws -> (GridSource, GridFrameCache.Hit?) in
            guard let source = GridSource(url) else { throw GridFailure.unavailable }
            guard let connected, connected.running,
                  let hit = connected.cached(url, source: source, animate: animate),
                  try GridEndpoint.discover() == desktop else { return (source, nil) }
            return (source, hit)
        }.value
        try Task.checkCancellation()
        guard epoch == startingEpoch else { throw CancellationError() }
        let hasPoster: Bool
        switch hit {
        case .ready(let image): return image
        case .poster(let jpeg):
            try interim(jpeg)
            hasPoster = true
        case nil: hasPoster = false
        }
        try await Task.sleep(until: selected.advanced(by: .milliseconds(100)), clock: .continuous)
        guard epoch == startingEpoch else { throw CancellationError() }
        for attempt in 0...1 {
            let session = try await connect()
            let current = epoch
            var canReconnect = attempt == 0
            do {
                let mode: GridRPC.Mode = animate ? session.mode : .still
                let image = try await pane.load(mode) { request in
                    guard current == self.epoch else { throw CancellationError() }
                    if request.mode != mode { canReconnect = false }
                    return try await session.preview(url, source: source, request: request, paused: {
                        if !Task.isCancelled && current == self.epoch { pane.paused?() }
                    }) { image in
                        try Task.checkCancellation()
                        guard current == self.epoch, session.running else { throw GridFailure.unavailable }
                        canReconnect = false
                        if !hasPoster { try interim(image) }
                    }
                }
                try Task.checkCancellation()
                guard current == epoch, session.running else { throw GridFailure.unavailable }
                return image
            } catch {
                try Task.checkCancellation()
                guard canReconnect, !session.running, current == epoch else { throw error }
                stop()
            }
        }
        throw GridFailure.unavailable
    }
}

private final class NoRedirect: NSObject, URLSessionTaskDelegate {
    func urlSession(_ session: URLSession, task: URLSessionTask,
        willPerformHTTPRedirection response: HTTPURLResponse, newRequest request: URLRequest,
        completionHandler: @escaping (URLRequest?) -> Void) {
        completionHandler(nil)
    }
}

private struct GridEndpoint: Decodable, Equatable, Sendable {
    let protocolMajor: Int
    let port: UInt16
    let token: String

    static var directory: URL {
        let environment = ProcessInfo.processInfo.environment
        return environment["GRIDTHUMB_RUNTIME_DIR"].map { URL(fileURLWithPath: $0, isDirectory: true) }
            ?? FileManager.default.homeDirectoryForCurrentUser.appendingPathComponent("Library/Caches/Gridthumb")
    }

    static func discover() throws -> Self? {
        let base = directory
        let fd = GridRPC.openFile("service-v1.json", in: base, flags: O_RDONLY)
        guard fd >= 0 else {
            if errno == ENOENT { return nil }
            throw GridFailure.unavailable
        }
        let file = FileHandle(fileDescriptor: fd, closeOnDealloc: true)
        var info = stat()
        guard fstat(fd, &info) == 0, info.st_uid == geteuid(), (info.st_mode & S_IFMT) == S_IFREG,
              info.st_mode & 0o077 == 0, info.st_size > 0, info.st_size <= 4096,
              let bytes = try file.read(upToCount: 4096) else { throw GridFailure.invalidResponse }
        let endpoint = try JSONDecoder().decode(Self.self, from: bytes)
        guard endpoint.protocolMajor == 1, endpoint.port > 0, endpoint.token.utf8.count == 64,
              endpoint.token.allSatisfy(\.isHexDigit) else { throw GridFailure.incompatible }
        return endpoint
    }
}

struct GridSessionCache {
    let directory: URL
    private let lease: FileHandle

    static func root() throws -> URL {
        try FileManager.default.url(for: .cachesDirectory, in: .userDomainMask, appropriateFor: nil, create: false)
            .resolvingSymlinksInPath().appendingPathComponent("rustyfiles/gridthumb", isDirectory: true)
    }

    private static func plainDirectory(_ url: URL) -> Bool {
        var info = stat()
        return lstat(url.path, &info) == 0 && info.st_uid == geteuid() && info.st_mode & S_IFMT == S_IFDIR
    }

    static func clean(in root: URL) {
        let fm = FileManager.default
        guard plainDirectory(root.deletingLastPathComponent()), plainDirectory(root),
              let names = try? fm.contentsOfDirectory(atPath: root.path) else { return }
        for name in names where name.utf8.count == 32 && name.allSatisfy(\.isHexDigit) {
            let dir = root.appendingPathComponent(name, isDirectory: true)
            guard plainDirectory(dir), let files = try? fm.contentsOfDirectory(atPath: dir.path),
                  files.allSatisfy({ ["assets", ".client", ".gridthumb.lock"].contains($0) }) else { continue }
            // Older private sessions had only a service lock. Give the service time to acquire it.
            if !files.contains(".client") {
                guard files.contains(".gridthumb.lock"),
                      let changed = try? dir.resourceValues(forKeys: [.contentModificationDateKey]).contentModificationDate,
                      changed.timeIntervalSinceNow < -60 else { continue }
            }
            var locks = [Int32]()
            defer { for fd in locks { Darwin.close(fd) } }
            let idle = files.filter { $0 != "assets" }.allSatisfy { name in
                let fd = GridRPC.openFile(name, in: dir, flags: O_RDWR | O_NONBLOCK)
                guard fd >= 0 else { return false }
                locks.append(fd)
                var info = stat()
                return fstat(fd, &info) == 0 && info.st_uid == geteuid() && info.st_mode & S_IFMT == S_IFREG
                    && info.st_nlink == 1 && info.st_size == 0 && flock(fd, LOCK_EX | LOCK_NB) == 0
            }
            if idle { discard(dir) }
        }
    }

    private static func discard(_ dir: URL) {
        guard plainDirectory(dir) else { return }
        let assets = dir.appendingPathComponent("assets", isDirectory: true)
        // Keep the locks on disk until the last picture is gone, even if removal is interrupted.
        var info = stat()
        if lstat(assets.path, &info) == 0 {
            guard info.st_uid == geteuid(), info.st_mode & S_IFMT == S_IFDIR else { return }
            do { try FileManager.default.removeItem(at: assets) } catch { return }
        } else if errno != ENOENT { return }
        try? FileManager.default.removeItem(at: dir)
    }

    init(root: URL, session: String) throws {
        let fm = FileManager.default
        try fm.createDirectory(at: root, withIntermediateDirectories: true, attributes: [.posixPermissions: 0o700])
        guard Self.plainDirectory(root.deletingLastPathComponent()), Self.plainDirectory(root) else { throw GridFailure.unavailable }
        Self.clean(in: root)
        directory = root.appendingPathComponent(session, isDirectory: true)
        guard mkdir(directory.path, 0o700) == 0 else { throw GridFailure.unavailable }
        // Acquire the lock at creation so a simultaneous startup cannot claim this session.
        let fd = Darwin.open(directory.appendingPathComponent(".client").path,
                             O_RDWR | O_CREAT | O_EXCL | O_EXLOCK | O_NONBLOCK | O_CLOEXEC, 0o600)
        guard fd >= 0 else {
            rmdir(directory.path)
            throw GridFailure.unavailable
        }
        lease = FileHandle(fileDescriptor: fd, closeOnDealloc: true)
    }

    func remove() {
        Self.discard(directory)
        try? lease.close()
    }
}

private final class GridSession: @unchecked Sendable {
    private let process: Process?
    private let input: FileHandle?
    private let endpoint: URL
    private let token: String
    private let cache: GridSessionCache
    private let http: URLSession
    private let frames = GridFrameCache(settings: GridEndpoint.directory.appendingPathComponent("cache-v1.json"))
    private(set) var mode: GridRPC.Mode = .still
    var running: Bool { process?.isRunning ?? true }

    func cached(_ url: URL, source: GridSource, animate: Bool) -> GridFrameCache.Hit? {
        frames.lookup(url, source: source, mode: animate ? mode : .still)
    }

    private init(process: Process?, input: FileHandle?, endpoint: URL, token: String, cache: GridSessionCache) {
        self.process = process
        self.input = input
        self.endpoint = endpoint
        self.token = token
        self.cache = cache
        let config = URLSessionConfiguration.ephemeral
        config.connectionProxyDictionary = [:]
        config.urlCredentialStorage = nil
        config.httpShouldSetCookies = false
        config.timeoutIntervalForResource = 2
        http = URLSession(configuration: config, delegate: NoRedirect(), delegateQueue: nil)
    }

    private static func randomHex(bytes: Int) -> String {
        var rng = SystemRandomNumberGenerator()
        return (0..<bytes).map { _ in String(format: "%02x", UInt8.random(in: .min ... .max, using: &rng)) }.joined()
    }

    static func start(_ program: URL, desktop: GridEndpoint?) async throws -> GridSession {
        let secret = randomHex(bytes: 32), session = randomHex(bytes: 16)
        let cache = try GridSessionCache(root: GridSessionCache.root(), session: session)
        let directory = cache.directory
        if let desktop {
            do {
                let endpoint = try GridRPC.Hello(protocolMajor: 1, session: session, port: desktop.port).endpoint(for: session)
                let service = GridSession(process: nil, input: nil, endpoint: endpoint, token: secret, cache: cache)
                struct Registration: Decodable { let session: String; let protocolMajor: Int }
                let reply: Registration = try await service.call("session.open", [
                    "token": secret, "session": session, "cacheDir": directory.path, "protocolMajor": 1
                ], registration: desktop.token)
                guard reply.protocolMajor == 1, reply.session == session else { throw GridFailure.invalidResponse }
                let caps: GridRPC.Capabilities = try await service.call("capabilities", ["protocolMajor": 1])
                service.mode = try caps.check(allowAnimation: true)
                return service
            } catch {
                cache.remove()
                throw error
            }
        }
        let process = Process(), input = Pipe(), output = Pipe(), diagnostics = Pipe()
        process.executableURL = program
        process.arguments = ["serve", "--transport", "http"]
        process.standardInput = input
        process.standardOutput = output
        process.standardError = diagnostics
        let deadline = ProcessInfo.processInfo.systemUptime + 3
        do {
            var body = try JSONSerialization.data(withJSONObject: [
                "token": secret, "session": session, "cacheDir": directory.path, "protocolMajor": 1, "persistentCache": true
            ])
            body.append(10)
            // Write before spawn so a child exiting immediately cannot raise SIGPIPE in the host.
            guard body.count <= 4096 else { throw GridFailure.invalidResponse }
            try input.fileHandleForWriting.write(contentsOf: body)
            try process.run()
            DispatchQueue.global(qos: .utility).async { [reader = diagnostics.fileHandleForReading] in
                var bytes = 0
                while let n = autoreleasepool(invoking: { try? reader.read(upToCount: 8192)?.count }), n > 0 {
                    bytes += n
                }
                if bytes > 0 {
                    Logger(subsystem: "rustyfiles", category: "gridthumb").debug("Gridthumb wrote \(bytes) diagnostic bytes")
                }
            }
            let hello = try readHello(output.fileHandleForReading, deadline: deadline)
            let service = try GridSession(process: process, input: input.fileHandleForWriting,
                endpoint: hello.endpoint(for: session), token: secret, cache: cache)
            try Task.checkCancellation()
            let remaining = deadline - ProcessInfo.processInfo.systemUptime
            guard remaining > 0 else { throw GridFailure.timeout }
            let caps: GridRPC.Capabilities = try await service.call("capabilities", ["protocolMajor": 1], timeout: remaining)
            service.mode = try caps.check(allowAnimation: true)
            guard ProcessInfo.processInfo.systemUptime < deadline else { throw GridFailure.timeout }
            return service
        } catch {
            shutdown(process, input: input.fileHandleForWriting, cache: cache)
            throw error
        }
    }

    private static func readHello(_ output: FileHandle, deadline: TimeInterval) throws -> GridRPC.Hello {
        var poller = pollfd(fd: output.fileDescriptor, events: Int16(POLLIN), revents: 0)
        var line = Data()
        while line.count < 4096 {
            try Task.checkCancellation()
            let remaining = deadline - ProcessInfo.processInfo.systemUptime
            guard remaining > 0 else { throw GridFailure.timeout }
            let available = poll(&poller, 1, Int32(min(100, remaining * 1000)))
            if available == 0 { continue }
            guard available > 0, let byte = try output.read(upToCount: 1)?.first else { throw GridFailure.unavailable }
            if byte == 10 { return try JSONDecoder().decode(GridRPC.Hello.self, from: line) }
            line.append(byte)
        }
        throw GridFailure.invalidResponse
    }

    deinit {
        http.invalidateAndCancel()
    }

    func close() {
        Self.shutdown(process, input: input, cache: cache)
    }

    private static func shutdown(_ process: Process?, input: FileHandle?, cache: GridSessionCache) {
        try? input?.close()
        if let process {
            for _ in 0..<100 where process.isRunning { Thread.sleep(forTimeInterval: 0.01) }
            if process.isRunning { kill(process.processIdentifier, SIGKILL); process.waitUntilExit() }
        }
        cache.remove()
    }

    private func call<Value: Decodable>(_ method: String, _ params: [String: Any], timeout: TimeInterval = 2,
                                         registration: String? = nil) async throws -> Value {
        try Task.checkCancellation()
        guard running else { throw GridFailure.unavailable }
        let id = UUID().uuidString
        var request = URLRequest(url: endpoint, timeoutInterval: timeout)
        request.httpMethod = "POST"
        request.httpBody = try JSONSerialization.data(withJSONObject: ["jsonrpc": "2.0", "id": id, "method": method, "params": params])
        request.setValue("Bearer \(registration ?? token)", forHTTPHeaderField: "Authorization")
        request.setValue("application/json", forHTTPHeaderField: "Content-Type")
        request.setValue("close", forHTTPHeaderField: "Connection")
        let (bytes, response) = try await http.bytes(for: request)
        defer { bytes.task.cancel() }
        guard let reply = response as? HTTPURLResponse, reply.statusCode == 200, reply.url == endpoint,
            reply.mimeType == "application/json", (1...Int64(GridRPC.limit)).contains(reply.expectedContentLength)
        else { throw GridFailure.invalidResponse }
        var data = Data()
        for try await byte in bytes {
            guard data.count < GridRPC.limit else { throw GridFailure.invalidResponse }
            data.append(byte)
        }
        guard data.count == reply.expectedContentLength else { throw GridFailure.invalidResponse }
        return try GridRPC.decode(Value.self, from: data, id: id)
    }

    func preview(_ url: URL, source: GridSource, request: GridRPC.Subscription,
                 paused: @MainActor () -> Void, interim: GridInterim) async throws -> GridPresentation {
        try Task.checkCancellation()
        let generation = frames.generation()
        defer {
            Task.detached { [self] in
                let _: GridRPC.Cancelled? = try? await call("preview.cancel", request.params)
            }
        }
        let submission: GridRPC.Accepted = try await call("preview.submit", request.submit(url))
        guard submission.accepted else { throw GridFailure.failed }
        var revision = 0
        var displayed = false
        while true {
            let status: GridRPC.Status = try await call("preview.wait", request.wait(after: revision))
            if process == nil && status.paused == true && !status.final { await paused() }
            if let artifact = try status.result(for: request, after: revision) {
                try Task.checkCancellation()
                let image: GridPresentation
                do {
                    image = try artifact.read(in: cache.directory)
                } catch {
                    try Task.checkCancellation()
                    guard GridSource(url) == source else { throw GridFailure.sourceChanged }
                    if !displayed && artifact.format == GridRPC.sequence { throw GridFailure.animationUnavailable }
                    throw error
                }
                guard GridSource(url) == source else { throw GridFailure.sourceChanged }
                try Task.checkCancellation()
                frames.store(image, for: url, source: source, generation: generation)
                if status.final { return image }
                guard !displayed, case .still(let jpeg) = image else { throw GridFailure.invalidResponse }
                try await interim(jpeg)
                displayed = true
            }
            if revision == status.rev { try await Task.sleep(for: .milliseconds(25)) }
            revision = status.rev
        }
    }
}
