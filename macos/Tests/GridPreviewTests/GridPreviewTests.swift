import AppKit
import ImageIO
import XCTest
@testable import RustyFiles

final class GridPreviewTests: XCTestCase {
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
        try FileManager.default.copyItem(at: file, to: inside)
        XCTAssertEqual(try item.read(in: dir).height, 2)
        try Data([0xff, 0xd8]).write(to: inside)
        XCTAssertThrowsError(try item.read(in: dir))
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
        view.show { _ in
            await withCheckedContinuation { continuation in
                delayed = continuation
                first.fulfill()
            }
            stale.fulfill()
            return oldImage
        } fallback: { XCTFail("Replaced selection fell back") }
        await fulfillment(of: [first], timeout: 2)
        view.show { _ in
            XCTFail("Brief intermediate selection was submitted")
            return oldImage
        } fallback: { XCTFail("Intermediate selection fell back") }
        view.show { _ in
            last.fulfill()
            return newImage
        } fallback: { XCTFail("Current selection fell back") }
        await fulfillment(of: [last], timeout: 2)
        delayed?.resume()
        await fulfillment(of: [stale], timeout: 2)
        XCTAssertEqual(view.image?.representations.first?.pixelsWide, 4)
        view.clear()
        XCTAssertNil(view.image)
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
        XCTAssertTrue(FileManager.default.isExecutableFile(atPath: program))
        XCTAssertNotNil(GridSource(file))
        do {
            let image = try await client.preview(file, pane: "test", seq: 1)
            XCTAssertTrue(["normal", "reorder"].contains(scenario))
            XCTAssertGreaterThan(image.width, 0)
        } catch {
            switch scenario {
            case "bad-version": XCTAssertEqual(error as? GridFailure, .incompatible)
            case "exit": XCTAssertEqual(error as? GridFailure, .unavailable)
            case "error": XCTAssertEqual(error as? GridFailure, .failed)
            case "slow": XCTAssertEqual((error as? URLError)?.code, .timedOut)
            case "oversize", "redirect": XCTAssertEqual(error as? GridFailure, .invalidResponse)
            case "traversal": XCTAssertEqual(error as? GridFailure, .invalidArtifact)
            default: XCTFail("Expected a grid, got \(error)")
            }
        }
        await client.stop().value
    }
}
