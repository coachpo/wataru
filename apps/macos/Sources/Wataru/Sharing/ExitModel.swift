import Foundation
import Observation

/// 这台 Mac 提供的网络出口。它有自己的后台、身份和日志，与本地代理各自启停，互不影响。
@MainActor @Observable
final class ExitModel {
    enum Phase { case idle, issuing, starting, stopping, verifying }

    let store: ExitStore
    let runtime: RuntimeConfig
    private let control: any DesktopControlling
    private(set) var record = ExitRecord()
    private(set) var snapshot = ExitSnapshot(state: .loading)
    private(set) var identity: ExitIdentity?
    private(set) var verification: ExitVerification?
    private(set) var phase = Phase.idle
    private(set) var loadFailed = false
    private(set) var recent: [LogEvent] = []
    var issue: String?
    /// 内核指出的设置项，键与 `ExitSettings.errors` 相同。
    var fieldErrors: [String: String] = [:]
    /// 与本地入口的端口核对，由入口集合提供。
    @ObservationIgnored var conflict: (ExitSettings) -> String? = { _ in nil }
    /// 远端 IP 隧道按目的地址接管，会把出口自己的连接也带到远端出口。
    @ObservationIgnored var isTunneled: () -> Bool = { false }
    @ObservationIgnored private var monitor: Task<Void, Never>?
    @ObservationIgnored private(set) var operation: Task<Void, Never>?
    @ObservationIgnored private var cursor: EventCursor?

    init(store: ExitStore, runtime: RuntimeConfig, control: any DesktopControlling) {
        self.store = store
        self.runtime = runtime
        self.control = control
        load()
    }

    convenience init(_ base: ConfigStore) {
        let store = ExitStore(base)
        self.init(store: store, runtime: base.runtime, control: CoreControl(store: base, target: .exit(store)))
    }

    var settings: ExitSettings { record.settings }
    var busy: Bool { phase != .idle }
    var isConfigured: Bool { record.identity != nil }
    /// 有自己的后台，包括正在自动重启的。
    var isRunning: Bool { snapshot.instance != nil }
    var isListening: Bool { snapshot.state == .listening }
    /// 设置或身份已经改动，正在运行的出口还没有采用。
    var needsRestart: Bool { isRunning && snapshot.configRevision != record.configRevision }
    var canEdit: Bool { !busy && !loadFailed }
    var canStart: Bool {
        canEdit && isConfigured && snapshot.state == .absent && settings.errors.isEmpty
    }
    var name: String { settings.name.isEmpty ? "网络出口" : settings.name }

    var title: String {
        switch phase {
        case .issuing: return "正在创建出口身份…"
        case .starting: return "正在启动网络出口…"
        case .stopping: return "正在停止网络出口…"
        case .verifying: return "正在核对网络出口…"
        case .idle: break
        }
        return switch snapshot.state {
        case .absent: isConfigured ? "网络出口未启动" : "尚未设置网络出口"
        case .starting: "正在启动网络出口…"
        case .listening: "网络出口运行中"
        case .backoff: "网络出口等待自动重启"
        case .stopping: "正在停止网络出口…"
        case .unknown: "无法确认网络出口状态"
        case .loading: "正在读取网络出口状态"
        }
    }

    func load() {
        do {
            record = try store.load()
            loadFailed = false
        } catch {
            loadFailed = true
            issue = "无法载入网络出口设置。\(error.localizedDescription)"
        }
    }

    private func persist(_ update: (inout ExitRecord) -> Void) throws {
        var next = record
        update(&next)
        record = try store.save(next)
    }

    // MARK: 设置与身份

    /// 只保存。正在运行的出口在重启之后才采用新的设置。
    @discardableResult
    func save(_ settings: ExitSettings) -> Bool {
        guard canEdit else { return false }
        guard settings.errors.isEmpty else {
            fieldErrors = settings.errors
            return false
        }
        guard settings != record.settings else { return true }
        do {
            try persist {
                if $0.settings.runtime != settings.runtime { $0.configRevision = nil }
                $0.settings = settings
            }
            fieldErrors = [:]
            issue = nil
            return true
        } catch {
            issue = error.localizedDescription
            return false
        }
    }

    /// 签发一套新身份。私钥由内核直接写进仅本人可读的目录，不经过控制台。旧身份保留，可以退回。
    func issueIdentity(for settings: ExitSettings) {
        run(.issuing) { [self] in
            guard settings.errors.isEmpty else {
                fieldErrors = settings.errors
                return
            }
            let name = UUID().uuidString
            let parent = store.identityDirectory(name).deletingLastPathComponent()
            try FileManager.default.createDirectory(at: parent, withIntermediateDirectories: true,
                                                    attributes: [.posixPermissions: 0o700])
            var request = ControlRequest(action: .issue)
            request.serverName = settings.serverName
            request.directory = store.identityDirectory(name).path
            let issued: ExitIdentity = try await control.send(request, using: runtime)
            try persist {
                $0.settings = settings
                $0.previousIdentity = $0.identity
                $0.identity = name
                $0.configRevision = nil
            }
            identity = issued
            verification = nil
            fieldErrors = [:]
            startMonitoring()
        }
    }

    var canRestoreIdentity: Bool { canEdit && record.previousIdentity != nil }

    func restoreIdentity() {
        guard canRestoreIdentity else { return }
        run(.issuing) { [self] in
            try persist {
                swap(&$0.identity, &$0.previousIdentity)
                $0.configRevision = nil
            }
            verification = nil
            identity = nil
            try await readIdentity()
        }
    }

    private func readIdentity() async throws {
        guard identity == nil, let name = record.identity else { return }
        var request = ControlRequest(action: .identity)
        request.directory = store.identityDirectory(name).path
        identity = try await control.send(request, using: runtime)
    }

    /// 把客户端需要的两个文件和连接说明放进一个新文件夹。不包含服务器私钥。
    func exportMaterial(to folder: URL) throws {
        guard let identity else { throw CaptureFailure("还没有可以导出的出口身份。") }
        let fs = FileManager.default
        try fs.createDirectory(at: folder, withIntermediateDirectories: false, attributes: [.posixPermissions: 0o700])
        do {
            func write(_ data: Data, as name: String) throws {
                guard data.range(of: Data("PRIVATE KEY-----".utf8)) == nil else { throw IdentityImportError.privateKey }
                guard fs.createFile(atPath: folder.appending(path: name).path, contents: data,
                                    attributes: [.posixPermissions: 0o600]) else { throw CocoaError(.fileWriteUnknown) }
            }
            try write(Data(contentsOf: URL(filePath: identity.tokenFile)), as: "client.token")
            if let ca = identity.caFile { try write(Data(contentsOf: URL(filePath: ca)), as: "ca.pem") }
            try write(Data(connectionNotes.utf8), as: "连接说明.txt")
        } catch {
            try? fs.removeItem(at: folder)
            throw error
        }
    }

    var connectionNotes: String {
        let ports = "端口：\(settings.port)"
        return """
        出口名称：\(name)
        证书名称：\(settings.serverName)
        \(ports)
        信任证书：ca.pem
        客户端凭据：client.token
        证书指纹：\(identity?.fingerprint ?? "")

        在客户端新建出口，填写上面的证书名称并选择这两个文件，再添加通往这台 Mac 的线路。
        client.token 等同密码，请通过可信的方式传送，并在导入后删除副本。

        """
    }

    // MARK: 启停

    private func launchSettings() throws -> ExitLaunch {
        guard let name = record.identity, let port = Int(settings.port) else {
            throw CaptureFailure("请先创建出口身份。")
        }
        return ExitLaunch(
            serverName: settings.serverName, listenHost: settings.listenHost, listenPort: port,
            identityDir: store.identityDirectory(name).path, udp: settings.udp,
            connector: settings.usesTunnel ? .init(stateDir: store.connectorDirectory.path,
                                                   tokenFile: settings.tunnelTokenFile) : nil
        )
    }

    func start() {
        guard canStart else { return }
        run(.starting) { [self] in try await launch() }
    }

    private func launch() async throws {
        if let message = conflict(settings) {
            fieldErrors = ["exitPort": message]
            throw CaptureFailure(message)
        }
        if isTunneled() {
            throw CaptureFailure("远端 IP 隧道会让这个出口的连接改从远端出口出去。请先在主入口关闭远端 IP 隧道。")
        }
        // 先记下版本。应答丢失后，仍能按它认出这一次启动。
        let revision = UUID().uuidString
        try persist { $0.configRevision = revision }
        var request = ControlRequest(action: .start, routeID: "", configRevision: revision)
        request.exit = try launchSettings()
        let started: ExitSnapshot = try await control.send(request, using: runtime)
        guard started.state == .listening, started.requestID == request.requestID,
              started.configRevision == revision else { throw DesktopError.conflict }
        verification = nil
        fieldErrors = [:]
        ingest(started)
    }

    func stop() {
        guard !busy, let owner = snapshot.instance else { return }
        run(.stopping) { [self] in try await stop(owner) }
    }

    private func stop(_ owner: Instance) async throws {
        let stopped: ExitSnapshot = try await control.send(
            ControlRequest(action: .stop, expected: owner, cursor: cursor), using: runtime
        )
        guard stopped.state == .absent else { throw DesktopError.offline }
        ingest(stopped)
    }

    /// 停止后以已保存的设置重新启动。停止失败时不启动第二个。
    func restart() {
        guard canEdit, isConfigured, settings.errors.isEmpty, let owner = snapshot.instance else { return }
        run(.stopping) { [self] in
            try await stop(owner)
            phase = .starting
            try await launch()
        }
    }

    /// 从这台 Mac 以客户端身份连接自己的出口，核对证书、凭据和能力，不访问任何目标。
    func verify() {
        guard isListening, !needsRestart else { return }
        run(.verifying) { [self] in
            verification = nil
            var request = ControlRequest(action: .verify)
            request.exit = try launchSettings()
            verification = try await control.send(request, using: runtime)
        }
    }

    private func run(_ next: Phase, _ body: @escaping @MainActor () async throws -> Void) {
        guard canEdit else { return }
        phase = next
        issue = nil
        operation = Task {
            do { try await body() } catch {
                report(error)
                // 启停的应答可能丢失，按后台的实际状态显示。
                await sample()
            }
            phase = .idle
            operation = nil
        }
    }

    private func report(_ error: Error) {
        let fields = ["serverName": "exitServerName", "listenHost": "exitAddress", "listenPort": "exitPort",
                      "connectorToken": "tunnelToken", "tokenFile": "tunnelToken"]
        if let failure = error as? DesktopError, let field = failure.field.flatMap({ fields[$0] }) {
            fieldErrors = [field: failure.message]
        }
        issue = (error as? DesktopError)?.code == "EADDRINUSE"
            ? "端口 \(settings.port) 已被其他程序占用，请更换端口。" : UUProblem.describe(error)
    }

    // MARK: 状态

    func refresh() { Task { await sample() } }

    private func sample() async {
        do {
            let value: ExitSnapshot = try await control.send(ControlRequest(action: .snapshot, cursor: cursor), using: runtime)
            ingest(value)
        } catch {
            // 从未启动过时没有控制记录，内核缺失也不影响判断。
            let pid = store.stateDirectory.appending(path: "server.pid").path
            snapshot = ExitSnapshot(state: FileManager.default.fileExists(atPath: pid) ? .unknown : .absent)
        }
    }

    private func ingest(_ value: ExitSnapshot) {
        if snapshot.runID != value.runID { verification = nil }
        snapshot = value
        if let cursor = value.cursor { self.cursor = cursor }
        let known = Set(recent.map(\.id))
        let fresh = value.events.filter { !known.contains($0.id) }
        if !fresh.isEmpty { recent = Array((fresh.reversed() + recent).prefix(200)) }
    }

    /// 没有设置过出口时不启动任何进程。
    func startMonitoring() {
        guard monitor == nil else { return }
        guard isConfigured || loadFailed else {
            snapshot = ExitSnapshot(state: .absent)
            return
        }
        monitor = Task { [weak self] in
            await self?.sample()
            self?.startIfRequested()
            while !Task.isCancelled {
                let interval = self?.snapshot.state == .absent ? 5 : 1
                do { try await Task.sleep(for: .seconds(interval)) } catch { return }
                guard let self else { return }
                if !busy { await sample() }
                if identity == nil { try? await readIdentity() }
            }
        }
    }

    private func startIfRequested() {
        if settings.startOnOpen && canStart { start() }
    }

    func endMonitoring() {
        monitor?.cancel()
        monitor = nil
    }

    /// 供退出流程等待。返回是否已经确认停止。
    func stopForExit() async -> Bool {
        await operation?.value
        stop()
        await operation?.value
        return snapshot.state == .absent
    }
}

extension ExitSettings {
    /// 影响运行的内容。名称和自动启动的变化不需要重启出口。
    fileprivate var runtime: Self {
        var next = self
        next.name = ""
        next.startOnOpen = false
        return next
    }
}
