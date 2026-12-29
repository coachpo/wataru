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
    /// 这台 Mac 提供的网络出口。它不属于任何入口，也不随工作区切换。
    let sharing: ExitModel
    var primary: AppModel { entries[0].model }
    var hasBackground: Bool { sharing.isRunning || entries.contains { $0.model.snapshot.instance != nil } }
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
         subscriptions: SubscriptionStore = SubscriptionStore(), sharing: ExitModel? = nil,
         makeModel: @escaping (ConfigStore) -> AppModel = { AppModel(store: $0) }) {
        base = store
        self.sharing = sharing ?? ExitModel(store)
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
        self.sharing.conflict = { [weak self] in self?.conflict(with: $0) }
        self.sharing.isTunneled = { [weak self] in
            self?.entries.contains { $0.model.participants.contains { $0.configuration.capture.mode == .tun } } == true
        }
    }

    /// 出口与各入口不能争用同一个监听地址。线路拨向这台 Mac 的出口是允许的。
    private func conflict(with exit: ExitSettings) -> String? {
        for entry in entries {
            let model = entry.model
            var listeners = [model.config, model.record.pending?.config, model.reservation?.configuration]
                .compactMap { $0?.proxy }
            if let address = model.snapshot.boundAddress, let port = model.snapshot.boundPort {
                listeners.append(ProxyConfig(listenHost: address, listenPort: String(port)))
            }
            if listeners.contains(where: exit.listener.overlaps) {
                return "监听端口与“\(entry.name)”冲突，请更换端口。"
            }
        }
        return nil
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
        if watched { sharing.startMonitoring() }
        for entry in entries { detach(entry) }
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

    private func detach(_ entry: ProxyEntry) {
        let model = entry.model
        model.periodicProbe.reset()
        model.pendingAutoStartVersion = nil
        model.generation += 1
        model.draftSave?.cancel()
        model.confirmation = nil
        model.confirmedDirectTCP.removeAll()
        model.entries = nil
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

    /// 每个入口各自记得停留的页面。`tab` 指定切换后留在哪一组设置。
    func select(_ entry: ProxyEntry, showing tab: SettingsTab? = nil) {
        guard entry.id != selected.id, entries.contains(where: { $0.model === entry.model }) else { return }
        leaving {
            if let tab, !entry.model.busy, entry.model.editor == nil {
                entry.model.page = .settings
                entry.model.settingsTab = tab
            }
            self.selected = entry
            // 菜单栏切换到有待确认操作的入口后，确认框只能在主窗口中处理。
            if entry.model.confirmation != nil { self.openConsole() }
        }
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
            let configs = [other.config, other.record.pending?.config, other.reservation?.configuration]
                .compactMap { $0 }
            var listeners = configs.map(\.proxy)
            if let address = other.snapshot.boundAddress, let port = other.snapshot.boundPort {
                listeners.append(ProxyConfig(listenHost: address, listenPort: String(port)))
            }
            if listeners.contains(where: { proxy.overlaps($0) }) {
                return "监听地址与“\(entry.name)”冲突，请更换端口。"
            }
            let forwarders = configs.flatMap(\.routes)
            if forwarders.contains(where: { proxy.conflicts(with: $0) }) ||
                listeners.contains(where: { listener in routes.contains { listener.conflicts(with: $0) } }) {
                return "监听地址与“\(entry.name)”的线路互相占用。请分开本地代理端口和拨号端口。"
            }
        }
        if sharing.isRunning || sharing.busy, proxy.overlaps(sharing.settings.listener) {
            return "监听地址与正在提供的网络出口冲突，请更换端口。"
        }
        return nil
    }

    /// 取得计划后立即核对并占用，中间不让出主线程，避免两个自动启动的入口同时判断资源空闲。
    func reserve(_ candidate: Participant, for owner: AppModel, changing: Bool) throws {
        let config = candidate.configuration
        if let message = conflict(config.proxy, excluding: owner, routes: config.routes) {
            throw DesktopError(code: "ERR_CONFIG", message: message, field: "listenPort")
        }
        try owner.captureReview(for: config, routes: candidate.routes, changing: changing).validate()
        let devices = Set(candidate.routes.compactMap { $0.transport == .uu ? $0.uu?.deviceID : nil })
        for entry in entries where entry.model !== owner {
            // 双方都要等到计划确定才会占用设备，先完成的一方先得，另一方随后会在这里看到它。
            for peer in entry.model.participants where peer.planned {
                if peer.routes.contains(where: { $0.transport == .uu && devices.contains($0.uu?.deviceID ?? "") }) {
                    throw DesktopError(code: "ERR_CONFIG", message: "“\(entry.name)”已选择同一台 UU 主机。请先停止该入口或更换设备。", field: "routes")
                }
            }
        }
        owner.reservation = candidate
    }

    func add(name: String, port: String, copyCurrent: Bool) {
        if let message = validationMessage(name: name, port: port, renaming: false) {
            selected.model.issue = message
            return
        }
        let source = selected.model
        guard !copyCurrent || (source.canEdit && source.config.outbound != nil) else { return }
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
                source.issue = "新入口不能占用所复制线路的本机拨号端口。"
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
                self.detach(entry)
                self.selected = self.entries[0]
                self.entries.removeAll { $0.id == entry.id }
            } catch {
                model.issue = "未能移除入口：\(error.localizedDescription)"
            }
        })
    }

    func startMonitoring() {
        for entry in entries { monitor(entry) }
        sharing.startMonitoring()
    }

    var isMonitoring: Bool { !monitors.isEmpty }
    var awaitingInitialStatus: Bool { entries.contains { $0.model.initialRefresh } }

    /// 首次采样并发执行。等最后一个入口完成状态核对及旧租约恢复，再处理同批启动意向。
    func finishedBootstrap(of model: AppModel, allowAutoStart: Bool) async {
        if allowAutoStart && model.canStartOnOpen { model.pendingAutoStartVersion = model.record.version }
        guard !awaitingInitialStatus else { return }
        let batch = entries
        defer { for entry in batch { entry.model.pendingAutoStartVersion = nil } }
        if primary.snapshot.state == .listening, primary.config.capture.mode.usesNetworkExtension {
            primary.syncNetworkState()
            await primary.capture.finishReconciliation()
        }
        func requested(_ entry: ProxyEntry) -> Bool {
            let candidate = entry.model
            // 等待期间已自行操作或更换配置的入口不再消费旧的自动启动请求。
            guard !Task.isCancelled, !stoppingAll, workspaceIssue == nil, candidate.entries === self,
                  let version = candidate.pendingAutoStartVersion else { return false }
            return version == candidate.record.version && candidate.canStartOnOpen
        }
        let main = batch[0]
        // 需要询问时主入口尚不占用资源。先让同批手动入口取得各自的监听回执，再一次性列出实际拨号点，
        // 避免弹窗刚出现就被同批启动的换代作废。此时还没有计划，按全部线路判断会不会询问。
        let deferReview = requested(main) && primary.config.capture.mode == .transparent &&
            primary.captureReview(for: primary.config, routes: primary.config.routes).needsConfirmation
        var starting: [Task<Void, Never>] = []
        for entry in batch where requested(entry) {
            if deferReview && entry.isPrimary { continue }
            entry.model.start()
            if deferReview, let operation = entry.model.operation { starting.append(operation) }
            // 主入口自身无需确认时，先完成透明接管。否则附加入口的临时预留也会让主入口弹出确认。
            if entry.isPrimary && entry.model.config.capture.mode == .transparent &&
                batch.dropFirst().contains(where: { requested($0) }) {
                await entry.model.operation?.value
            }
        }
        if deferReview {
            for operation in starting { await operation.value }
            if requested(main) { main.model.start() }
        }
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
        sharing.endMonitoring()
        subscriptions.deactivate()
        recommended.deactivate()
        for task in monitors.values { task.cancel() }
        monitors.removeAll()
        for entry in entries {
            entry.model.pendingAutoStartVersion = nil
            entry.model.probe.cancel()
            entry.model.periodicProbe.reset()
        }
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
            if let failed = self.entries.first(where: { !$0.model.saveCancellationIfNeeded() }) {
                self.selected = failed
                if keepRunning == true { self.openConsole() }
                return
            }
            let active = self.entries.filter { $0.model.snapshot.state != .absent }
            let sharing = self.sharing.isRunning
            if (active.isEmpty && !sharing) || keepRunning == true { self.finishQuit(); return }
            let owners = active.compactMap { item in item.model.snapshot.instance.map { (item, $0) } }
            let names = (active.map(\.name) + (sharing ? ["网络出口“\(self.sharing.name)”"] : [])).joined(separator: "、")
            guard owners.count == active.count else {
                model.confirm(Confirmation(symbol: "questionmark.circle", title: "部分入口状态未知",
                    detail: "无法确认所有后台。仅退出控制台不会发送停止命令。",
                    action: "仅退出控制台", alternative: "刷新",
                    alternativeAction: { active.forEach { $0.model.refresh() } }, perform: self.finishQuit))
                return
            }
            let stop = { self.stopAll(owners) }
            if keepRunning == false {
                model.confirm(Confirmation(symbol: "stop.circle", title: "停止全部服务并退出？",
                    detail: "将断开以下服务的连接：\(names)。", action: "停止全部并退出",
                    destructive: true, perform: stop))
            } else {
                model.confirm(Confirmation(symbol: "rectangle.portrait.and.arrow.right", title: "退出控制台？",
                    detail: "以下服务仍在运行：\(names)。保留后台后可以从菜单栏管理。",
                    action: "仅退出控制台，保留后台", alternative: "停止全部服务并退出",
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
            detail: "将断开以下入口的连接：\(active.map(\.name).joined(separator: "、"))。不会停止独立运行的转发程序。",
            action: "停止全部", destructive: true) {
            self.stopAll(owners, quit: false)
        })
    }

    private func stopAll(_ owners: [(ProxyEntry, Instance)], quit: Bool = true) {
        guard !stoppingAll else { return }
        guard owners.allSatisfy({ $0.0.model.entries === self && $0.0.model.snapshot.instance == $0.1 }) else {
            selected.model.issue = DesktopError.conflict.message
            return
        }
        // 已确认全停，不能再消费等待同批回执的自动启动。预检时快照仍可能是 absent，
        // 不可只检查弹窗里列出的实例，或把未获确认的新实例一起停止。
        for entry in entries { entry.model.pendingAutoStartVersion = nil }
        if let blocked = entries.first(where: { $0.model.quitBlocked || $0.model.initialRefresh }) {
            selected.model.issue = "请等待“\(blocked.name)”完成当前操作后再停止全部入口。"
            return
        }
        guard entries.count(where: { $0.model.snapshot.state != .absent }) == owners.count else {
            selected.model.issue = DesktopError.conflict.message
            return
        }
        stoppingAll = true
        Task {
            defer { stoppingAll = false }
            for (entry, expected) in owners {
                let model = entry.model
                var confirmed = false
                model.serial(.stopping) { _ in
                    try await model.stop(expected)
                    model.reconcile()
                } success: {
                    confirmed = true
                }
                await model.operation?.value
                // 失败后的核对也可能得到 absent，只有本次停止的成功回执才允许继续。
                guard confirmed, model.snapshot.state == .absent else {
                    let message = model.issue ?? DesktopError.conflict.message
                    model.issue = message
                    // 全停确认不包含丢弃另一入口的表单。切换窗口会销毁视图中的未保存输入。
                    let current = selected.model
                    if current !== model && (current.dirty || current.showWizard) {
                        current.issue = "未确认“\(entry.name)”停止：\(message)"
                    } else {
                        selected = entry
                    }
                    return
                }
            }
            guard entries.allSatisfy({ $0.model.snapshot.state == .absent }) else {
                selected.model.issue = DesktopError.conflict.message
                return
            }
            guard quit else { return }
            if sharing.isRunning, await !sharing.stopForExit() {
                selected.model.issue = "未能停止网络出口：\(sharing.issue ?? "状态未知")"
                return
            }
            finishQuit()
        }
    }
}
