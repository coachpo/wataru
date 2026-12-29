import Foundation

extension ControlRequest {
    /// 仅在发给内核时补入本次安装的组件位置，绝不随线路导入或从业务配置恢复。
    mutating func attachHelpers(uuClient: URL, cloudflared: URL, store: ConfigStore) {
        config?.components = .init(
            uu: .init(helper: uuClient.path, stateDir: store.uuDirectory.path),
            cloudflare: .init(helper: cloudflared.path, stateDir: store.cloudflareDirectory.path)
        )
        uu?.helper = uuClient.path
        uu?.stateDir = store.uuDirectory.path
        cloudflare?.helper = cloudflared.path
        cloudflare?.stateDir = store.cloudflareDirectory.path
        exit?.connector?.helper = cloudflared.path
    }
}

/// 一个适配器管理的后台：本地入口或网络出口。两者的状态目录、进程和日志互不相干。
struct ControlTarget: Sendable {
    let stateDirectory: URL
    var arguments: [String] = []

    static func entry(_ store: ConfigStore) -> Self { Self(stateDirectory: store.stateDirectory) }
    static func exit(_ store: ExitStore) -> Self {
        Self(stateDirectory: store.stateDirectory, arguments: ["--role", "server"])
    }
}

/// 轮询、停机和检查复用已接通的适配器。预检和启动始终重新校验当前应用包。
@MainActor
final class CoreControl: DesktopControlling {
    private let store: ConfigStore
    private let target: ControlTarget
    private let helper: URL
    private let cloudflared: URL
    private var channel: ControlChannel?

    init(store: ConfigStore, target: ControlTarget? = nil,
         helper: URL = Bundle.main.bundleURL.appending(path: "Contents/Helpers/uu-client"),
         cloudflared: URL = Bundle.main.bundleURL.appending(path: "Contents/Helpers/cloudflared")) {
        self.store = store
        self.target = target ?? .entry(store)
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
           [.snapshot, .probe, .stop, .apply, .checkRoute, .clearLearning, .networkChanged,
            .policyPreview].contains(request.action) {
            return try await previous.send(request, progress: progress)
        }
        try await awaitAccess(to: runtime.corePath)
        try Task.checkCancellation()
        // 更新应用期间，已有通道仍可查询和停止原实例，但不能证明包内文件仍可执行。
        guard FileManager.default.isExecutableFile(atPath: runtime.corePath) else {
            throw DesktopError(code: "ERR_CORE", message: "找不到内置内核，请重新安装 Wataru。", field: "corePath")
        }
        let fresh = try ControlChannel(runtime: runtime, target: target)
        let result: T = try await fresh.send(request, progress: progress)
        if request.action == .start || ([.snapshot, .policyPreview].contains(request.action) && channel === previous) {
            channel = fresh
        }
        return result
    }

    /// 应用包所在卷可能需要系统授权；首次读取等待不算作适配器无应答。适配器沿用应用得到的权限。
    private func awaitAccess(to path: String) async throws {
        let refused = await withCheckedContinuation { continuation in
            DispatchQueue.global(qos: .userInitiated).async {
                let file = open(path, O_RDONLY | O_CLOEXEC)
                let refused = file < 0 && errno == EPERM
                if file >= 0 { close(file) }
                continuation.resume(returning: refused)
            }
        }
        guard refused else { return }
        throw DesktopError(
            code: "ERR_CORE",
            message: "系统拒绝读取应用包，请将 Wataru 安装到“应用程序”后再试。",
            field: "corePath"
        )
    }
}

private struct Response<Payload: Decodable>: Decodable {
    let outcome: String?
    let data: Payload?
    let error: DesktopError?
    let progress: ControlProgress?
}

extension ControlRequest {
    // 内核、文件和策略校验沿用普通请求的余量；每条内置线路还会依次执行最长 5 秒的版本检查。
    private var preflightSeconds: Int {
        let components = config?.configuration.routes.count { $0.kind != .tcp } ?? 0
        return 12 + (components + (exit?.connector == nil ? 0 : 1)) * 5
    }

    /// 只用于适配器无应答，长于它自己对每项操作的期限。
    var watchdogSeconds: Int {
        switch action {
        case .probe: 245
        case .preflight: preflightSeconds
        // 切换和单独检查先预检，再等新线路可用。内核自己最多等 35 秒。
        case .apply where compare != true, .checkRoute: preflightSeconds + 40
        // 启动会再次预检，交接期限之后仍可能撤销监管者并等待强制回收。
        case .start: preflightSeconds + 15 + 24 + 1
        case .stop: 45 // 写入和应答各有 20 秒。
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
    private let writer = DispatchQueue(label: "Wataru.commands")
    private(set) var connected = true

    init(runtime: RuntimeConfig, target: ControlTarget) throws {
        self.runtime = runtime
        let stateDirectory = target.stateDirectory
        try FileManager.default.createDirectory(
            at: stateDirectory, withIntermediateDirectories: true, attributes: [.posixPermissions: 0o700])
        let inbound = Pipe()
        let outbound = Pipe()
        input = outbound.fileHandleForWriting
        process.executableURL = URL(fileURLWithPath: runtime.corePath)
        process.currentDirectoryURL = stateDirectory
        process.arguments = ["desktop", "--state-dir", stateDirectory.path] + target.arguments
        // 不继承终端中的代理、动态库注入、信任覆盖或 TUNNEL_* 配置。
        process.environment = ["PATH": "/usr/bin:/bin", "LANG": "en_US.UTF-8"]
        process.standardInput = outbound
        process.standardOutput = inbound
        process.standardError = FileHandle.nullDevice
        do {
            try process.run()
        } catch {
            throw DesktopError(code: "ERR_CORE", message: "无法启动内置内核，请重新安装 Wataru。", field: "corePath")
        }

        // 阻塞读放在专用队列，按字节拆帧，保留跨块的 UTF-8 字符。EOF 之前的回执必须先投递。
        let reader = inbound.fileHandleForReading
        DispatchQueue(label: "Wataru.results").async { [weak self] in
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
