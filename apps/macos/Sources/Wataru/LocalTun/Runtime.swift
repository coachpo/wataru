import Foundation
import Observation

struct LocalTunDecision: Decodable, Equatable, Sendable {
    let action: String
    let ruleID: String?
    let entryID: String?
    let reason: String?
    let success: Bool?
    let latencyMs: Double?
    let sourceID: String?

    init(action: String, ruleID: String? = nil, entryID: String? = nil, reason: String? = nil,
         success: Bool? = nil, latencyMs: Double? = nil, sourceID: String? = nil) {
        self.action = action
        self.ruleID = ruleID
        self.entryID = entryID
        self.reason = reason
        self.success = success
        self.latencyMs = latencyMs
        self.sourceID = sourceID
    }
}

private struct TunEvent: Decodable {
    let event: String
    let id: UInt64
    var entryID: String?
    var success: Bool?
    var latencyMs: Double?
    var ok: Bool?
}

/// 不能在主线程执行同步 XPC；同一租约的激活、心跳和清理串行进行。
private actor TunSession {
    let handle: LocalTunHandle
    private var closed = false

    init(_ handle: LocalTunHandle) { self.handle = handle }

    func activate() throws {
        guard handle.worker.process.isRunning, !closed else { throw CaptureFailure.offline }
        try handle.files.renew()
        try handle.lease.activate()
        try handle.files.renew()
        guard handle.worker.process.isRunning else { throw CaptureFailure.offline }
    }

    func tick(readUplink: @Sendable () throws -> LocalTunUplink) throws {
        guard !closed else { return }
        guard handle.worker.process.isRunning else { throw CaptureFailure("协议栈已退出。") }
        guard try readUplink() == handle.uplink else { throw CaptureFailure("网络或解析器已变化，请重新启动。") }
        try handle.lease.heartbeat()
        try handle.files.renew()
    }

    func close() throws {
        guard !closed else { return }
        closed = true
        try handle.close()
    }
}

@MainActor @Observable
final class LocalTunRuntime {
    typealias LeaseFactory = @Sendable (LocalTunConfig, LocalTunUplink) throws -> any LocalTunLease
    let health = LocalTunHealth()
    let dnsCache = LocalTunDNSCache()
    private(set) var busy = false
    private(set) var installed = false
    private(set) var status = "本地 TUN 未开启"
    private(set) var ownsCapture = false
    private(set) var isRunning = false
    private(set) var recentDecisions: [LocalTunDecision] = []
    @ObservationIgnored private var recentIDs: [UInt64] = []
    @ObservationIgnored private var generation = UUID()
    @ObservationIgnored private weak var collection: EntryCollection?
    @ObservationIgnored private var session: TunSession?
    @ObservationIgnored private var reader: Task<Void, Never>?
    @ObservationIgnored private var monitor: Task<Void, Never>?
    @ObservationIgnored private var current: LocalTunConfig?
    @ObservationIgnored private var recommendation: RecommendedPlan?
    @ObservationIgnored private var healthGroups: Set<String> = []
    @ObservationIgnored private var instances: [String: Instance] = [:]
    @ObservationIgnored private var registered: [LocalTunEntry] = []
    @ObservationIgnored private var withdrawn: Set<String> = []
    @ObservationIgnored private let readUplink: @Sendable () throws -> LocalTunUplink
    @ObservationIgnored private let leaseFactory: LeaseFactory
    @ObservationIgnored private let servicePresent: @Sendable () -> Bool

    init(readUplink: @escaping @Sendable () throws -> LocalTunUplink = LocalTunUplink.read,
         servicePresent: @escaping @Sendable () -> Bool = { LocalTunServiceClient.hasInstallation },
         leaseFactory: @escaping LeaseFactory = { config, uplink in
             try LocalTunServiceClient(fakeIP: config.fakeIP, domains: config.domains, networks: config.networks,
                                       exclude: config.exclude + config.dns.upstreams + uplink.dns)
         }) {
        self.readUplink = readUplink
        self.servicePresent = servicePresent
        self.leaseFactory = leaseFactory
    }

    private func manage(_ label: String, _ operation: @escaping @Sendable () throws -> String) {
        guard !busy, !ownsCapture else { return }
        busy = true
        status = label
        Task {
            defer { installed = servicePresent(); busy = false }
            do { status = try await Task.detached(operation: operation).value }
            catch { status = error.localizedDescription }
        }
    }

    func refresh() {
        let present = servicePresent
        manage("正在核对本地服务…") {
            guard present() else { return "尚未安装。安装需要管理员授权，日常启停不需要。" }
            return try LocalTunServiceClient.status()
                ? "另一个控制台持有接管，请先在那里停止。"
                : "服务可用 · 本地 TUN 未开启"
        }
    }

    func install() {
        manage("正在请求安装授权…") {
            try LocalTunServiceClient.install()
            return "服务已安装并核验 · 尚未接管"
        }
    }

    func uninstall() {
        manage("正在请求卸载授权…") {
            try LocalTunServiceClient.uninstall()
            return "服务已卸载"
        }
    }

    func repair() {
        manage("正在核对本地服务注册…") {
            try LocalTunServiceClient.repair()
            return "系统服务注册已核验 · 尚未接管"
        }
    }

    func preview(_ settings: LocalTunSettings, in collection: EntryCollection, host: String,
                 port: Int, process: String?, bundle: String?, sourcePort: Int? = nil) async throws -> LocalTunDecision {
        let config = try LocalTunConfig(settings, in: collection, preview: true)
        let programs = LocalTunPrograms(collection.primary.store.runtime)
        let request = LocalTunPrograms.Preview(config: config, host: host, port: port, process: process,
                                               bundle: bundle, srcPort: sourcePort)
        return try await Task.detached { try programs.preview(request) }.value
    }

    func applyRules(_ settings: LocalTunSettings, replacing original: LocalTunSettings,
                    in collection: EntryCollection) async throws {
        var old = settings
        old.rules = original.rules
        guard settings.usesRules else {
            throw CaptureFailure("全局模式不应用本地规则。请先在「本地 TUN」切回按规则分流。")
        }
        guard old == original, !busy, !ownsCapture || isRunning else {
            throw CaptureFailure("这里只能更新本地规则。请先完成接管或保存其他设置。")
        }
        try settings.validate()
        let store = collection.primary.store
        let ticket = generation
        var config: LocalTunConfig
        if var live = current {
            guard self.collection === collection,
                  settings.rules.allSatisfy({ !$0.enabled || $0.entry == "direct" || $0.entry == "reject"
                      || live.allowedTargets.contains($0.entry) }) else {
                throw CaptureFailure("规则引用了本次接管尚未核对的入口。请先停止本地 TUN。")
            }
            live.profile = .init(rules: settings.rules.filter(\.enabled).map(LocalTunConfig.Rule.init))
            config = live
        } else {
            config = try LocalTunConfig(settings, in: collection, preview: true)
        }
        busy = true
        defer { busy = false }
        let programs = LocalTunPrograms(store.runtime)
        let request = LocalTunPrograms.Preview(config: config, host: "", port: 0, process: nil,
                                              bundle: nil, srcPort: nil)
        let outcome = try await Task.detached { try programs.preview(request, validating: true) }.value
        guard outcome.action == "valid", generation == ticket,
              collection.primary.store.directory == store.directory else { throw ConfigStoreError.conflict }
        try Task.checkCancellation()
        try settings.save(to: store, replacing: original)
        if let session, isRunning {
            do { try session.handle.files.publish(config.profile) }
            catch {
                try original.save(to: store, replacing: settings)
                throw error
            }
            current = config
            recommendation?.settings.rules = settings.rules
            checkBindings()
            collection.center.updateRules(settings.rules)
            recentDecisions = []
            recentIDs = []
            status = "本地覆盖已更新 · 仅作用于新连接"
        }
    }

    func start(_ settings: LocalTunSettings, in collection: EntryCollection) {
        guard !ownsCapture, !busy else { return }
        do {
            guard servicePresent() else { throw CaptureFailure("请先在「系统服务」安装本地 TUN 服务。") }
            guard !collection.stoppingAll, collection.workspaceIssue == nil,
                  !collection.subscriptions.busy, !collection.recommended.busy,
                  !collection.entries.contains(where: { $0.model.busy || $0.model.probe.isRunning || $0.model.loadFailed }),
                  try LocalTunSettings.load(from: collection.primary.store) == settings else {
                throw CaptureFailure("请先完成入口和规则操作，并确认已保存当前设置。")
            }
            let plan = try collection.recommended.plan(for: settings, in: collection)
            let config = try LocalTunConfig(settings, in: collection, preview: false)
            let owners = Dictionary(uniqueKeysWithValues: collection.entries.compactMap { item in
                item.model.snapshot.instance.map { (item.localTunID, $0) }
            })
            try admit(config, in: collection, owners: owners)
            let programs = LocalTunPrograms(collection.primary.store.runtime)
            let open = leaseFactory
            let uplink = readUplink
            let id = UUID()
            generation = id
            self.collection = collection
            if settings.usesRules { collection.subscriptions.activeTargetsConstraint = config.allowedTargets }
            status = "正在验证协议栈和网络归属…"
            ownsCapture = true
            busy = true
            installed = true
            Task {
                do {
                    let handle = try await Task.detached {
                        let net = try uplink()
                        return try LocalTunHandle.prepare(config: config, programs: programs, uplink: net) {
                            try open(config, net)
                        }
                    }.value
                    let next = TunSession(handle)
                    session = next
                    guard id == generation, try uplink() == handle.uplink else { throw CaptureFailure.changed }
                    try admit(config, in: collection, owners: owners)
                    instances = owners
                    registered = config.entries
                    current = config
                    try publishBindings()
                    try await next.activate()
                    guard id == generation else { throw CancellationError() }
                    try admit(config, in: collection, owners: owners)
                    collection.center.beginSession(id, settings: plan.settings)
                    dnsCache.attach(to: handle.files.dnsControl)
                    recommendation = plan
                    try configureHealth(in: collection, config: config, file: handle.files.health)
                    isRunning = true
                    busy = false
                    status = "\(handle.lease.interface) · 已按指定范围接管 TCP · \(registered.count) 个入口"
                    observe(next, handle: handle, id: id)
                } catch {
                    await finish(error.localizedDescription)
                }
            }
        } catch { status = error.localizedDescription }
    }

    private func admit(_ config: LocalTunConfig, in collection: EntryCollection, owners: [String: Instance]) throws {
        guard config.subscriptionsPath == nil || collection.subscriptions.activeTargets.isSubset(of: config.allowedTargets),
              !collection.subscriptions.loadFailed, !collection.stoppingAll else { throw CaptureFailure.changed }
        _ = try LocalTunConfig.exclusions(collection, domains: config.domains, networks: config.networks)
        for link in config.entries {
            guard let item = collection.entries.first(where: { $0.localTunID == link.id }),
                  item.model.snapshot.instance == owners[link.id],
                  try LocalTunSettings.eligibleEntry(item) == link else { throw CaptureFailure.changed }
        }
    }

    private func observe(_ current: TunSession, handle: LocalTunHandle, id: UUID) {
        reader = Task.detached(priority: .utility) { [weak self] in
            do {
                for try await line in handle.worker.events.bytes.lines {
                    if Task.isCancelled { return }
                    guard line.utf8.count <= 32768 else { continue }
                    await self?.receive(Data(line.utf8), id: id)
                }
            } catch {}
            await self?.disconnected(id)
        }
        let read = readUplink
        monitor = Task { [weak self] in
            do {
                while !Task.isCancelled {
                    try await Task.sleep(for: .seconds(3))
                    try await current.tick(readUplink: read)
                    self?.checkBindings()
                }
            } catch {
                if !Task.isCancelled && self?.generation == id {
                    self?.halt(error.localizedDescription)
                }
            }
        }
    }

    private func disconnected(_ id: UUID) {
        if id == generation && isRunning { halt("数据面已断开，请核对网络和组件。") }
    }

    private func receive(_ data: Data, id: UUID) {
        guard isRunning, generation == id, let collection,
              let event = try? JSONDecoder().decode(TunEvent.self, from: data) else { return }
        if event.event == "dnsCache" { dnsCache.receive(data: data); return }
        if event.event == "profile" {
            if event.ok != true { status = "新规则校验失败，保留上次有效规则。" }
            return
        }
        collection.center.ingest(data, session: id, entries: collection.entries)
        if event.event == "decision", let decision = try? JSONDecoder().decode(LocalTunDecision.self, from: data) {
            recentDecisions.insert(decision, at: 0)
            recentIDs.insert(event.id, at: 0)
            if recentIDs.count > 100 { recentDecisions.removeLast(); recentIDs.removeLast() }
        } else if event.event == "result", let index = recentIDs.firstIndex(of: event.id) {
            let item = recentDecisions[index]
            recentDecisions[index] = LocalTunDecision(
                action: item.action, ruleID: item.ruleID, entryID: event.entryID, reason: item.reason,
                success: event.success, latencyMs: event.latencyMs, sourceID: item.sourceID)
        }
    }

    /// 首次启用时核验地址和实例；停用入口先撤销拨号许可，不能让随后绑定同一端口的程序收到数据。
    func withdraw(_ model: AppModel) throws {
        guard ownsCapture else { return }
        guard isRunning, let item = collection?.entries.first(where: { $0.model === model }) else {
            throw CaptureFailure("请等待本地 TUN 操作结束。")
        }
        withdrawn.insert(item.localTunID)
        do { try publishBindings() }
        catch {
            halt("无法更新入口清单，已请求停止本地 TUN。")
            throw error
        }
    }

    /// 接管期间入口只能在不改变监听的前提下更换线路。候选不符合入口要求，或者它的外层地址会被接管时拒绝切换，
    /// 原来的线路和整个接管都不受影响。
    func checkChange(of model: AppModel, to candidate: Configuration, routes: [Route]) throws {
        guard ownsCapture else { return }
        guard isRunning, !busy, let config = current, let collection,
              let entry = collection.entries.first(where: { $0.model === model }) else {
            throw CaptureFailure("请等待本地 TUN 操作结束。")
        }
        if config.entries.contains(where: { $0.id == entry.localTunID }), !LocalTunSettings.isEligible(candidate) {
            throw CaptureFailure("本地 TUN 正在使用「\(entry.name)」，它只能在锁定的线路之间切换。请先停止本地 TUN，再改用自动选路、Local 或其他设置。")
        }
        guard candidate.capture.mode == .manual else {
            throw CaptureFailure("本地 TUN 不能与其他网络接管方式同时使用。")
        }
        _ = try LocalTunConfig.excluded(LocalTunConfig.outside(of: routes), domains: config.domains)
        guard !config.networks.isEmpty else { return }
        // 精确 IP 接管对整机生效，新线路必须是已经确认直连、又不在接管范围内的数字地址。
        var review = TCPUpstreamReview()
        review.include(Participant(candidate, using: routes.map(\.id)), of: model, numericOnly: true)
        guard review.blocker == nil, !review.needsConfirmation else {
            throw CaptureFailure(review.blocker ?? "按目标 IP 接管期间，只能换到已确认直连出口的线路。请先停止本地 TUN，确认后重新开启。")
        }
        let taken = config.networks.map { String($0.prefix { $0 != "/" }) }
        guard !routes.contains(where: { route in taken.contains { isSameHost($0, route.dialHost) } }) else {
            throw CaptureFailure("所选线路的地址正被本地 TUN 接管。请先从接管范围中移除，或选用其他线路。")
        }
    }

    func checkBindings() {
        guard isRunning else { return }
        do { try publishBindings() }
        catch { halt(error.localizedDescription) }
    }

    private func configureHealth(in collection: EntryCollection, config: LocalTunConfig, file: URL) throws {
        guard config.health != nil, let recommendation else { return }
        let settings = recommendation.healthSettings(additionalTargets: collection.subscriptions.activeTargets)
        let ids = Set(settings.groups.filter(\.enabled).map(\.target))
        guard ids != healthGroups else {
            try health.checkBindings(in: collection)
            return
        }
        try health.activate(settings: settings, in: collection, file: file, entries: config.entries, owners: instances)
        healthGroups = ids
    }

    private func publishBindings() throws {
        guard let config = current, let collection, let session else { return }
        // 单个入口缺样只撤回该入口，不撤掉整机选定范围的路由和 DNS。
        _ = try LocalTunConfig.exclusions(collection, domains: config.domains,
                                          networks: config.networks, running: true)
        try configureHealth(in: collection, config: config, file: session.handle.files.health)
        let active = config.entries.filter { item in
            guard !withdrawn.contains(item.id),
                  let proxy = collection.entries.first(where: { $0.localTunID == item.id }),
                  let original = instances[item.id],
                  let live = proxy.model.snapshot.instance,
                  live.sharesListener(with: original),
                  config.workerProof?.contains(where: {
                      $0.id == item.id && $0.pid == proxy.model.snapshot.childPID
                  }) == true,
                  (try? LocalTunSettings.eligibleEntry(proxy)) == item else { return false }
            return Self.usable(proxy.model.snapshot, probePolicy: config.health, now: Date())
        }
        guard active != registered else { return }
        try session.handle.files.publish(active)
        registered = active
        status = active.isEmpty ? "无可用代理入口，需代理的流量将被拒绝。"
            : "\(session.handle.lease.interface) · \(active.count) / \(config.entries.count) 个入口可用"
    }

    /// 入口仍在监听不表示映射仍可达。未启用 URL-Test 时只参考本轮明确的传输失败；
    /// 不以 HTTP 状态或业务目标拒绝判断线路故障，过期的失败样本也不阻止再次尝试。
    static func usable(_ snapshot: ServiceSnapshot, probePolicy: LocalTunHealthPolicy?, now: Date) -> Bool {
        guard let route = snapshot.metrics?.routes?.first(where: { $0.id == snapshot.routeID }) else {
            return snapshot.state == .listening
        }
        guard route.state == "ready" else { return false }
        if route.kind == "uu", let transport = snapshot.transport, transport.session != .connected {
            return false
        }
        guard probePolicy == nil, route.healthy == false,
              route.stage == "TCP/TLS" || route.stage == "TRANSPORT",
              let time = route.checkedAt.flatMap(ActivityFormat.timestamp) else { return true }
        return !(0..<15).contains(now.timeIntervalSince(time))
    }

    func networkChanged() {
        guard isRunning, let session else { return }
        do {
            guard try readUplink() == session.handle.uplink else { throw CaptureFailure.changed }
            checkBindings()
        } catch { halt("网络或解析器已变化，请重新启动本地 TUN。") }
    }

    func suspend() {
        if ownsCapture { halt("电脑进入睡眠，本地 TUN 已请求停止。唤醒后请重新核对并启动。") }
    }

    func stopForExit() async -> Bool {
        guard ownsCapture else { return true }
        guard isRunning && !busy else { return false }
        isRunning = false
        busy = true
        return await finish(nil)
    }

    func stop() { halt(nil) }

    private func halt(_ message: String?) {
        guard ownsCapture else { return }
        if !isRunning {
            if busy { generation = UUID() }
            return
        }
        isRunning = false
        busy = true
        Task { await finish(message) }
    }

    @discardableResult
    private func finish(_ message: String?) async -> Bool {
        let id = generation
        generation = UUID()
        reader?.cancel()
        reader = nil
        monitor?.cancel()
        monitor = nil
        health.stop()
        dnsCache.detach()
        collection?.center.endSession(id)
        let stopping = session
        session = nil
        var issue = message
        do { try await stopping?.close() }
        catch { issue = "请核对虚拟接口和 DNS 是否已恢复。\(error.localizedDescription)" }
        collection?.subscriptions.activeTargetsConstraint = nil
        collection = nil
        current = nil
        recommendation = nil
        healthGroups.removeAll()
        registered.removeAll()
        withdrawn.removeAll()
        instances.removeAll()
        recentDecisions.removeAll()
        recentIDs.removeAll()
        ownsCapture = false
        isRunning = false
        busy = false
        status = issue ?? "本地 TUN 已停止"
        return issue == nil
    }
}
