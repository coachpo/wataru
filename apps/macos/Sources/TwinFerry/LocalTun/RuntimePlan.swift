import Darwin
import Foundation
import Network
import SystemConfiguration

/// 仅用于一次接管，不把系统解析器、接口编号或临时端口写入用户设置。
struct LocalTunUplink: Equatable, Sendable {
    let v4: UInt32?
    let v6: UInt32?
    let dns: [String]

    static func read() throws -> Self {
        guard let store = SCDynamicStoreCreate(nil, "TwinFerry.LocalTun" as CFString, nil, nil) else {
            throw CaptureFailure("无法核对当前网络。")
        }
        let prefix = "State:/Network/Global/"
        func values(_ name: String) -> [String: Any] {
            SCDynamicStoreCopyValue(store, (prefix + name) as CFString) as? [String: Any] ?? [:]
        }
        func index(_ family: String) -> UInt32? {
            guard let name = values(family)["PrimaryInterface"] as? String,
                  !name.hasPrefix("utun"), !name.hasPrefix("ppp"), !name.hasPrefix("lo") else { return nil }
            let number = if_nametoindex(name)
            return number != 0 ? number : nil
        }
        let servers = (values("DNS")["ServerAddresses"] as? [String] ?? []).filter {
            !$0.contains("%") && (IPv4Address($0) != nil || IPv6Address($0) != nil)
        }
        let value = LocalTunUplink(v4: index("IPv4"), v6: index("IPv6"), dns: servers)
        guard value.v4 != nil || value.v6 != nil else { throw CaptureFailure("没有可用的物理网络。") }
        return value
    }
}

struct LocalTunPrograms: Sendable {
    let node: URL
    let stack: URL
    let policy: URL
    let owner: URL

    init(_ runtime: RuntimeConfig) {
        node = URL(fileURLWithPath: runtime.nodePath)
        let helpers = node.deletingLastPathComponent()
        stack = helpers.appending(path: "local-tun-stack")
        owner = helpers.appending(path: "LocalTunOwner")
        policy = URL(fileURLWithPath: runtime.projectPath, isDirectory: true)
            .deletingLastPathComponent().appending(path: "networking/local-tun/policy.js")
    }

    var environment: [String: String] {
        var result = ["PATH": "/usr/bin:/bin", "LANG": "en_US.UTF-8"]
        #if arch(x86_64)
        result["NODE_OPTIONS"] = "--jitless"
        #endif
        return result
    }
}

/// 规则和入口清单只传递选路所需字段。身份、用户给线路取的名字和订阅地址不出控制台。
struct LocalTunConfig: Encodable, Sendable {
    struct Rule: Encodable {
        let id: String
        let type: LocalTunRuleKind
        let value: String
        let action: String
        let endpointID: String?

        init(_ rule: LocalTunRule) {
            id = rule.id
            type = rule.type
            value = rule.value
            action = rule.entry == "direct" || rule.entry == "reject" ? rule.entry : "proxy"
            endpointID = action == "proxy" ? rule.entry : nil
        }
    }

    struct Profile: Encodable {
        let mode = "proxy"
        let rules: [Rule]
    }

    struct Group: Encodable {
        let id: String
        let mode: LocalTunGroupMode
        let members: [String]
    }

    struct Worker: Encodable {
        let id: String
        let pid: Int32
        let openedAtMs: Int64
    }

    let entries: [LocalTunEntry]
    let workerProof: [Worker]?
    let protectForwarders: Bool
    let defaultEntry: String
    let fakeIP: Bool
    let domains: [String]
    let networks: [String]
    let exclude: [String]
    var profile: Profile
    let groups: [Group]
    let ownerHelper: String
    let subscriptionsPath: String?
    let requireSubscriptions: Bool
    let recommended: RecommendedRouting?
    let health: LocalTunHealthPolicy?
    let dns: LocalTunDNSSettings
    let activity = true
    var physical4: UInt32?
    var physical6: UInt32?
    var physicalDNS: [String] = []
    var activePath: String?
    var leasePath: String?
    var profilePath: String?
    var healthPath: String?
    var dnsControlPath: String?

    @MainActor
    init(_ settings: LocalTunSettings, in collection: EntryCollection, preview: Bool) throws {
        guard !collection.subscriptions.loadFailed else { throw CaptureFailure("请先修复无法载入的订阅。") }
        let plan = try collection.recommended.plan(for: settings, in: collection)
        let scope = plan.settings
        try scope.validate()
        let store = collection.primary.store
        health = try LocalTunHealthConfig.load(from: store).policy
        dns = try LocalTunDNSSettings.load(from: store)
        try dns.validate(domains: scope.domains, networks: scope.networks)
        recommended = plan.routing
        defaultEntry = scope.defaultEntry
        ownerHelper = LocalTunPrograms(store.runtime).owner.path
        subscriptionsPath = scope.usesRules ? SubscriptionStore.snapshotURL(store).path : nil
        requireSubscriptions = scope.usesRules && collection.subscriptions.sources.contains(where: \.enabled)
        let additional = scope.usesRules ? collection.subscriptions.activeTargets.union(plan.targets) : []
        profile = Profile(rules: scope.rules.filter(\.enabled).map(Rule.init))
        protectForwarders = !preview
        if preview {
            // 预览不拨号、也不依赖服务已安装。占位端口永不传给正在运行的栈。
            entries = collection.entries.filter { !$0.model.config.proxy.isFixed }.enumerated().map {
                LocalTunEntry(id: $0.element.localTunID, port: $0.offset + 1)
            }
            workerProof = nil
        } else {
            let required = try scope.resolve(in: collection, additionalTargets: additional)
            // 允许用户在接管期间明确添加指向另一就绪入口的本地覆盖。
            // 注册本身不发起拨号或增加策略组成员。
            let optional = (scope.usesRules ? collection.entries : []).compactMap { try? LocalTunSettings.eligibleEntry($0) }
                .filter { !required.contains($0) }
            guard Set((required + optional).map(\.port)).count == required.count + optional.count else {
                throw CaptureFailure("代理入口的实际监听端口冲突。")
            }
            entries = required + optional
            workerProof = try entries.map { item in
                guard let proxy = collection.entries.first(where: { $0.localTunID == item.id }),
                      let pid = proxy.model.snapshot.childPID, pid > 1,
                      let opened = proxy.model.snapshot.listeningSince.flatMap(ActivityFormat.timestamp) else {
                    throw CaptureFailure("无法核实监听进程及启动时间，请刷新入口状态。")
                }
                return Worker(id: item.id, pid: pid,
                              openedAtMs: Int64((opened.timeIntervalSince1970 * 1000).rounded()))
            }
        }
        let registered = Set(entries.map(\.id))
        groups = scope.groups.filter { $0.enabled && $0.members.contains(where: registered.contains) }
            .map { Group(id: $0.id, mode: $0.mode, members: $0.members) }
        fakeIP = scope.fakeIP
        domains = scope.domains.map { $0.lowercased() }
        networks = scope.networks
        exclude = try Self.exclusions(collection, domains: domains, networks: networks, preview: preview)
    }

    var allowedTargets: Set<String> {
        Set(entries.map(\.id)).union(groups.map { "group:" + $0.id })
    }

    @MainActor
    static func exclusions(_ collection: EntryCollection, domains: [String],
                           networks: [String], preview: Bool = false, running: Bool = false) throws -> [String] {
        var outside: Set<String> = ["127.0.0.1", "::1"]
        for entry in collection.entries {
            let model = entry.model
            if !preview {
                guard (running || !model.capture.busy), try model.capture.activeLease() == nil,
                      model.reservedConfiguration == nil, model.record.pending == nil,
                      running || (model.snapshot.state != .unknown && model.snapshot.state != .loading) else {
                    throw CaptureFailure("请先确认各入口状态并恢复原网络接管。")
                }
            }
            if model.snapshot.state == .absent { continue }
            let config = model.config
            if !preview && config.capture.mode != .manual {
                throw CaptureFailure("本地 TUN 不能与其他网络接管方式同时使用。")
            }
            for route in config.activeRoutes {
                if !networks.isEmpty && !preview {
                    guard route.transport == .tcp, !route.isExternal,
                          IPv4Address(route.dialHost) != nil || IPv6Address(route.dialHost) != nil,
                          !ProxyConfig(listenHost: route.dialHost).isLoopback else {
                        throw CaptureFailure("存在动态或外部转发线路。请只使用分域 Fake-IP，不添加目标 IP。")
                    }
                }
                if route.transport == .tcp { outside.insert(route.dialHost) }
                if route.transport == .cloudflare { outside.insert(route.cloudflareHost) }
            }
            outside.formUnion(model.snapshot.outside ?? [])
        }
        return try Set(outside.map { raw in
            let host = raw.lowercased().trimmingCharacters(in: CharacterSet(charactersIn: "."))
            if domains.contains(where: { host == $0 || host.hasSuffix("." + $0) }) {
                throw CaptureFailure("接管域名与外层线路的拨号或引导地址冲突。")
            }
            if let address = IPv4Address(host) {
                guard ![18, 19].contains(Int(address.rawValue[1])) || address.rawValue[0] != 198 else {
                    throw CaptureFailure("线路地址与 Fake-IP 保留范围冲突。")
                }
            } else if let address = IPv6Address(host),
                      address.rawValue.starts(with: [0xfd, 0x7a, 0x74, 0x77, 0x69, 0x6e, 0, 0]) {
                throw CaptureFailure("线路地址与 Fake-IP 保留范围冲突。")
            }
            return host
        }).sorted()
    }
}
