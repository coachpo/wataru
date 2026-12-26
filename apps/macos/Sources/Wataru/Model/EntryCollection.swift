import Foundation
import Observation

@MainActor
struct ProxyEntry: Identifiable {
    let id: UUID
    let model: AppModel
    var isPrimary: Bool { !model.store.isAdditional }
    var name: String { model.record.entryName ?? (isPrimary ? "主入口" : "入口 \(id.uuidString.prefix(6))") }
}

/// 选择只决定窗口和菜单显示哪个入口。后台、运行回执和编辑事务始终归原模型所有。
@MainActor @Observable
final class EntryCollection {
    private(set) var entries: [ProxyEntry]
    private(set) var selected: ProxyEntry
    let localTun: LocalTunRuntime
    let center = ConnectionCenter()
    let subscriptions: SubscriptionStore
    let recommended = RecommendedStore()
    var primary: AppModel { entries[0].model }
    var hasBackground: Bool { entries.contains { $0.model.snapshot.instance != nil } }
    @ObservationIgnored private let makeModel: (ConfigStore) -> AppModel
    @ObservationIgnored private var monitors: [UUID: Task<Void, Never>] = [:]
    @ObservationIgnored var onQuit: () -> Void = {}
    @ObservationIgnored var onExit: (UUID, String) -> Void = { _, _ in }
    @ObservationIgnored var openConsole: () -> Void = {}
    private var category = NetworkCategory.other
    private(set) var stoppingAll = false
    let base: ConfigStore
    private(set) var workspace: WorkspaceIndex
    private(set) var workspaceIssue: String?

    init(store: ConfigStore, localTun: LocalTunRuntime = LocalTunRuntime(),
         subscriptions: SubscriptionStore = SubscriptionStore(),
         makeModel: @escaping (ConfigStore) -> AppModel = { AppModel(store: $0) }) {
        base = store
        self.localTun = localTun
        self.subscriptions = subscriptions
        self.makeModel = makeModel
        let index: WorkspaceIndex
        do {
            index = try WorkspaceIndex.read(store)
        } catch {
            index = WorkspaceIndex()
            workspaceIssue = "无法载入配置索引，请先检查应用数据目录。"
        }
        workspace = index
        let first = ProxyEntry(id: UUID(), model: makeModel(index.store(store)))
        entries = [first]
        selected = first
        attach(first)
        do {
            for entry in try additionalEntries(for: primary.store) {
                entries.append(entry)
                attach(entry)
            }
        } catch {
            workspaceIssue = "无法列出其他入口：\(error.localizedDescription)"
        }
        if let workspaceIssue { first.model.issue = workspaceIssue }
        else { activatePolicies() }
    }

    private func activatePolicies() {
        subscriptions.availableTargets = { [weak self] in
            guard let self else { return [] }
            let ids = entries.filter { !$0.model.config.proxy.isFixed }.map(\.localTunID)
            let groups = try? LocalTunSettings.load(from: primary.store).groups.filter(\.enabled).map(\.target)
            return Set(ids).union(groups ?? []).union(RecommendedGroups.targets)
        }
        subscriptions.isCaptureActive = { [weak self] in
            guard let self else { return true }
            return localTun.ownsCapture || entries.contains { entry in
                do { return try entry.model.capture.busy || entry.model.capture.activeLease() != nil }
                catch { return true }
            }
        }
        subscriptions.resolveDownloadPort = { [weak self] id in
            guard let self, let entry = entries.first(where: { $0.localTunID == id }) else {
                throw CaptureFailure("订阅下载入口不可用。")
            }
            await entry.model.syncStatus()
            return try LocalTunSettings.eligibleEntry(entry).port
        }
        subscriptions.activate(primary.store)
        recommended.activate(primary.store, in: self)
    }

    private func additionalEntries(for store: ConfigStore) throws -> [ProxyEntry] {
        let keys: Set<URLResourceKey> = [.isDirectoryKey, .isSymbolicLinkKey]
        let folders: [URL]
        do {
            folders = try FileManager.default.contentsOfDirectory(
                at: store.directory.appending(path: "entries"), includingPropertiesForKeys: Array(keys))
        } catch CocoaError.fileReadNoSuchFile { return [] }
        return try folders.sorted(by: { $0.lastPathComponent < $1.lastPathComponent }).compactMap { folder in
            guard let id = UUID(uuidString: folder.lastPathComponent) else { return nil }
            let info = try folder.resourceValues(forKeys: keys)
            guard info.isDirectory == true, info.isSymbolicLink != true else { return nil }
            return ProxyEntry(id: id, model: makeModel(store.child(id: id)))
        }
    }

    func activateWorkspace(_ next: WorkspaceIndex, expectedCount: Int? = nil) throws {
        guard !localTun.ownsCapture else { throw BackupFailure("恢复工作区前请先停止本地 TUN。") }
        let store = next.store(base)
        let first = ProxyEntry(id: UUID(), model: makeModel(store))
        let loaded = try [first] + additionalEntries(for: store)
        guard expectedCount.map({ $0 == loaded.count }) ?? true,
              next.current == nil || first.model.record.version != nil,
              loaded.dropFirst().allSatisfy({ $0.model.record.version != nil }),
              loaded.allSatisfy({ !$0.model.loadFailed && $0.model.record.pending == nil }) else {
            throw ConfigStoreError.invalid
        }
        guard try Set(additionalEntries(for: primary.store).map(\.id)) == Set(entries.dropFirst().map(\.id)) else {
            throw ConfigStoreError.conflict
        }
        try ensureStopped(loaded)
        try ensureStopped(entries)
        try next.publish(base, replacing: workspace)
        let watched = !monitors.isEmpty
        endMonitoring()
        for entry in entries {
            entry.model.generation += 1
            entry.model.draftSave?.cancel()
            entry.model.entries = nil
        }
        workspace = next
        center.reset()
        entries = loaded
        selected = first
        for entry in loaded {
            attach(entry)
            if entry.model.record.restoreReview != nil { entry.model.page = .routes }
            if watched { monitor(entry, allowAutoStart: false) }
        }
        if watched { primary.syncPreferences() }
        activatePolicies()
        primary.notify("已载入 \(entries.count) 个入口，未启动服务")
    }

    private func attach(_ entry: ProxyEntry) {
        let model = entry.model
        model.entries = self
        model.openConsole = { [weak self] in self?.openConsole() }
        model.quitApplication = { [weak self] in self?.onQuit() }
        let id = entry.id
        model.unexpectedExit = { [weak self, weak model] kind in
            self?.onExit(id, (model?.record.entryName ?? "主入口") + " · " + kind)
        }
    }

    var canSwitch: Bool {
        let model = selected.model
        return !stoppingAll && model.canNavigate && !model.showProbeOptions && !model.uu.isSigningIn
    }

    private func leaving(_ action: @escaping () -> Void) {
        guard canSwitch else { return }
        let current = selected.model
        current.guardChanges {
            if current.showWizard && !current.persistWizard() { return }
            current.editor = nil
            action()
        }
    }

    func select(_ entry: ProxyEntry) {
        guard entry.id != selected.id, entries.contains(where: { $0.model === entry.model }) else { return }
        leaving { self.selected = entry }
    }

    func showExit(_ id: String) {
        guard let entry = entries.first(where: { $0.id.uuidString == id }) else { return }
        leaving {
            self.selected = entry
            entry.model.navigate(.overview)
        }
    }

    func validationMessage(name: String, port: String?, renaming: Bool) -> String? {
        let trimmed = name.trimmingCharacters(in: .whitespacesAndNewlines)
        if trimmed.isEmpty { return "请填写入口名称。" }
        if entries.contains(where: { (!renaming || $0.id != selected.id) &&
            $0.name.localizedCaseInsensitiveCompare(trimmed) == .orderedSame }) {
            return "已有同名入口。"
        }
        guard let port else { return nil }
        let proxy = ProxyConfig(listenPort: port)
        return proxy.errors["listenPort"] ?? conflict(proxy, excluding: nil)
    }

    func conflict(_ proxy: ProxyConfig, excluding model: AppModel?, routes: [Route] = []) -> String? {
        for entry in entries where entry.model !== model {
            let other = entry.model
            var listeners = [other.config.proxy]
            if let pending = other.record.pending { listeners.append(pending.config.proxy) }
            if let address = other.snapshot.boundAddress, let port = other.snapshot.boundPort {
                listeners.append(ProxyConfig(listenHost: address, listenPort: String(port)))
            }
            if listeners.contains(where: { proxy.overlaps($0) }) {
                return "监听地址与“\(entry.name)”冲突，请更换端口。"
            }
            let forwarders = other.config.routes + (other.record.pending?.config.routes ?? [])
            if forwarders.contains(where: { proxy.conflicts(with: $0) }) ||
                listeners.contains(where: { listener in routes.contains { listener.conflicts(with: $0) } }) {
                return "监听地址与“\(entry.name)”的线路互相占用。请分开本地代理端口和转发端口。"
            }
        }
        return nil
    }

    /// 在第一笔异步预检前保留意向，避免两个自动启动的入口同时判断资源空闲。
    func reserve(_ config: Configuration, for owner: AppModel) throws {
        let mode = config.capture.mode
        let routes = config.activeRoutes
        let devices = Set(routes.compactMap { $0.transport == .uu ? $0.uu?.deviceID : nil })
        let external = routes.contains(where: \.isExternal)
        func conflict(_ message: String) -> DesktopError {
            DesktopError(code: "ERR_CONFIG", message: message, field: "capture")
        }
        if localTun.ownsCapture {
            throw conflict("请先停止本地 TUN，再启动或改动入口。")
        }
        if owner.store.isAdditional && mode != .manual {
            throw conflict("请在主入口配置系统接管。")
        }
        if mode.usesNetworkExtension && external {
            throw conflict("无法排除外部转发器的网络流量。请使用手动或系统代理，或选择内置客户端。")
        }
        for entry in entries where entry.model !== owner {
            let other = entry.model
            var peers = [other.reservedConfiguration, other.record.pending?.config].compactMap { $0 }
            if other.snapshot.state != .absent { peers.append(other.config) }
            for peer in peers {
                if mode == .tun || peer.capture.mode == .tun {
                    throw conflict("TUN 可能接管其他入口的外层流量。请先停止“\(entry.name)”或在主入口关闭 TUN。")
                }
                if mode.usesNetworkExtension && peer.activeRoutes.contains(where: \.isExternal) ||
                    peer.capture.mode.usesNetworkExtension && external {
                    throw conflict("“\(entry.name)”与本入口的外部转发和系统扩展可能形成回环。请先改用手动代理。")
                }
                if peer.activeRoutes.contains(where: { $0.transport == .uu && devices.contains($0.uu?.deviceID ?? "") }) {
                    throw DesktopError(code: "ERR_CONFIG", message: "“\(entry.name)”已选择同一台 UU 主机。请先停止该入口或更换设备。", field: "routes")
                }
            }
        }
        owner.reservedConfiguration = config
    }

    func add(name: String, port: String, copyCurrent: Bool) {
        if let message = validationMessage(name: name, port: port, renaming: false) {
            selected.model.issue = message
            return
        }
        let source = selected.model
        guard !copyCurrent || (source.canEdit && source.config.selectedRoute != nil) else { return }
        leaving {
            let id = UUID()
            let store = self.primary.store.child(id: id)
            var config = copyCurrent ? source.config : Configuration(runtime: store.runtime)
            config.proxy.listenHost = "127.0.0.1"
            config.proxy.listenPort = port
            config.capture = CaptureProfile()
            config.preferences = Preferences()
            if !copyCurrent {
                config.policy.mode = .proxy
                config.routePolicy = .locked
            }
            if config.routes.contains(where: { config.proxy.conflicts(with: $0) }) {
                source.issue = "新入口不能与所复制线路的本机转发端口相同。"
                return
            }
            let draft = copyCurrent ? nil : WizardDraft(configuration: config)
            do {
                _ = try store.save(ConfigRecord(current: config, wizard: draft,
                    entryName: name.trimmingCharacters(in: .whitespacesAndNewlines)))
                let entry = ProxyEntry(id: id, model: self.makeModel(store))
                self.attach(entry)
                self.entries.append(entry)
                self.selected = entry
                if !self.monitors.isEmpty { self.monitor(entry) }
            } catch {
                source.issue = "无法新增入口：\(error.localizedDescription)"
            }
        }
    }

    func rename(_ name: String) {
        guard canSwitch, !selected.model.loadFailed else { return }
        if let message = validationMessage(name: name, port: nil, renaming: true) {
            selected.model.issue = message
            return
        }
        let model = selected.model
        var record = model.record
        if model.showWizard { record.wizard = model.wizard.persistable }
        record.entryName = name.trimmingCharacters(in: .whitespacesAndNewlines)
        model.persist(record)
    }

    var canRemove: Bool {
        let model = selected.model
        return !selected.isPrimary && canSwitch && model.canEdit && model.snapshot.state == .absent &&
            model.record.pending == nil && !model.probe.isRunning && !model.uu.isLoading
    }

    func requestRemoval() {
        guard canRemove else { return }
        let entry = selected
        let model = entry.model
        model.confirm(Confirmation(symbol: "minus.circle", title: "移除“\(entry.name)”？",
            detail: "未保存的编辑将丢失。配置、日志和内置登录数据移入 Removed Entries 文件夹，外部身份文件不变。",
            action: "移除入口", destructive: true) {
            guard self.selected.id == entry.id, self.canRemove else { return }
            do {
                try model.store.retire(version: model.record.version)
                self.monitors.removeValue(forKey: entry.id)?.cancel()
                model.generation += 1
                model.draftSave?.cancel()
                self.selected = self.entries[0]
                self.entries.removeAll { $0.id == entry.id }
            } catch {
                model.issue = "未能移除入口：\(error.localizedDescription)"
            }
        })
    }

    func startMonitoring() {
        for entry in entries { monitor(entry) }
    }

    private func monitor(_ entry: ProxyEntry, allowAutoStart: Bool = true) {
        guard monitors[entry.id] == nil else { return }
        let model = entry.model
        model.networkEnvironmentChanged(category)
        let autoStart = allowAutoStart && workspaceIssue == nil
        monitors[entry.id] = Task { [weak self] in
            await model.bootstrap(allowAutoStart: autoStart)
            self?.sampleConnections()
            while !Task.isCancelled {
                let interval = model.snapshot.state == .absent ? 5 : 1
                do { try await Task.sleep(for: .seconds(interval)) } catch { return }
                await model.syncStatus()
                if !Task.isCancelled { self?.sampleConnections() }
            }
        }
    }

    private func sampleConnections() {
        center.update(entries)
        localTun.checkBindings()
    }

    func networkChanged(_ category: NetworkCategory) {
        self.category = category
        localTun.networkChanged()
        for entry in entries { entry.model.networkEnvironmentChanged(category) }
    }

    func endMonitoring() {
        localTun.stop()
        subscriptions.deactivate()
        recommended.deactivate()
        for task in monitors.values { task.cancel() }
        monitors.removeAll()
        for entry in entries { entry.model.probe.cancel() }
    }

    func requestQuit(keepRunning: Bool?) {
        let model = selected.model
        if localTun.ownsCapture {
            openConsole()
            guard localTun.isRunning, !localTun.busy, model.confirmation == nil else {
                model.issue = "请等待本地 TUN 操作完成。"
                return
            }
            model.confirm(Confirmation(symbol: "network", title: "退出前停止本地 TUN？",
                detail: "将撤销本地 TUN 的路由和分域 DNS，相关连接会中断。之后可选择是否保留代理入口。",
                action: "停止接管并继续", destructive: true) {
                    Task {
                        if await self.localTun.stopForExit() {
                            model.requestQuit(keepRunning: keepRunning)
                        } else { model.issue = self.localTun.status }
                    }
                })
            return
        }
        if keepRunning != true { openConsole() }
        guard !stoppingAll, model.confirmation == nil, !model.showProbeOptions, !model.editingPolicyRule else { return }
        if let blocked = entries.first(where: { $0.model.quitBlocked || $0.model.snapshot.state == .loading }) {
            model.issue = "请等待“\(blocked.name)”完成当前操作后再退出。"
            return
        }
        model.guardChanges {
            if model.showWizard && !model.persistWizard() { return }
            guard self.entries.allSatisfy({ $0.model.saveCancellationIfNeeded() }) else {
                model.issue = "请先处理未保存的取消请求。"
                return
            }
            let active = self.entries.filter { $0.model.snapshot.state != .absent }
            if active.isEmpty || keepRunning == true { self.finishQuit(); return }
            let owners = active.compactMap { item in item.model.snapshot.instance.map { (item, $0) } }
            let names = active.map(\.name).joined(separator: "、")
            guard owners.count == active.count else {
                model.confirm(Confirmation(symbol: "questionmark.circle", title: "部分入口状态未知",
                    detail: "无法确认所有后台。仅退出控制台不会发送停止命令。",
                    action: "仅退出控制台", alternative: "刷新",
                    alternativeAction: { active.forEach { $0.model.refresh() } }, perform: self.finishQuit))
                return
            }
            let stop = { self.stopAll(owners) }
            if keepRunning == false {
                model.confirm(Confirmation(symbol: "stop.circle", title: "停止全部入口并退出？",
                    detail: "将断开以下入口的连接：\(names)。", action: "停止全部并退出",
                    destructive: true, perform: stop))
            } else {
                model.confirm(Confirmation(symbol: "rectangle.portrait.and.arrow.right", title: "退出控制台？",
                    detail: "以下入口仍在运行：\(names)。保留后台后可以从菜单栏管理入口。",
                    action: "仅退出控制台，保留后台", alternative: "停止全部入口并退出",
                    alternativeFirst: !self.primary.config.preferences.keepRunningOnQuit,
                    alternativeDestructive: true, alternativeAction: stop, perform: self.finishQuit))
            }
        }
    }

    private func finishQuit() {
        for entry in entries {
            entry.model.probe.cancel()
            entry.model.uu.cancelSignIn()
        }
        onQuit()
    }

    func requestStopAll() {
        guard canSwitch else { return }
        let model = selected.model
        guard !localTun.ownsCapture else {
            model.issue = "请先停止本地 TUN，再停止全部入口。"
            return
        }
        let active = entries.filter { $0.model.snapshot.state != .absent }
        guard !active.isEmpty else { return }
        let owners = active.compactMap { item in item.model.snapshot.instance.map { (item, $0) } }
        guard owners.count == active.count else {
            model.issue = "请先刷新状态未知的入口。"
            return
        }
        model.confirm(Confirmation(symbol: "stop.circle", title: "停止全部入口？",
            detail: "将断开以下入口的连接：\(active.map(\.name).joined(separator: "、"))。外部客户端继续运行。",
            action: "停止全部", destructive: true) {
            self.stopAll(owners, quit: false)
        })
    }

    private func stopAll(_ owners: [(ProxyEntry, Instance)], quit: Bool = true) {
        guard !stoppingAll else { return }
        guard owners.allSatisfy({ !$0.0.model.quitBlocked && $0.0.model.snapshot.instance == $0.1 }) else {
            selected.model.issue = DesktopError.conflict.message
            return
        }
        stoppingAll = true
        Task {
            defer { stoppingAll = false }
            for (entry, expected) in owners {
                let model = entry.model
                model.serial(.stopping) {
                    try await model.stop(expected)
                    model.reconcile()
                }
                await model.operation?.value
                if model.snapshot.state != .absent {
                    selected = entry
                    model.issue = model.issue ?? DesktopError.conflict.message
                    return
                }
            }
            guard entries.allSatisfy({ $0.model.snapshot.state == .absent }) else {
                selected.model.issue = DesktopError.conflict.message
                return
            }
            if quit { finishQuit() }
        }
    }
}
