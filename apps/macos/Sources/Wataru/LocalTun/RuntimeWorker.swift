import Darwin
import Foundation

/// 一次接管独占工作目录。清单不包含出口身份；进程只继承目录内的路径。
struct LocalTunFiles: Sendable {
    let directory: URL
    var configuration: URL { directory.appending(path: "session.json") }
    var active: URL { directory.appending(path: "active.json") }
    var profile: URL { directory.appending(path: "profile.json") }
    var lease: URL { directory.appending(path: "lease") }
    var health: URL { directory.appending(path: "health.json") }
    var dnsControl: URL { directory.appending(path: "dns-control.json") }

    init() throws {
        directory = FileManager.default.temporaryDirectory.appending(path: "Wataru-TUN-\(UUID().uuidString)")
        try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: false,
                                                attributes: [.posixPermissions: 0o700])
    }

    static func publish(_ bytes: Data, to file: URL) throws {
        let tmp = file.deletingLastPathComponent().appending(path: UUID().uuidString)
        let fs = FileManager.default
        defer { if fs.fileExists(atPath: tmp.path) { try? fs.removeItem(at: tmp) } }
        guard fs.createFile(atPath: tmp.path, contents: bytes, attributes: [.posixPermissions: 0o600]),
              rename(tmp.path, file.path) == 0 else { throw CaptureFailure("无法写入本地 TUN 运行清单。") }
    }

    func renew() throws { try Self.publish(Data(UUID().uuidString.utf8), to: lease) }
    func publish(_ entries: [LocalTunEntry]) throws { try Self.publish(JSONEncoder().encode(entries), to: active) }
    func publish(_ rules: LocalTunConfig.Profile) throws { try Self.publish(JSONEncoder().encode(rules), to: profile) }

    func prepare(_ config: LocalTunConfig, uplink: LocalTunUplink) throws {
        var policy = config
        policy.physical4 = uplink.v4
        policy.physical6 = uplink.v6
        policy.physicalDNS = uplink.dns
        policy.leasePath = lease.path
        policy.activePath = active.path
        policy.profilePath = profile.path
        policy.dnsControlPath = dnsControl.path
        if config.health != nil {
            policy.healthPath = health.path
            try Self.publish(Data("[]".utf8), to: health)
        }
        try publish(config.entries)
        try publish(config.profile)
        try renew()
        try Self.publish(JSONEncoder().encode(policy), to: configuration)
    }

    func remove() { try? FileManager.default.removeItem(at: directory) }
}

protocol LocalTunLease: Sendable {
    var device: FileHandle { get }
    var interface: String { get }
    func activate() throws
    func heartbeat() throws
    func stop() throws
}

extension LocalTunServiceClient: LocalTunLease {}

/// 服务只持有路由与 DNS 的所有权。数据面进程、Node 和进程归属查询都以当前用户运行。
final class LocalTunWorker: Sendable {
    let process: Process
    let events: FileHandle
    private let exited: DispatchGroup

    init(programs: LocalTunPrograms, device: FileHandle, files: LocalTunFiles) throws {
        let output = Pipe()
        events = output.fileHandleForReading
        let child = Process()
        let group = DispatchGroup()
        process = child
        exited = group
        child.executableURL = programs.stack
        child.currentDirectoryURL = programs.stack.deletingLastPathComponent()
        child.arguments = [programs.node.path, programs.policy.path]
        child.environment = programs.environment.merging(
            ["WATARU_LOCAL_TUN_CONFIG_PATH": files.configuration.path]) { _, path in path }
        child.standardInput = device
        child.standardOutput = output
        child.standardError = FileHandle.nullDevice
        child.terminationHandler = { _ in group.leave() }
        group.enter()
        do { try child.run() } catch {
            group.leave()
            throw CaptureFailure("无法启动本地协议栈，请检查应用是否完整。")
        }
        // 不能让控制台多留一份 utun 描述符，否则栈退出后仍可能持有路由。
        try? device.close()
        do {
            try expectReady()
        } catch {
            stop()
            throw error
        }
    }

    private func expectReady() throws {
        let deadline = DispatchTime.now() + .seconds(12)
        var event = Data()
        var pfd = pollfd(fd: events.fileDescriptor, events: Int16(POLLIN), revents: 0)
        while DispatchTime.now() < deadline && event.count < 64 {
            let count = poll(&pfd, 1, 200)
            if count == 0 || count == -1 && errno == EINTR { continue }
            guard count > 0, let data = try events.read(upToCount: 1), let byte = data.first else { break }
            if byte == 10 {
                if event == Data(#"{"ready":true}"#.utf8), process.isRunning { return }
                break
            }
            event.append(byte)
        }
        throw CaptureFailure("本地协议栈未就绪。请检查规则、订阅和应用组件。")
    }

    func stop() {
        guard process.isRunning else { return }
        process.terminate()
        if exited.wait(timeout: .now() + .seconds(3)) == .timedOut && process.isRunning {
            // 仅限持有本轮设备 fd、由此 Process 启动的协议栈。
            process.interrupt()
            _ = exited.wait(timeout: .now() + .seconds(2))
        }
    }
}

struct LocalTunHandle: Sendable {
    let files: LocalTunFiles
    let lease: any LocalTunLease
    let worker: LocalTunWorker
    let uplink: LocalTunUplink

    static func prepare(config: LocalTunConfig, programs: LocalTunPrograms,
                        uplink: LocalTunUplink,
                        lease: () throws -> any LocalTunLease) throws -> Self {
        let files = try LocalTunFiles()
        do {
            try files.prepare(config, uplink: uplink)
            let service = try lease()
            do {
                let worker = try LocalTunWorker(programs: programs, device: service.device, files: files)
                return Self(files: files, lease: service, worker: worker, uplink: uplink)
            } catch {
                try? service.stop()
                throw error
            }
        } catch {
            files.remove()
            throw error
        }
    }

    func close() throws {
        defer { files.remove() }
        worker.stop()
        try lease.stop()
        guard !worker.process.isRunning else { throw CaptureFailure("本地协议栈尚未退出，请检查接口恢复情况。") }
    }
}

extension LocalTunPrograms {
    struct Preview: Encodable, Sendable {
        let config: LocalTunConfig
        let host: String
        let port: Int
        let process: String?
        let bundle: String?
        let srcPort: Int?
    }

    /// 仅在管道里交换预览参数；不创建接口、查询进程或测试拨号。
    func preview(_ request: Preview, validating: Bool = false) throws -> LocalTunDecision {
        let child = Process()
        let input = Pipe(), output = Pipe()
        child.executableURL = node
        child.currentDirectoryURL = policy.deletingLastPathComponent()
        child.arguments = [policy.path, validating ? "--validate" : "--preview"]
        child.environment = environment
        child.standardInput = input
        child.standardOutput = output
        child.standardError = FileHandle.nullDevice
        let data = try JSONEncoder().encode(request)
        try child.run()
        let timeout = DispatchWorkItem { if child.isRunning { child.terminate() } }
        DispatchQueue.global().asyncAfter(deadline: .now() + 12, execute: timeout)
        defer {
            timeout.cancel()
            if child.isRunning { child.terminate() }
            try? input.fileHandleForWriting.close()
            try? output.fileHandleForReading.close()
        }
        try input.fileHandleForWriting.write(contentsOf: data + Data([10]))
        try input.fileHandleForWriting.close()
        let result = try output.fileHandleForReading.readToEnd() ?? Data()
        child.waitUntilExit()
        guard child.terminationStatus == 0, result.count <= 4096 else {
            throw CaptureFailure("无法预览，请核对本地规则和订阅。")
        }
        return try JSONDecoder().decode(LocalTunDecision.self, from: result)
    }
}
