import AppKit
import ImageIO
import XCTest
@testable import RustyFiles

final class GridPreviewTests: XCTestCase {
    func testSessionCleanupWaitsForBothLocks() throws {
        let fm = FileManager.default
        let root = fm.temporaryDirectory.appendingPathComponent(UUID().uuidString).appendingPathComponent("sessions")
        defer { try? fm.removeItem(at: root.deletingLastPathComponent()) }
        let session = String(repeating: "a", count: 32)
        var cache: GridSessionCache? = try GridSessionCache(root: root, session: session)
        let dir = try XCTUnwrap(cache?.directory)
        let assets = dir.appendingPathComponent("assets")
        try fm.createDirectory(at: assets, withIntermediateDirectories: false)
        let picture = assets.appendingPathComponent("grid.jpg")
        try Data([1]).write(to: picture)
        GridSessionCache.clean(in: root)
        XCTAssertTrue(fm.fileExists(atPath: picture.path))
        let fd = open(dir.appendingPathComponent(".gridthumb.lock").path, O_CREAT | O_RDWR | O_EXLOCK, 0o600)
        XCTAssertGreaterThanOrEqual(fd, 0)
        cache = nil
        GridSessionCache.clean(in: root)
        XCTAssertTrue(fm.fileExists(atPath: picture.path))
        close(fd)
        GridSessionCache.clean(in: root)
        XCTAssertFalse(fm.fileExists(atPath: dir.path))
    }

    func testSessionCleanupSkipsLinksAndUnrecognizedFolders() throws {
        let fm = FileManager.default
        let base = fm.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        defer { try? fm.removeItem(at: base) }
        let root = base.appendingPathComponent("sessions")
        let target = base.appendingPathComponent("keep")
        let unknown = root.appendingPathComponent(String(repeating: "a", count: 32))
        let legacy = root.appendingPathComponent(String(repeating: "b", count: 32))
        for dir in [target, unknown, legacy] { try fm.createDirectory(at: dir, withIntermediateDirectories: true) }
        try Data().write(to: target.appendingPathComponent(".client"))
        try Data().write(to: legacy.appendingPathComponent(".gridthumb.lock"))
        let link = root.appendingPathComponent(String(repeating: "c", count: 32))
        try fm.createSymbolicLink(at: link, withDestinationURL: target)
        GridSessionCache.clean(in: root)
        XCTAssertTrue(fm.fileExists(atPath: legacy.path))
        for dir in [legacy, unknown] {
            try fm.setAttributes([.modificationDate: Date(timeIntervalSinceNow: -120)], ofItemAtPath: dir.path)
        }
        GridSessionCache.clean(in: root)
        XCTAssertFalse(fm.fileExists(atPath: legacy.path))
        XCTAssertTrue(fm.fileExists(atPath: unknown.path))
        XCTAssertTrue(fm.fileExists(atPath: link.appendingPathComponent(".client").path))
    }

    typealias Object = [String: Any]
    let request = GridRPC.Subscription(pane: "right", seq: 42, ticket: "t-42")

    private func fixtures() throws -> Object {
        let base = URL(fileURLWithPath: #filePath).deletingLastPathComponent()
        let data = try Data(contentsOf: base.appendingPathComponent("../../../tests/gridthumb/v1.json").standardizedFileURL)
        return try XCTUnwrap(try JSONSerialization.jsonObject(with: data) as? Object)
    }

    private func json(_ value: Any) throws -> Data {
        try JSONSerialization.data(withJSONObject: value, options: .sortedKeys)
    }

    func testHandshakeAndRequests() throws {
        let cases = try fixtures()
        let initMessage = try XCTUnwrap(cases["init"] as? Object)
        let hello = try JSONDecoder().decode(GridRPC.Hello.self, from: json(try XCTUnwrap(cases["hello"])))
        let session = try XCTUnwrap(initMessage["session"] as? String)
        XCTAssertEqual(try hello.endpoint(for: session).absoluteString, "http://127.0.0.1:51345/rpc")
        XCTAssertThrowsError(try hello.endpoint(for: "previous"))
        XCTAssertThrowsError(try GridRPC.Hello(protocolMajor: 2, session: session, port: 1).endpoint(for: session))
        let reply = try json(try XCTUnwrap(cases["capabilitiesReply"]))
        try GridRPC.decode(GridRPC.Capabilities.self, from: reply, id: "call-1").check()
        XCTAssertThrowsError(try GridRPC.decode(GridRPC.Capabilities.self, from: reply, id: "call-2"))
        XCTAssertThrowsError(try GridRPC.Capabilities(protocolMajor: 2, version: "1", formats: ["image/jpeg"]).check())
        XCTAssertThrowsError(try GridRPC.Capabilities(protocolMajor: 1, version: "1", formats: ["image/avif-sequence"]).check())
        func params(_ key: String) throws -> Data {
            let call = try XCTUnwrap(cases[key] as? Object)
            return try json(try XCTUnwrap(call["params"]))
        }
        let url = URL(fileURLWithPath: "/Users/demo/Movies/sample.mp4")
        XCTAssertEqual(try json(request.submit(url)), try params("submit"))
        XCTAssertEqual(try json(request.wait(after: 0)), try params("wait"))
        XCTAssertEqual(try json(request.params), try params("cancel"))
    }

    func testReadyAndInvalidVariants() throws {
        let cases = try fixtures()
        let ready = try XCTUnwrap(cases["ready"] as? Object)
        let status = try GridRPC.decode(GridRPC.Status.self, from: json(ready), id: "call-3")
        let grid = try XCTUnwrap(status.result(for: request, after: 0))
        XCTAssertEqual(grid.relativePath, "assets/8c920f/grid.jpg")
        XCTAssertThrowsError(try status.result(for: request, after: 2))
        let latest = GridRPC.Subscription(pane: "right", seq: 44, ticket: "t-44")
        XCTAssertThrowsError(try status.result(for: latest, after: 0))
        let result = try XCTUnwrap(ready["result"] as? Object)
        for patch in try XCTUnwrap(cases["invalidReady"] as? [Object]) {
            var reply = ready
            reply["result"] = result.merging(patch) { old, new in
                guard let fields = old as? Object, let changes = new as? Object else { return new }
                return fields.merging(changes) { _, value in value }
            }
            let data = try json(reply)
            XCTAssertThrowsError(try GridRPC.decode(GridRPC.Status.self, from: data, id: "call-3")
                .result(for: request, after: 0), "\(patch)")
        }
    }

    func testNegotiationAndStagedResults() throws {
        let caps = GridRPC.Capabilities(protocolMajor: 1, version: "1", formats: ["image/jpeg", "image/avif-sequence"])
        XCTAssertEqual(try caps.check(allowAnimation: false), .still)
        XCTAssertEqual(try caps.check(allowAnimation: true), .auto)
        XCTAssertEqual(try GridRPC.Capabilities(protocolMajor: 1, version: "1", formats: ["image/jpeg"])
            .check(allowAnimation: true), .still)
        let cases = try fixtures()
        let call = try XCTUnwrap(cases["autoSubmit"] as? Object)
        let url = URL(fileURLWithPath: "/Users/demo/Movies/sample.mp4")
        var request = GridRPC.Subscription(pane: "right", seq: 43, ticket: "t-43", mode: .auto)
        XCTAssertEqual(try json(request.submit(url)), try json(try XCTUnwrap(call["params"])))
        let jpeg = try GridRPC.decode(GridRPC.Status.self, from: json(try XCTUnwrap(cases["staticStage"])), id: "call-6")
        let sequence = try GridRPC.decode(GridRPC.Status.self, from: json(try XCTUnwrap(cases["animationStage"])), id: "call-7")
        XCTAssertEqual(try jpeg.result(for: request, after: 0)?.format, "image/jpeg")
        XCTAssertNil(try jpeg.result(for: request, after: jpeg.rev))
        XCTAssertEqual(try sequence.result(for: request, after: jpeg.rev)?.format, "image/avif-sequence")
        XCTAssertEqual(try sequence.result(for: request, after: 0)?.format, "image/avif-sequence")
        XCTAssertThrowsError(try sequence.result(for: request, after: sequence.rev))
        request.mode = .still
        XCTAssertThrowsError(try jpeg.result(for: request, after: 0))
        XCTAssertThrowsError(try sequence.result(for: request, after: jpeg.rev))
    }

    private func temporaryFolder() throws -> URL {
        let dir = FileManager.default.temporaryDirectory.resolvingSymlinksInPath().appendingPathComponent(UUID().uuidString, isDirectory: true)
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: false)
        addTeardownBlock { try FileManager.default.removeItem(at: dir) }
        return dir
    }

    func testSourceEligibilityAndReplacement() throws {
        let dir = try temporaryFolder()
        for ext in ["Mp4", "webM", "AVI", "mov", "mkv"] {
            let file = dir.appendingPathComponent("a.\(ext)")
            try Data([1]).write(to: file)
            let original = try XCTUnwrap(GridSource(file))
            try Data([2]).write(to: file, options: .atomic)
            XCTAssertNotEqual(GridSource(file), original)
        }
        for ext in ["ts", "png", "pdf", "mp3", "txt", "mp4.exe"] {
            XCTAssertFalse(GridSource.supports(dir.appendingPathComponent("a.\(ext)")))
        }
        XCTAssertFalse(GridSource.supports(try XCTUnwrap(URL(string: "https://localhost/file.mp4"))))
        let alias = dir.appendingPathComponent("alias.mp4")
        try FileManager.default.createSymbolicLink(at: alias, withDestinationURL: dir.appendingPathComponent("a.mkv"))
        XCTAssertNil(GridSource(alias))
        let folder = dir.appendingPathComponent("folder.mov")
        try FileManager.default.createDirectory(at: folder, withIntermediateDirectories: false)
        XCTAssertNil(GridSource(folder))
    }

    func testArtifactRejectsLinksAndTruncation() throws {
        let dir = try temporaryFolder(), outside = try temporaryFolder()
        let item = GridRPC.Artifact(relativePath: "assets/grid.jpg", format: "image/jpeg", width: 2, height: 2)
        let assets = dir.appendingPathComponent("assets")
        let file = outside.appendingPathComponent("grid.jpg")
        let image = try XCTUnwrap(CGContext(data: nil, width: 2, height: 2, bitsPerComponent: 8, bytesPerRow: 0,
            space: CGColorSpaceCreateDeviceRGB(), bitmapInfo: CGImageAlphaInfo.noneSkipLast.rawValue)?.makeImage())
        let output = try XCTUnwrap(CGImageDestinationCreateWithURL(file as CFURL, "public.jpeg" as CFString, 1, nil))
        CGImageDestinationAddImage(output, image, nil)
        XCTAssertTrue(CGImageDestinationFinalize(output))
        try FileManager.default.createSymbolicLink(at: assets, withDestinationURL: outside)
        XCTAssertThrowsError(try item.read(in: dir))
        try FileManager.default.removeItem(at: assets)
        try FileManager.default.createDirectory(at: assets, withIntermediateDirectories: false)
        let inside = assets.appendingPathComponent("grid.jpg")
        try FileManager.default.createSymbolicLink(at: inside, withDestinationURL: file)
        XCTAssertThrowsError(try item.read(in: dir))
        try FileManager.default.removeItem(at: inside)
        try FileManager.default.linkItem(at: file, to: inside)
        XCTAssertThrowsError(try item.read(in: dir))
        try FileManager.default.removeItem(at: inside)
        try FileManager.default.copyItem(at: file, to: inside)
        let alias = outside.appendingPathComponent("session")
        try FileManager.default.createSymbolicLink(at: alias, withDestinationURL: dir)
        XCTAssertThrowsError(try item.read(in: alias))
        guard case .still(let decoded) = try item.read(in: dir) else { return XCTFail("Expected a JPEG") }
        XCTAssertEqual(decoded.height, 2)
        try Data([0xff, 0xd8]).write(to: inside)
        XCTAssertThrowsError(try item.read(in: dir))
    }

    func testGridCacheSeparatesStaticAndMotionAndHonorsClear() throws {
        let root = try temporaryFolder()
        let file = root.appendingPathComponent("same.mov")
        let settings = root.appendingPathComponent("cache-v1.json")
        try Data([1]).write(to: file)
        let source = try XCTUnwrap(GridSource(file))
        let cache = GridFrameCache(settings: settings)
        let generation = cache.generation()
        let jpeg = try frame()
        cache.store(.still(jpeg), for: file, source: source, generation: generation)
        guard case .poster(let poster) = cache.lookup(file, source: source, mode: .auto) else {
            return XCTFail("A still should be available until the animation arrives")
        }
        XCTAssertTrue(poster === jpeg)
        let movie = try GridAnimation(width: 8, height: 8) { _ in try frame() }
        cache.store(.animation(movie), for: file, source: source, generation: generation)
        guard case .ready(.animation(let hit)) = cache.lookup(file, source: source, mode: .auto),
              case .ready(.still(let still)) = cache.lookup(file, source: source, mode: .still)
        else { return XCTFail("Wrong mode on repeat") }
        XCTAssertTrue(hit.frames[0] === movie.frames[0])
        XCTAssertTrue(still === jpeg)
        try Data([2]).write(to: file, options: .atomic)
        XCTAssertNil(cache.lookup(file, source: try XCTUnwrap(GridSource(file)), mode: .auto))
        try json(["epoch": 0, "frames_mb": 0]).write(to: settings, options: .atomic)
        guard case .poster = cache.lookup(file, source: source, mode: .auto) else {
            return XCTFail("Disabling frames should retain the still")
        }
        try json(["epoch": 1, "frames_mb": 128]).write(to: settings, options: .atomic)
        cache.store(.animation(movie), for: file, source: source, generation: generation)
        XCTAssertNil(cache.lookup(file, source: source, mode: .auto))
    }

    @MainActor
    func testVideoSwitchHoldsOnlyUntilNewImageOrTimeout() async throws {
        let view = GridPreviewView()
        let first = try frame()
        let next = try XCTUnwrap(first.cropping(to: CGRect(x: 0, y: 0, width: 4, height: 4)))
        let fallback: @MainActor () -> Void = { XCTFail("Unexpected fallback") }
        func waitForWidth(_ width: Int) async throws {
            for _ in 0..<100 {
                if view.image?.representations.first?.pixelsWide == width { return }
                try await Task.sleep(for: .milliseconds(10))
            }
            XCTFail("No new image")
        }
        view.show(load: { _, _ in .still(first) }, fallback: fallback)
        try await waitForWidth(8)
        let previous = try XCTUnwrap(view.image)
        view.show(holdingPrevious: true, load: { _, _ in .still(next) }, fallback: fallback)
        XCTAssertTrue(view.image === previous)
        try await waitForWidth(4)
        let replacement = try XCTUnwrap(view.image)
        try await Task.sleep(for: .milliseconds(400))
        XCTAssertTrue(view.image === replacement, "The old timer must not replace the current image")
        view.show(holdingPrevious: true, load: { _, _ in
            try await Task.sleep(for: .seconds(4))
            return .still(first)
        }, fallback: fallback)
        XCTAssertTrue(view.image === replacement)
        for _ in 0..<100 {
            if view.image !== replacement { break }
            try await Task.sleep(for: .milliseconds(10))
        }
        XCTAssertFalse(view.image === replacement)
        view.clear()
        XCTAssertNil(view.image)
    }

    @MainActor
    func testWarmSelectionDoesNotSubmitAnotherTicket() async throws {
        let env = ProcessInfo.processInfo.environment
        guard let program = env["RF_GRID_TEST_PROGRAM"], let video = env["RF_GRID_TEST_VIDEO"],
              env["GRID_MOCK_CASE"] == nil else { throw XCTSkip("Requires a working preview service.") }
        let client = PreviewProviderClient { URL(fileURLWithPath: program) }
        let pane = GridPane(), file = URL(fileURLWithPath: video)
        addTeardownBlock { await client.stop().value }
        let first = try await client.preview(file, pane: pane) { _ in }
        let second = try await client.preview(file, pane: pane) { _ in XCTFail("A complete hit needs no upgrade") }
        switch (first, second) {
        case (.still(let a), .still(let b)): XCTAssertTrue(a === b)
        case (.animation(let a), .animation(let b)): XCTAssertTrue(a.frames[0] === b.frames[0])
        default: XCTFail("A warm selection changed format")
        }
        _ = try await pane.load(.still) { request in
            XCTAssertEqual(request.seq, 2, "A memory hit must not spend a ticket")
            return first
        }
    }

    @MainActor
    func testLateImageCannotReplaceReselectedFile() async throws {
        let view = GridPreviewView()
        let first = expectation(description: "First selection submitted")
        let last = expectation(description: "Reselection completed")
        let stale = expectation(description: "Old image returned after cancellation")
        let oldImage = try XCTUnwrap(CGContext(data: nil, width: 8, height: 8, bitsPerComponent: 8, bytesPerRow: 0,
            space: CGColorSpaceCreateDeviceRGB(), bitmapInfo: CGImageAlphaInfo.noneSkipLast.rawValue)?.makeImage())
        let newImage = try XCTUnwrap(oldImage.cropping(to: CGRect(x: 0, y: 0, width: 4, height: 4)))
        var delayed: CheckedContinuation<Void, Never>?
        view.show { _, interim in
            await withCheckedContinuation { continuation in
                delayed = continuation
                first.fulfill()
            }
            stale.fulfill()
            try interim(oldImage)
            return .still(oldImage)
        } fallback: { XCTFail("Replaced selection fell back") }
        await fulfillment(of: [first], timeout: 2)
        view.show { _, _ in
            XCTFail("Brief intermediate selection was submitted")
            return .still(oldImage)
        } fallback: { XCTFail("Intermediate selection fell back") }
        view.show { _, _ in
            last.fulfill()
            return .still(newImage)
        } fallback: { XCTFail("Current selection fell back") }
        await fulfillment(of: [last], timeout: 2)
        delayed?.resume()
        await fulfillment(of: [stale], timeout: 2)
        XCTAssertEqual(view.image?.representations.first?.pixelsWide, 4)
        view.clear()
        XCTAssertNil(view.image)
    }

    @MainActor
    func testStaticRetryIsBoundedAndUsesANewSubscription() async throws {
        let pane = GridPane()
        var attempts = [GridRPC.Subscription]()
        do {
            _ = try await pane.load(.auto) { request in
                attempts.append(request)
                throw GridFailure.animationUnavailable
            }
            XCTFail("Both requests failed")
        } catch GridFailure.animationUnavailable {}
        XCTAssertEqual(attempts.map(\.mode), [.auto, .still])
        let first = try XCTUnwrap(attempts.first), last = try XCTUnwrap(attempts.last)
        XCTAssertEqual(first.pane, last.pane)
        XCTAssertGreaterThan(last.seq, first.seq)
        XCTAssertNotEqual(first.ticket, last.ticket)
        do {
            _ = try await pane.load(.auto) { request in
                XCTAssertGreaterThan(request.seq, last.seq)
                attempts.append(request)
                throw GridFailure.invalidResponse
            }
            XCTFail("Invalid reply was accepted")
        } catch GridFailure.invalidResponse {}
        XCTAssertEqual(attempts.count, 3)
    }

    private func frame() throws -> CGImage {
        try XCTUnwrap(CGContext(data: nil, width: 8, height: 8, bitsPerComponent: 8, bytesPerRow: 0,
            space: CGColorSpaceCreateDeviceRGB(), bitmapInfo: CGImageAlphaInfo.noneSkipLast.rawValue)?.makeImage())
    }

    func testPlaybackTimestampsAndBounds() throws {
        let image = try frame()
        let animation = try GridAnimation(width: 8, height: 8) { _ in image }
        XCTAssertEqual(animation.position(afterNanoseconds: 49_999_999).index, 0)
        XCTAssertEqual(animation.position(afterNanoseconds: 50_000_000).index, 1)
        XCTAssertEqual(animation.position(afterNanoseconds: 1_499_999_999).index, 29)
        XCTAssertEqual(animation.position(afterNanoseconds: 1_500_000_000).index, 0)
        XCTAssertEqual(animation.position(afterNanoseconds: 3_120_000_000).delay, 30_000_000)
        XCTAssertThrowsError(try GridAnimation(width: 1024, height: 1024) { _ in
            XCTFail("Oversized animation reached the decoder")
            return image
        })
        XCTAssertThrowsError(try GridAnimation(width: 8, height: 7) { _ in image })
    }

    @MainActor
    func testFallsBackOnceWithoutAUsableGrid() async throws {
        let view = GridPreviewView()
        let native = expectation(description: "Native preview")
        native.assertForOverFulfill = true
        view.show { _, _ in throw GridFailure.failed } fallback: { native.fulfill() }
        await fulfillment(of: [native], timeout: 2)
        XCTAssertTrue(view.isHidden)
        XCTAssertNil(view.image)
        view.active = false
        view.active = true
        try await Task.sleep(for: .milliseconds(150))
        XCTAssertTrue(view.isHidden)
    }

    @MainActor
    func testRetainsJPEGAfterUpgradeFailure() async throws {
        let image = try frame(), view = GridPreviewView()
        let displayed = expectation(description: "JPEG delivered")
        view.show { _, interim in
            try interim(image)
            displayed.fulfill()
            throw GridFailure.invalidArtifact
        } fallback: { XCTFail("JPEG was discarded") }
        await fulfillment(of: [displayed], timeout: 2)
        XCTAssertEqual(view.image?.representations.first?.pixelsWide, 8)
        view.clear()
    }

    @MainActor
    func testAnimationStopsWhenInactiveOrCleared() async throws {
        let image = try frame(), view = GridPreviewView()
        let sequence = try GridAnimation(width: 8, height: 8) { _ in image }
        func waitForChange(from previous: NSImage?) async throws {
            for _ in 0..<100 {
                if view.image !== previous, view.image?.representations.first?.pixelsWide == 8 { return }
                try await Task.sleep(for: .milliseconds(20))
            }
            XCTFail("Playback did not advance")
        }
        view.show { _, _ in .animation(sequence) } fallback: { XCTFail("Playback failed") }
        try await waitForChange(from: nil)
        try await waitForChange(from: view.image)
        view.active = false
        let frozen = view.image
        try await Task.sleep(for: .milliseconds(150))
        XCTAssertTrue(view.image === frozen)
        view.active = true
        try await waitForChange(from: frozen)
        view.clear()
        try await Task.sleep(for: .milliseconds(150))
        XCTAssertNil(view.image)
    }

    func testRealGridSequence() throws {
        guard let path = ProcessInfo.processInfo.environment["GRID_MOCK_AVIF"] else {
            throw XCTSkip("Set GRID_MOCK_AVIF to the 852 by 480 M0 grid.avif")
        }
        let dir = try temporaryFolder()
        try FileManager.default.createDirectory(at: dir.appendingPathComponent("assets"), withIntermediateDirectories: false)
        let item = GridRPC.Artifact(relativePath: "assets/grid.avif", format: "image/avif-sequence", width: 852, height: 480)
        let file = dir.appendingPathComponent(item.relativePath)
        let data = try Data(contentsOf: URL(fileURLWithPath: path))
        try GridAnimation.checkTiming(data)
        var badTiming = data
        let stts = try XCTUnwrap(data.range(of: Data("stts".utf8)))
        badTiming[stts.upperBound + 15] ^= 1
        XCTAssertThrowsError(try GridAnimation.checkTiming(badTiming))
        var cover = data
        cover[stts.upperBound + 11] = 1
        XCTAssertThrowsError(try GridAnimation.checkTiming(cover))
        try data.write(to: file)
        guard case .animation(let animation) = try item.read(in: dir) else { return XCTFail("Still cover only") }
        XCTAssertEqual(animation.frames.count, 30)
        let pixels = try animation.frames.map { image in
            let ctx = try XCTUnwrap(CGContext(data: nil, width: 64, height: 36, bitsPerComponent: 8,
                bytesPerRow: 256, space: CGColorSpaceCreateDeviceRGB(),
                bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue))
            ctx.draw(image, in: CGRect(x: 0, y: 0, width: 64, height: 36))
            return Data(bytes: try XCTUnwrap(ctx.data), count: 256 * 36)
        }
        XCTAssertEqual(Set(pixels).count, 30, "Expected the 30 different frames of the M0 sample")
    }

    @MainActor
    func testStopImmediatelyAfterPreview() async throws {
        let env = ProcessInfo.processInfo.environment
        guard let program = env["RF_GRID_TEST_PROGRAM"], let video = env["RF_GRID_TEST_VIDEO"],
              env["GRID_MOCK_CASE"] == nil else { throw XCTSkip("Requires a working preview service.") }
        let client = PreviewProviderClient { URL(fileURLWithPath: program) }
        let file = URL(fileURLWithPath: video)
        let pane = GridPane()
        for _ in 0..<10 {
            _ = try await client.preview(file, pane: pane) { _ in }
            await client.stop().value
        }
    }

    @MainActor
    func testService() async throws {
        let env = ProcessInfo.processInfo.environment
        guard let program = env["RF_GRID_TEST_PROGRAM"], let video = env["RF_GRID_TEST_VIDEO"] else {
            throw XCTSkip("Set RF_GRID_TEST_PROGRAM and RF_GRID_TEST_VIDEO for the mock or the installed binary.")
        }
        let client = PreviewProviderClient { URL(fileURLWithPath: program) }
        let file = URL(fileURLWithPath: video)
        let scenario = env["GRID_MOCK_CASE"] ?? "normal"
        if ["progressive", "direct-hit", "broken-hit", "broken-upgrade", "failed-upgrade"].contains(scenario) {
            XCTAssertTrue(AppSettings.gridAnimation, "Use RF_GRID_ANIMATION_TEST=1 with a debug build")
        }
        var stillCount = 0
        XCTAssertTrue(FileManager.default.isExecutableFile(atPath: program))
        XCTAssertNotNil(GridSource(file))
        do {
            let result = try await client.preview(file, pane: GridPane()) { jpeg in
                XCTAssertGreaterThan(jpeg.width, 0)
                stillCount += 1
            }
            switch result {
            case .still(let image):
                XCTAssertTrue(["normal", "diagnostics", "reorder", "broken-hit"].contains(scenario))
                XCTAssertGreaterThan(image.width, 0)
            case .animation(let animation):
                XCTAssertTrue(["normal", "progressive", "direct-hit"].contains(scenario))
                XCTAssertEqual(animation.frames.count, 30)
            }
        } catch {
            switch scenario {
            case "bad-version": XCTAssertEqual(error as? GridFailure, .incompatible)
            case "exit": XCTAssertEqual(error as? GridFailure, .unavailable)
            case "error", "failed-upgrade": XCTAssertEqual(error as? GridFailure, .failed)
            case "slow": XCTAssertEqual((error as? URLError)?.code, .timedOut)
            case "oversize", "redirect": XCTAssertEqual(error as? GridFailure, .invalidResponse)
            case "traversal", "broken-upgrade": XCTAssertEqual(error as? GridFailure, .invalidArtifact)
            default: XCTFail("Expected a grid, got \(error)")
            }
        }
        if ["progressive", "broken-upgrade", "failed-upgrade"].contains(scenario) {
            XCTAssertEqual(stillCount, 1)
        } else if scenario.hasSuffix("-hit") {
            XCTAssertEqual(stillCount, 0)
        }
        await client.stop().value
    }
}
