import Foundation

/// 轮询、停机和检查复用已接通的适配器。环境校验和启动始终从用户选择的路径进入。
@MainActor
final class NodeControl: DesktopControlling {
    private let stateDirectory: URL
    private let uuDirectory: URL
    private let helper: URL
    private var channel: ControlChannel?

    init(store: ConfigStore, helper: URL = Bundle.main.bundleURL.appending(path: "Contents/Helpers/uu-client")) {
        stateDirectory = store.stateDirectory
        uuDirectory = store.uuDirectory
        self.helper = helper
    }

    func call<T: Decodable & Sendable>(
        _ request: ControlRequest, using runtime: RuntimeConfig,
        progress: ProgressHandler?
    ) async throws -> T {
        var request = request
        request.config?.uu?.helper = helper.path
        request.config?.uu?.stateDir = uuDirectory.path
        request.uu?.helper = helper.path
        request.uu?.stateDir = uuDirectory.path
        let previous = channel
        if let previous, previous.connected, previous.runtime == runtime,
           [.snapshot, .probe, .stop].contains(request.action) {
            return try await previous.send(request, progress: progress)
        }
        try await awaitAccess(toProject: runtime.projectPath)
        try Task.checkCancellation()
        // execPath 不一定是用户选择的路径：版本管理器的链接或启动脚本可能已改指其他版本。
        // 新环境校验失败时仍须能用已有通道查询和停止原实例。
        guard FileManager.default.isExecutableFile(atPath: runtime.nodePath) else {
            throw DesktopError(code: "ERR_NODE", message: "找不到可执行的 Node.js。", field: "nodePath")
        }
        let fresh = try ControlChannel(runtime: runtime, stateDirectory: stateDirectory)
        let result: T = try await fresh.send(request, progress: progress)
        if request.action == .start || (request.action == .snapshot && channel === previous) {
            channel = fresh
        }
        return result
    }

    /// 首次读取“文稿”等文件夹中的项目时，系统会询问用户，读取一直等到用户回答。由应用先读一次，
    /// 等待不会算作适配器无应答，拒绝也能与其他启动失败区分。适配器沿用应用得到的权限。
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
            message: "系统没有允许读取这个文件夹。请在“系统设置 → 隐私与安全性 → 文件与文件夹”中允许 Simple Tunnel，再重新打开应用。",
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
    private let writer = DispatchQueue(label: "SimpleTunnel.commands")
    private(set) var connected = true

    init(runtime: RuntimeConfig, stateDirectory: URL) throws {
        self.runtime = runtime
        let project = URL(fileURLWithPath: runtime.projectPath, isDirectory: true)
        let script = project.appendingPathComponent("desktop.js")
        let fs = FileManager.default
        guard fs.isReadableFile(atPath: script.path) else {
            throw DesktopError(code: "ERR_PROJECT", message: "请选择包含 desktop.js 的项目目录。", field: "projectPath")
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
        process.standardInput = outbound
        process.standardOutput = inbound
        process.standardError = FileHandle.nullDevice
        do {
            try process.run()
        } catch {
            throw DesktopError(code: "ERR_NODE", message: "无法启动 Node.js，请检查可执行文件。", field: "nodePath")
        }

        // 阻塞读放在专用队列，按字节拆帧，保留跨块的 UTF-8 字符。EOF 之前的回执必须先投递。
        let reader = inbound.fileHandleForReading
        DispatchQueue(label: "SimpleTunnel.results").async { [weak self] in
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
