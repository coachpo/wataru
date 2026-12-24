import Foundation

extension ControlRequest {
    /// 仅在发给内核时补入本次安装的组件位置，绝不随线路导入或从业务配置恢复。
    mutating func attachHelpers(uuClient: URL, cloudflared: URL, store: ConfigStore) {
        func uuSettings(_ value: inout LaunchConfig.UU?) {
            value?.helper = uuClient.path
            value?.stateDir = store.uuDirectory.path
        }
        func accessSettings(_ value: inout LaunchConfig.Cloudflare?) {
            value?.helper = cloudflared.path
            value?.stateDir = store.cloudflareDirectory.path
        }
        if var config {
            uuSettings(&config.uu)
            accessSettings(&config.cloudflare)
            for index in config.routes.indices {
                uuSettings(&config.routes[index].uu)
                accessSettings(&config.routes[index].cloudflare)
            }
            self.config = config
        }
        uu?.helper = uuClient.path
        uu?.stateDir = store.uuDirectory.path
        accessSettings(&cloudflare)
    }
}

/// 轮询、停机和检查复用已接通的适配器。预检和启动始终重新校验当前应用包。
@MainActor
final class NodeControl: DesktopControlling {
    private let store: ConfigStore
    private let helper: URL
    private let cloudflared: URL
    private var channel: ControlChannel?

    init(store: ConfigStore, helper: URL = Bundle.main.bundleURL.appending(path: "Contents/Helpers/uu-client"),
         cloudflared: URL = Bundle.main.bundleURL.appending(path: "Contents/Helpers/cloudflared")) {
        self.store = store
        self.helper = helper
        self.cloudflared = cloudflared
    }

    func call<T: Decodable & Sendable>(
        _ request: ControlRequest, using runtime: RuntimeConfig,
        progress: ProgressHandler?
    ) async throws -> T {
        var request = request
        request.attachHelpers(uuClient: helper, cloudflared: cloudflared, store: store)
        let previous = channel
        if let previous, previous.connected, previous.runtime == runtime,
           [.snapshot, .probe, .stop, .clearLearning, .networkChanged, .policyPreview].contains(request.action) {
            return try await previous.send(request, progress: progress)
        }
        try await awaitAccess(toProject: runtime.projectPath)
        try Task.checkCancellation()
        // 更新应用期间，已有通道仍可查询和停止原实例，但不能证明包内文件仍可执行。
        guard FileManager.default.isExecutableFile(atPath: runtime.nodePath) else {
            throw DesktopError(code: "ERR_NODE", message: "找不到内置运行时，请重新安装 TwinFerry。", field: "nodePath")
        }
        let fresh = try ControlChannel(runtime: runtime, stateDirectory: store.stateDirectory)
        let result: T = try await fresh.send(request, progress: progress)
        if request.action == .start || ([.snapshot, .policyPreview].contains(request.action) && channel === previous) {
            channel = fresh
        }
        return result
    }

    /// 应用包所在卷可能需要系统授权；首次读取等待不算作适配器无应答。适配器沿用应用得到的权限。
    private func awaitAccess(toProject path: String) async throws {
        let refused = await withCheckedContinuation { continuation in
            DispatchQueue.global(qos: .userInitiated).async {
                let file = open(path + "/desktop.js", O_RDONLY | O_CLOEXEC)
                let refused = file < 0 && errno == EPERM
                if file >= 0 { close(file) }
                continuation.resume(returning: refused)
            }
        }
        guard refused else { return }
        throw DesktopError(
            code: "ERR_PROJECT",
            message: "系统拒绝读取应用包，请将 TwinFerry 安装到“应用程序”后再试。",
            field: "projectPath"
        )
    }
}

private struct Response<Payload: Decodable>: Decodable {
    let outcome: String?
    let data: Payload?
    let error: DesktopError?
    let progress: ControlProgress?
}

private extension ControlRequest {
    /// 只用于适配器无应答，长于它自己对每项操作的期限。
    var watchdogSeconds: Int {
        switch action {
        case .probe: 245
        case .start: 30
        case .cloudflareLogin: 330
        case .updateRules: 180
        case .uu: uu?.command == .login ? 330 : 25
        default: 12
        }
    }
}

@MainActor
private final class ControlChannel {
    private struct Header: Decodable { let requestID: String }
    private struct Pending {
        let deliver: (Result<Data, Error>) -> Bool
        let timeout: Task<Void, Never>
    }

    let runtime: RuntimeConfig
    private let process = Process()
    private let input: FileHandle
    private var pending: [String: Pending] = [:]
    private let writer = DispatchQueue(label: "TwinFerry.commands")
    private(set) var connected = true

    init(runtime: RuntimeConfig, stateDirectory: URL) throws {
        self.runtime = runtime
        let project = URL(fileURLWithPath: runtime.projectPath, isDirectory: true)
        let script = project.appendingPathComponent("desktop.js")
        let fs = FileManager.default
        guard fs.isReadableFile(atPath: script.path) else {
            throw DesktopError(code: "ERR_PROJECT", message: "内置控制组件缺失，请重新安装 TwinFerry。", field: "projectPath")
        }
        try fs.createDirectory(at: stateDirectory, withIntermediateDirectories: true, attributes: [.posixPermissions: 0o700])
        let inbound = Pipe()
        let outbound = Pipe()
        input = outbound.fileHandleForWriting
        process.executableURL = URL(fileURLWithPath: runtime.nodePath)
        process.currentDirectoryURL = stateDirectory
        process.arguments = [script.path, "--state-dir", stateDirectory.path]
        // 不继承终端中的代理、Node 注入选项、信任覆盖或 TUNNEL_* 配置。
        process.environment = ["PATH": "/usr/bin:/bin", "LANG": "en_US.UTF-8"]
        #if arch(x86_64)
        // Intel 的内置 V8 需要解释执行。固定环境选项也覆盖后续不继承 execArgv 的 Node 监管进程。
        process.environment?["NODE_OPTIONS"] = "--jitless"
        #endif
        process.standardInput = outbound
        process.standardOutput = inbound
        process.standardError = FileHandle.nullDevice
        do {
            try process.run()
        } catch {
            throw DesktopError(code: "ERR_NODE", message: "无法启动内置运行时，请重新安装 TwinFerry。", field: "nodePath")
        }

        // 阻塞读放在专用队列，按字节拆帧，保留跨块的 UTF-8 字符。EOF 之前的回执必须先投递。
        let reader = inbound.fileHandleForReading
        DispatchQueue(label: "TwinFerry.results").async { [weak self] in
            var buffer = Data()
            // 长期开启的管道不能等待填满固定长度才处理短应答。
            while true {
                let data = reader.availableData
                if data.isEmpty { break }
                buffer.append(data)
                while let delimiter = buffer.firstIndex(of: 10) {
                    let line = Data(buffer[..<delimiter])
                    buffer.removeSubrange(...delimiter)
                    DispatchQueue.main.async { [weak self] in self?.receive(line) }
                }
            }
            DispatchQueue.main.async { [weak self] in self?.close() }
        }
    }

    deinit {
        try? input.close()
    }

    private func receive(_ data: Data) {
        guard let header = try? JSONDecoder().decode(Header.self, from: data) else {
            close()
            return
        }
        if let item = pending[header.requestID], item.deliver(.success(data)) {
            pending.removeValue(forKey: header.requestID)?.timeout.cancel()
        }
    }

    private func close() {
        guard connected else { return }
        connected = false
        try? input.close()
        for item in pending.values {
            item.timeout.cancel()
            _ = item.deliver(.failure(DesktopError.offline))
        }
        pending.removeAll()
    }

    private func write(_ data: Data) {
        let input = self.input
        writer.async { [weak self] in
            do {
                try input.write(contentsOf: data + [10])
            } catch {
                DispatchQueue.main.async { [weak self] in self?.close() }
            }
        }
    }

    private func cancel(_ id: String) {
        guard pending[id] != nil,
              let data = try? JSONEncoder().encode(ControlRequest(requestID: id, action: .cancel)) else { return }
        write(data)
    }

    func send<T: Decodable & Sendable>(_ request: ControlRequest, progress: ProgressHandler?) async throws -> T {
        let id = request.requestID
        let command = try JSONEncoder().encode(request)
        try Task.checkCancellation()
        return try await withTaskCancellationHandler {
            try await withCheckedThrowingContinuation { continuation in
                // 登记取消后仍等监管者确认归属和清理结果。不计睡眠，否则唤醒时会先于适配器自己的期限到期。
                let watchdog = Task { [weak self] in
                    try? await Task.sleep(for: .seconds(request.watchdogSeconds), clock: .suspending)
                    if !Task.isCancelled { self?.close() }
                }
                pending[id] = Pending(deliver: { result in
                    do {
                        let frame = try JSONDecoder().decode(Response<T>.self, from: result.get())
                        if let update = frame.progress {
                            progress?(update)
                            return false
                        }
                        if frame.outcome == "cancelled" { throw CancellationError() }
                        if let error = frame.error { throw error }
                        guard frame.outcome == "succeeded", let value = frame.data else { throw DesktopError.offline }
                        continuation.resume(returning: value)
                    } catch {
                        continuation.resume(throwing: error)
                    }
                    return true
                }, timeout: watchdog)
                write(command)
            }
        } onCancel: {
            Task { @MainActor in self.cancel(id) }
        }
    }
}
