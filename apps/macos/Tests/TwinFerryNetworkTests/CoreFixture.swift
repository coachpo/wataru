import Foundation
import Testing
@testable import TwinFerryNetwork

private let environment = ProcessInfo.processInfo.environment
let nativeBridgeTesting = environment["TWINFERRY_TEST_CORE"] != nil

/// 真实内核与手写测试对端均使用独立空目录。后者只终止回环 TLS，
/// Swift 在管道上逐字节检查请求和指定应答，不让生产编解码器自证。
final class CoreFixture: Sendable {
    private let fixture: Process
    private let exitStatus: Task<Int32?, Never>
    private let directory: URL
    private let input: FileHandle
    private let output: FileHandle
    let config: BridgeConfiguration
    let dnsTunnel: BridgeConfiguration?
    /// 有缺陷的对端，各自公布连接参数。
    let impostors: [String: BridgeConfiguration]
    let ports: [String: UInt16]

    /// Valid configuration for offline tests that do not start a TLS listener.
    static func sampleParameters(port: Int = 1) throws -> [String: Any] {
        let package = URL(filePath: #filePath).deletingLastPathComponent().deletingLastPathComponent().deletingLastPathComponent()
        let fixtures = environment["TWINFERRY_TEST_FIXTURES"].map { URL(filePath: $0) } ??
            package.deletingLastPathComponent().deletingLastPathComponent().appending(path: "core/test/fixtures")
        let pem = try String(contentsOf: fixtures.appending(path: "tls-server.pem"), encoding: .utf8)
        let certificate = pem.split(whereSeparator: \.isNewline).filter { !$0.hasPrefix("-") }.joined()
        return ["bridgePort": port, "token": Data(repeating: 251, count: 32).base64EncodedString(),
                "certificate": certificate]
    }

    static func run(scripted: Bool, exercise: (CoreFixture) async throws -> Void) async throws {
        let fixture = try await CoreFixture(scripted: scripted)
        do {
            try await exercise(fixture)
        } catch {
            await fixture.close()
            throw error
        }
        await fixture.close()
    }

    private init(scripted: Bool) async throws {
        let core = try #require(environment["TWINFERRY_TEST_CORE"])
        let lab = try #require(environment["TWINFERRY_TEST_LAB"])
        let fs = FileManager.default
        let directory = fs.temporaryDirectory.appending(path: "network-test-\(UUID().uuidString)")
        try fs.createDirectory(at: directory, withIntermediateDirectories: false)
        self.directory = directory

        let process = Process()
        let input = Pipe()
        let output = Pipe()
        process.executableURL = URL(filePath: lab)
        process.arguments = ["extension"] + (scripted ? ["--scripted"] : [])
        process.currentDirectoryURL = directory
        process.environment = [
            "PATH": "/usr/bin:/bin", "HOME": directory.path, "TMPDIR": directory.path, "TWINFERRY_CORE": core,
            "CFFIXED_USER_HOME": directory.path, "XDG_STATE_HOME": directory.appending(path: "xdg").path,
            "TUNNEL_STATE_DIR": directory.appending(path: "state").path,
            "TUNNEL_ENV": directory.appending(path: "unused").path,
        ]
        process.standardInput = input
        process.standardOutput = output
        // waitUntilExit() spins the calling thread's run loop. Swift tasks
        // may resume on a different worker than the one launching the process.
        let (statuses, events) = AsyncStream<Int32>.makeStream()
        process.terminationHandler = { process in
            events.yield(process.terminationStatus)
            events.finish()
        }
        exitStatus = Task {
            var iterator = statuses.makeAsyncIterator()
            return await iterator.next()
        }
        self.fixture = process
        self.input = input.fileHandleForWriting
        self.output = output.fileHandleForReading
        do {
            try process.run()
            let ready = directory.appending(path: "ready.json")
            let deadline = ContinuousClock.now.advanced(by: .seconds(10))
            while !fs.fileExists(atPath: ready.path) {
                try #require(process.isRunning && ContinuousClock.now < deadline)
                try await Task.sleep(for: .milliseconds(10))
            }
            let json = try #require(JSONSerialization.jsonObject(with: Data(contentsOf: ready)) as? [String: Any])
            config = try BridgeConfiguration(json)
            dnsTunnel = try (json["dnsTunnel"] as? [String: Any]).map(BridgeConfiguration.init)
            impostors = try (json["impostors"] as? [String: [String: Any]] ?? [:]).mapValues { try BridgeConfiguration($0) }
            ports = json.compactMapValues { $0 as? UInt16 }
        } catch {
            if process.isRunning { process.terminate() }
            else { events.finish() }
            _ = await exitStatus.value
            try? fs.removeItem(at: directory)
            throw error
        }
    }

    private func close() async {
        try? input.close()
        #expect(await exitStatus.value == 0)
        #expect(!fixture.isRunning)
        try? output.close()
        try? FileManager.default.removeItem(at: directory)
    }

    func serve(_ exchange: @escaping @Sendable (CoreFixture) throws -> Void) async throws {
        try await withCheckedThrowingContinuation { (continuation: CheckedContinuation<Void, Error>) in
            DispatchQueue.global().async { [self] in
                let result = Result { try exchange(self) }
                try? input.close()
                continuation.resume(with: result)
            }
        }
    }

    func read(_ length: Int) throws -> Data {
        var result = Data()
        while result.count < length, let chunk = try output.read(upToCount: length - result.count) {
            result.append(chunk)
        }
        return result
    }

    func request() throws -> [String: Any] {
        var line = Data()
        while line.last != 10 {
            let part = try read(1)
            guard !part.isEmpty else { throw BridgeFailure.closed }
            line.append(part)
        }
        return try #require(JSONSerialization.jsonObject(with: line) as? [String: Any])
    }

    func write(_ data: Data) throws { try input.write(contentsOf: data) }
}
