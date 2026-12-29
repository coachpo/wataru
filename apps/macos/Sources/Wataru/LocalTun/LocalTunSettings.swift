import Foundation
import Network

/// 持久化选择不含端口、身份或运行快照。主入口的界面 UUID 每次重开都会改变。
extension ProxyEntry {
    var localTunID: String { isPrimary ? "primary" : id.uuidString }
}

extension EntryCollection {
    /// 精确 IP 路由对整机生效，未被策略组引用的入口也不能遗漏。
    var exactIPReview: TCPUpstreamReview { reviewExactIP(running: false) }

    private func reviewExactIP(running: Bool) -> TCPUpstreamReview {
        var review = TCPUpstreamReview()
        for entry in entries where entry.model.snapshot.state != .absent {
            // 启用前不允许按过期配置确认。运行中单个成员缺样时由运行协调器撤回其拨号许可。
            if !running && !entry.model.hasKnownUpstreams {
                return TCPUpstreamReview(blocker: "无法核实「\(entry.name)」的运行线路，请先刷新入口状态。")
            }
            review.include(entry.model.running, of: entry.model, numericOnly: true)
        }
        return review
    }

    func checkExactIPUpstreams(running: Bool = false) throws {
        let review = reviewExactIP(running: running)
        if let message = review.blocker { throw CaptureFailure(message) }
        if review.needsConfirmation {
            throw CaptureFailure("接管目标 IP 前，请确认所有运行线路直连出口。使用端口映射时请只用分域 Fake-IP。")
        }
    }
}

struct LocalTunEntry: Codable, Equatable, Sendable {
    let id: String
    let port: Int
}

enum LocalTunGroupMode: String, Codable, CaseIterable, Sendable {
    case auto, fallback, balance, stable

    var title: String {
        switch self {
        case .auto: "自动选择"
        case .fallback: "按序故障转移"
        case .balance: "新连接负载均衡"
        case .stable: "稳定出口"
        }
    }
}

struct LocalTunGroup: Codable, Equatable, Identifiable, Sendable {
    var id = UUID().uuidString
    var name = ""
    var mode: LocalTunGroupMode = .auto
    var members: [String] = []
    var enabled = true

    var target: String { "group:" + id }

    var validationError: String? {
        guard UUID(uuidString: id) != nil else { return "策略组标识无效。" }
        guard !name.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else { return "请填写策略组名称。" }
        guard !members.isEmpty else { return "请为「\(name)」添加入口。" }
        guard members.allSatisfy(LocalTunSettings.isEntry),
              Set(members).count == members.count else { return "「\(name)」只能使用不重复的代理入口。" }
        return nil
    }
}

enum LocalTunRuleKind: String, Codable, CaseIterable, Sendable {
    case domain, suffix, keyword, geoip, geosite, ip, cidr, port, process, bundle
}

struct LocalTunRule: Codable, Equatable, Identifiable, Sendable {
    var id = UUID().uuidString
    var type: LocalTunRuleKind = .suffix
    var value = ""
    var entry = ""
    var enabled = true
}

enum LocalTunMode: String, Codable, CaseIterable, Sendable {
    case rules, proxy, direct

    var title: String {
        switch self {
        case .rules: "按规则分流"
        case .proxy: "全局代理"
        case .direct: "全局直连"
        }
    }
}

struct LocalTunSettings: Codable, Equatable, Sendable {
    var version = 1
    var defaultEntry = ""
    var fakeIP = false
    var domains: [String] = []
    var networks: [String] = []
    var rules: [LocalTunRule] = []
    var groups: [LocalTunGroup] = []
    // 未指定模式的首版快照仍按规则匹配。切换模式不删除其他模式的配置。
    var mode: LocalTunMode?
    var usesRules: Bool { (mode ?? .rules) == .rules }

    static func isEntry(_ id: String) -> Bool { id == "primary" || UUID(uuidString: id) != nil }

    @MainActor
    func targetName(_ target: String, in collection: EntryCollection) -> String {
        if target == "direct" { return "直连" }
        if target == "reject" { return "拒绝" }
        if let name = RecommendedGroups.name(for: target) { return name }
        if let group = groups.first(where: { $0.target == target }) { return "策略组 · \(group.name)" }
        return collection.entries.first(where: { $0.localTunID == target })?.name ?? "目标已失效"
    }

    @MainActor
    func validTarget(_ target: String, in collection: EntryCollection, enabled: Bool) -> Bool {
        target == "direct" || target == "reject" || collection.entries.contains { $0.localTunID == target }
            || RecommendedGroups.isTarget(target)
            || groups.contains { $0.target == target && ($0.enabled || !enabled) }
    }

    static func validDomain(_ value: String) -> Bool {
        let domain = value.lowercased()
        let labels = domain.split(separator: ".", omittingEmptySubsequences: false)
        guard labels.count > 1, value.utf8.count <= 253, value.utf8.allSatisfy({ $0 < 128 }),
              let last = labels.last, last.contains(where: \.isLetter),
              !["local", "localhost", "arpa", "lan", "internal", "invalid"].contains(last) else { return false }
        return labels.allSatisfy { label in
            (1...63).contains(label.utf8.count) && label.first != "-" && label.last != "-"
                && label.utf8.allSatisfy { (97...122).contains($0) || (48...57).contains($0) || $0 == 45 }
        }
    }

    private static func validAddress(_ value: String) -> Bool {
        let parts = value.split(separator: "/", omittingEmptySubsequences: false)
        guard parts.count == 1 || parts.count == 2, !value.contains("%") else { return false }
        let host = String(parts[0])
        if IPv4Address(host) != nil { return parts.count == 1 || parts[1] == "32" }
        return IPv6Address(host) != nil && (parts.count == 1 || parts[1] == "128")
    }

    /// 导入时也执行引用检查，未知成员或停用的目标不能静默改用其他入口。
    func validate() throws {
        guard version == 1 else { throw CaptureFailure("不支持此版本的本地 TUN 配置。") }
        if fakeIP && domains.isEmpty { throw CaptureFailure("请填写要接管的域名后缀。") }
        if !fakeIP && !domains.isEmpty { throw CaptureFailure("请启用 Fake-IP，或移除域名后缀。") }
        if !fakeIP && networks.isEmpty { throw CaptureFailure("请设置接管范围：启用 Fake-IP 或添加目标 IP。") }
        guard domains.count <= 256, networks.count <= 128 else {
            throw CaptureFailure("接管范围不能超过 256 个域名后缀和 128 个目标 IP。")
        }
        if !domains.allSatisfy(Self.validDomain) {
            throw CaptureFailure("请填写完整的 ASCII 域名后缀，不含通配符、地址或本地域名。")
        }
        guard Set(domains.map { $0.lowercased() }).count == domains.count else {
            throw CaptureFailure("请移除重复的域名后缀。")
        }
        if !networks.allSatisfy(Self.validAddress) {
            throw CaptureFailure("只接受单个 IPv4、IPv6 地址或等价的 /32、/128 路由。")
        }
        guard Set(groups.map(\.id)).count == groups.count, Set(rules.map(\.id)).count == rules.count else {
            throw CaptureFailure("规则或策略组标识重复。")
        }
        guard Set(groups.map({ $0.name.trimmingCharacters(in: .whitespacesAndNewlines) })).count == groups.count else {
            throw CaptureFailure("策略组名称不能重复。")
        }
        for group in groups {
            if let error = group.validationError { throw CaptureFailure(error) }
        }
        func valid(_ target: String, enabled: Bool) -> Bool {
            target == "direct" || target == "reject" || Self.isEntry(target)
                || RecommendedGroups.isTarget(target)
                || groups.contains { $0.target == target && ($0.enabled || !enabled) }
        }
        guard mode == .direct && defaultEntry.isEmpty || valid(defaultEntry, enabled: true) else {
            throw CaptureFailure("请选择可用的默认动作。")
        }
        if mode == .proxy && ["direct", "reject"].contains(defaultEntry) {
            throw CaptureFailure("全局代理必须选择明确的代理入口或代理组。")
        }
        for (index, rule) in rules.enumerated() {
            if let error = rule.validationError { throw CaptureFailure("规则 \(index + 1)：\(error)") }
            if !(1...128).contains(rule.id.utf8.count)
                || !rule.id.allSatisfy({ $0.isASCII && ($0.isLetter || $0.isNumber || "-_.:".contains($0)) })
                || !valid(rule.entry, enabled: rule.enabled) {
                throw CaptureFailure("请核对规则 \(index + 1) 的标识和目标，启用的规则不能引用停用的组。")
            }
        }
    }

    /// 协议栈按入口判断去向，入口自己不能再分流或改道，否则规则与实际路径对不上。
    static func isEligible(_ config: Configuration) -> Bool {
        guard case .route = config.outbound else { return false }
        return !config.proxy.isFixed && config.capture.mode == .manual && config.policy.mode == .proxy &&
            !config.policy.rules.contains(where: \.enabled) &&
            config.routePolicies.values.allSatisfy { $0 == .locked }
    }

    @MainActor
    static func eligibleEntry(_ entry: ProxyEntry) throws -> LocalTunEntry {
        let model = entry.model
        let config = model.record.current
        let snapshot = model.snapshot
        guard isEligible(config), let route = config.remoteRoute else {
            throw CaptureFailure("「\(entry.name)」需为手动全局代理，锁定一条线路且不启用覆盖规则。")
        }
        // 切换线路期间原来的配置照常使用，入口仍然可用。
        guard !model.loadFailed, !model.needsReload,
              model.record.pending == nil || model.record.pending?.phase == .applying,
              snapshot.state == .listening, snapshot.instance != nil, snapshot.runID != nil,
              snapshot.configRevision == model.record.configRevision, snapshot.routeID == route.id,
              snapshot.metrics?.routePolicy.map({ $0 == RoutePolicy.locked.rawValue }) ?? true,
              snapshot.boundAddress == "127.0.0.1", let port = snapshot.boundPort, (1...65535).contains(port),
              config.proxy.listenPort == "0" || Int(config.proxy.listenPort) == port else {
            throw CaptureFailure("请先在 127.0.0.1 启动「\(entry.name)」并确认当前配置已生效。")
        }
        return LocalTunEntry(id: entry.localTunID, port: port)
    }

    @MainActor
    func resolve(in collection: EntryCollection, additionalTargets: Set<String> = []) throws -> [LocalTunEntry] {
        try validate()
        if !networks.isEmpty { try collection.checkExactIPUpstreams() }
        guard additionalTargets.allSatisfy({ $0 == "reject" || validTarget($0, in: collection, enabled: true) }) else {
            throw CaptureFailure("订阅引用的入口或策略组不可用，请检查映射。")
        }
        if mode == .direct { return [] }
        let targets = usesRules
            ? additionalTargets.union([defaultEntry] + rules.filter(\.enabled).map(\.entry))
            : Set([defaultEntry])
        let required = targets.filter(Self.isEntry)
        let usedGroups = groups.filter { $0.enabled && targets.contains($0.target) }
        guard targets.filter(RecommendedGroups.isTarget).isSubset(of: usedGroups.map(\.target)) else {
            throw CaptureFailure("推荐组没有可用成员。请先启动符合条件的代理入口。")
        }
        let entryIDs = required.union(usedGroups.flatMap(\.members))
        guard !entryIDs.isEmpty else { throw CaptureFailure("请在默认动作、规则或订阅中选择至少一个代理入口。") }
        var result: [LocalTunEntry] = []
        for id in entryIDs.sorted() {
            guard let entry = collection.entries.first(where: { $0.localTunID == id }) else {
                throw CaptureFailure("入口已移除或属于其他工作区，请重新选择。")
            }
            let model = entry.model
            // 只有确认已停止的组员可以暂时缺席。未知归属时不能使用磁盘上的旧端口。
            if !required.contains(id), model.snapshot.state == .absent, !model.busy,
               !model.loadFailed, !model.needsReload, model.record.pending == nil { continue }
            let listener = try Self.eligibleEntry(entry)
            guard !result.contains(where: { $0.port == listener.port }) else {
                throw CaptureFailure("有多个入口使用同一监听端口，请核对「\(entry.name)」。")
            }
            result.append(listener)
        }
        for group in usedGroups where !result.contains(where: { group.members.contains($0.id) }) {
            throw CaptureFailure("「\(group.name)」没有可用成员。请先启动组内的代理入口。")
        }
        return result
    }

    private static func file(_ store: ConfigStore) -> URL {
        store.directory.appending(path: "local-tun.json")
    }

    static func read(_ data: Data) throws -> Self {
        let settings = try JSONDecoder().decode(Self.self, from: data)
        try settings.validateStored()
        return settings
    }

    // 推荐组在启动前根据活动入口生成。导入只接受其引用，不得用自定义成员替换保留组。
    private func validateStored() throws {
        try validate()
        if groups.contains(where: { RecommendedGroups.isTarget($0.target) }) {
            throw CaptureFailure("策略组标识与内置推荐组重复。请先移除重名标识。")
        }
    }

    static func load(from store: ConfigStore) throws -> Self {
        do { return try read(Data(contentsOf: file(store))) }
        catch CocoaError.fileReadNoSuchFile { return Self() }
    }

    func encoded() throws -> Data {
        try validateStored()
        let encoder = JSONEncoder()
        encoder.outputFormatting = [.prettyPrinted, .sortedKeys, .withoutEscapingSlashes]
        return try encoder.encode(self)
    }

    func save(to store: ConfigStore, replacing original: Self? = nil) throws {
        let data = try encoded()
        try store.withLock {
            if let original, try Self.load(from: store) != original { throw ConfigStoreError.conflict }
            try data.write(to: Self.file(store), options: .atomic)
        }
    }
}
