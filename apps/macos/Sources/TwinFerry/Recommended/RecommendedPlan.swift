import Foundation

enum RecommendedStrategy: String, Codable, CaseIterable, Sendable {
    case auto, fallback, balance, stable, fixed

    var title: String {
        switch self {
        case .fallback: "顺序故障转移"
        case .auto: "自动选择"
        case .balance: "负载均衡"
        case .stable: "稳定出口"
        case .fixed: "固定入口"
        }
    }

    var mode: LocalTunGroupMode? {
        switch self {
        case .fallback: .fallback
        case .auto: .auto
        case .balance: .balance
        case .stable: .stable
        case .fixed: nil
        }
    }
}

struct RecommendedPreferences: Codable, Equatable, Sendable {
    var version: Int? = 1
    var enabled = false
    var strategy = RecommendedStrategy.auto
    var fixedEntry: String?
    var stableEntry: String?
    var fallbackOrder: [String]?
    var blockAds = false
    var autoUpdate = true
    var intervalHours = 24
    var enabledAt: Date?
    var lastAttempt: Date?
    var lastSuccess: Date?
    var lastIssue: String?

    var nextCheck: Date? {
        guard enabled, autoUpdate, let start = lastAttempt ?? enabledAt else { return nil }
        return start.addingTimeInterval(TimeInterval(intervalHours) * 3600)
    }

    func validate() throws {
        let order = fallbackOrder ?? []
        guard version == nil || version == 1, (1...168).contains(intervalHours),
              Set(order).count == order.count, order.allSatisfy(LocalTunSettings.isEntry),
              [fixedEntry, stableEntry].compactMap({ $0 }).allSatisfy(LocalTunSettings.isEntry),
              strategy != .fixed || fixedEntry != nil,
              !enabled || enabledAt != nil else { throw ConfigStoreError.invalid }
    }
}

/// 只在规则和订阅中保存对模板的引用。模板 ID 不跟随排序、翻译或运行中的入口改变。
enum RecommendedGroups {
    static func id(_ mode: LocalTunGroupMode) -> String {
        switch mode {
        case .auto: "5BE7C70C-B9AF-4EAD-8248-EFDDA0D5165F"
        case .fallback: "05875EB3-B91D-4D4F-8DCA-11BCEC429B4E"
        case .balance: "BA715D62-6F1B-44E5-8C7A-BCA8102EC14B"
        case .stable: "CB4961A7-7977-41A6-A7F4-D003D245F66F"
        }
    }

    static func target(_ mode: LocalTunGroupMode) -> String { "group:" + id(mode) }

    private static let names = Dictionary(uniqueKeysWithValues: LocalTunGroupMode.allCases.map {
        (target($0), "推荐 · " + $0.title)
    })
    static let targets = Set(names.keys)
    static func isTarget(_ target: String) -> Bool { targets.contains(target) }
    static func name(for target: String) -> String? { names[target] }
}

struct RecommendedRouting: Codable, Equatable, Sendable {
    let enabled: Bool
    let path: String
    let proxy: String
    let stable: String
    let blockAds: Bool
}

struct RecommendedPlan: Equatable, Sendable {
    var settings: LocalTunSettings
    var routing: RecommendedRouting?

    var targets: Set<String> {
        guard let routing else { return [] }
        return [routing.proxy, routing.stable]
    }

    /// 模板可供用户随时选用。仅在当前默认动作、规则、订阅或推荐实际引用它时参与主动探测。
    func healthSettings(additionalTargets: Set<String>) -> LocalTunSettings {
        if !settings.usesRules {
            var global = settings
            global.groups.removeAll { $0.target != settings.defaultEntry }
            return global
        }
        let referenced = targets.union(additionalTargets).union([settings.defaultEntry])
            .union(settings.rules.filter(\.enabled).map(\.entry))
        var result = settings
        result.groups.removeAll { RecommendedGroups.isTarget($0.target) && !referenced.contains($0.target) }
        return result
    }
}

/// 只引用当前工作区的稳定入口标识。临时组和默认动作不写入用户的规则、策略组或导出文件。
@MainActor
struct RecommendedEntries {
    private struct Member {
        let id: String
        let port: Int
        let transport: Transport

        var priority: Int {
            switch transport {
            case .uu: 0
            case .cloudflare: 1
            case .tcp: 2
            }
        }
    }

    private let members: [Member]
    var ids: [String] { members.map(\.id) }

    init(_ collection: EntryCollection) {
        members = collection.entries.compactMap { entry -> Member? in
            let model = entry.model
            guard !model.busy, let transport = model.record.current.selectedRoute?.transport else { return nil }
            // 与实际接管共用监听归属及锁线检查，不按线路名、外层拨号点或缓存的端口认定身份。
            guard let actual = try? LocalTunSettings.eligibleEntry(entry) else { return nil }
            return Member(id: actual.id, port: actual.port, transport: transport)
        }.sorted { $0.priority < $1.priority }
    }

    func groups(for preferences: RecommendedPreferences) -> [LocalTunGroup] {
        guard !members.isEmpty else { return [] }
        return LocalTunGroupMode.allCases.map { mode in
            let order: [String]
            switch mode {
            case .fallback:
                // 已停用或已删除入口不再绑定旧端口；新入口排在用户选择的成员之后。
                let preferred = preferences.fallbackOrder ?? []
                order = preferred.filter(ids.contains) + ids.filter { !preferred.contains($0) }
            case .stable:
                order = members.filter { $0.transport == .cloudflare }.map(\.id) +
                    members.filter { $0.transport != .cloudflare }.map(\.id)
            case .auto, .balance: order = ids
            }
            return LocalTunGroup(id: RecommendedGroups.id(mode), name: "推荐 · " + mode.title,
                                 mode: mode, members: order)
        }
    }

    func downloadPort(for preferences: RecommendedPreferences) throws -> Int {
        let preferred = preferences.strategy.mode.flatMap { mode in
            groups(for: preferences).first(where: { $0.mode == mode })?.members.first
        } ?? preferences.fixedEntry
        let selected = members.first { $0.id == preferred }
        guard let selected else { throw CaptureFailure("请先启动所选代理入口，再检查更新。") }
        return selected.port
    }

    func prepare(_ draft: LocalTunSettings, suggestedDomains: [String]) throws -> LocalTunSettings {
        guard !members.isEmpty else {
            throw CaptureFailure("请先启动手动代理入口，选择全局代理并锁定线路。")
        }
        var result = draft
        if result.defaultEntry.isEmpty { result.defaultEntry = RecommendedGroups.target(.auto) }
        if result.domains.isEmpty && result.networks.isEmpty {
            result.fakeIP = true
            result.domains = suggestedDomains
        }
        try result.validate()
        return result
    }

    func plan(for settings: LocalTunSettings, preferences: RecommendedPreferences,
              cache: URL) throws -> RecommendedPlan {
        guard !settings.groups.contains(where: { RecommendedGroups.isTarget($0.target) }) else {
            throw CaptureFailure("自定义组使用了内置组标识，请为自定义组选择独立标识。")
        }
        var effective = settings
        var names = Set(settings.groups.map { $0.name.trimmingCharacters(in: .whitespacesAndNewlines) })
        for var group in groups(for: preferences) {
            let base = group.name
            var number = 1
            while !names.insert(group.name).inserted {
                number += 1
                group.name = "\(base) (\(number))"
            }
            effective.groups.append(group)
        }
        if !settings.usesRules {
            effective.rules = []
            if settings.mode == .direct { effective.defaultEntry = "direct" }
            return RecommendedPlan(settings: effective)
        }
        guard preferences.enabled else { return RecommendedPlan(settings: effective) }
        guard !members.isEmpty else {
            throw CaptureFailure("推荐方案没有可用代理。请启动手动全局代理入口并锁定线路。")
        }

        let proxy: String
        if let mode = preferences.strategy.mode {
            proxy = RecommendedGroups.target(mode)
        } else {
            guard let fixed = preferences.fixedEntry, ids.contains(fixed) else {
                throw CaptureFailure("推荐方案的固定入口不可用。请先启动该入口或重新选择。")
            }
            proxy = fixed
        }

        // 明确固定的入口不可改投；未固定时稳定组只在原成员不可用时换线。
        if let stable = preferences.stableEntry, !ids.contains(stable) {
            throw CaptureFailure("AI 稳定入口不可用。请先启动该入口或重新选择。")
        }
        let stable = preferences.stableEntry ??
            (preferences.strategy == .fixed ? proxy : RecommendedGroups.target(.stable))
        effective.defaultEntry = proxy
        let routing = RecommendedRouting(enabled: true, path: cache.path, proxy: proxy, stable: stable,
                                         blockAds: preferences.blockAds)
        return RecommendedPlan(settings: effective, routing: routing)
    }
}
