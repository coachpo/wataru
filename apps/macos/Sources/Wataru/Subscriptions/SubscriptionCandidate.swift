import Foundation

/// 把下载确认和动作确认分开：展示新地址前不解析其主机，也不允许更新程序自行接受新映射。
struct SubscriptionCandidate: Sendable {
    private let draft: SubscriptionDraft
    private let document: ImportedRules
    private let old: SubscriptionVersion?
    private let sourceBytes: Int
    private var cache: SubscriptionCache
    private var approvals: [String: SubscriptionApproval] = [:]
    private var sets: [SubscriptionSnapshot.Provider]?
    private(set) var preview: SubscriptionPreview

    private init(draft: SubscriptionDraft, document: ImportedRules, old: SubscriptionVersion?,
                 sourceBytes: Int, validator: SubscriptionValidator?, providers: [SubscriptionProvider]) {
        self.draft = draft
        self.document = document
        self.old = old
        self.sourceBytes = sourceBytes
        self.cache = SubscriptionCache(document, validator: validator)
        let policies = draft.behavior == .config ? document.policies : ["payload"]
        let unchanged = old?.draft.url == draft.url && old?.draft.file == draft.file
        var mapping = unchanged ? (old?.source.mapping ?? [:]).filter { policies.contains($0.key) } : [:]
        if policies.contains("DIRECT") { mapping["DIRECT"] = "direct" }
        if policies.contains("REJECT") { mapping["REJECT"] = "reject" }
        preview = SubscriptionPreview(
            draft: draft, providers: providers, policies: policies, groups: document.groups, mapping: mapping,
            oldCount: old?.ruleCount ?? 0, newCount: 0, added: 0, removed: 0, orderChanged: false, ready: false
        )
    }

    static func prepare(_ draft: SubscriptionDraft, old: SubscriptionVersion?,
                        tools: SubscriptionTools) async throws -> Self {
        try draft.validate()
        let same = old?.draft.url == draft.url && old?.draft.file == draft.file
            && old?.draft.format == draft.format && old?.draft.behavior == draft.behavior
            && old?.draft.downloadEntry == draft.downloadEntry && old?.draft.approvedResolver == draft.approvedResolver
        let response: SubscriptionDownloadResponse
        if let file = draft.file {
            response = SubscriptionDownloadResponse(data: try SubscriptionTools.file(file))
        } else {
            response = try await tools.download(.init(url: draft.url, cache: same ? old?.cache?.root : nil))
        }
        let document: ImportedRules
        if let bytes = response.data {
            document = try tools.parse(bytes, draft.format, draft.behavior)
        } else if same, response.notModified == true, let old, let cache = old.cache, cache.root != nil {
            document = try cache.document(old)
        } else {
            throw SubscriptionFailure("订阅没有返回新内容且无可用缓存。")
        }
        // Swift 会把部分不同的 Unicode 序列视为同名，不可合并两个原本独立的映射。
        guard Set(document.policies).count == document.policies.count,
              Set(document.groups.map(\.name)).count == document.groups.count else {
            throw SubscriptionFailure("策略或组名称重复，请明确区分这些名称。")
        }
        let referenced = document.providers
        guard referenced.count <= 32, Set(referenced.map(\.name)).count == referenced.count,
              draft.behavior == .config || referenced.isEmpty else {
            throw SubscriptionFailure("每个来源最多引用 32 个不同的规则集，独立规则集不能引用其他来源。")
        }
        let providers = try referenced.map { item in
            if let address = item.url { try SubscriptionDraft.validateAddress(address) }
            let known = same && old?.approvals[item.name]?.matches(item) == true
            return SubscriptionProvider(name: item.name, format: item.format, behavior: item.behavior,
                                        url: item.url, requiresConfirmation: item.rules == nil && !known,
                                        inline: item.rules != nil)
        }
        let candidate = Self(draft: draft, document: document, old: old,
                             sourceBytes: response.data?.count ?? 0, validator: response.cache, providers: providers)
        if providers.contains(where: \.requiresConfirmation) { return candidate }
        return try await candidate.resolved(approved: [], files: [:], tools: tools)
    }

    func resolved(approved: Set<String>, files: [String: URL], tools: SubscriptionTools) async throws -> Self {
        let pending = preview.providers.filter(\.requiresConfirmation)
        let urls = pending.filter { $0.url != nil }
        guard !preview.ready, approved == Set(urls.map(\.name)),
              Set(files.keys) == Set(pending.filter { $0.url == nil }.map(\.name)) else {
            throw SubscriptionFailure("请逐项确认新地址或重新选择对应的本地规则集。")
        }
        var result = self
        var providers: [SubscriptionSnapshot.Provider] = []
        var count = document.rules.count
        var total = sourceBytes
        let deadline = ContinuousClock.now.advanced(by: .seconds(90))
        for (index, item) in document.providers.enumerated() {
            try Task.checkCancellation()
            guard ContinuousClock.now < deadline else { throw SubscriptionFailure("读取关联规则集超时。") }
            let rules: [SubscriptionRule]
            if let inline = item.rules {
                rules = inline
            } else {
                let approval: SubscriptionApproval
                if preview.providers[index].requiresConfirmation {
                    approval = SubscriptionApproval(format: item.format, behavior: item.behavior,
                                                    url: item.url, file: files[item.name])
                } else if let saved = old?.approvals[item.name] {
                    approval = saved
                } else {
                    throw SubscriptionFailure("规则集授权已变化，请重新确认。")
                }
                guard approval.matches(item) else { throw SubscriptionFailure("规则集地址或格式已变化。") }
                do {
                    let reusable = !preview.providers[index].requiresConfirmation
                    let validator = reusable ? old?.cache?.nested[item.name] : nil
                    let response: SubscriptionDownloadResponse
                    if let file = approval.file {
                        response = SubscriptionDownloadResponse(data: try SubscriptionTools.file(file))
                    } else if let url = approval.url {
                        response = try await tools.download(.init(url: url, cache: validator))
                    } else {
                        throw SubscriptionFailure("缺少规则集来源。")
                    }
                    if let bytes = response.data {
                        total += bytes.count
                        guard total <= 32 * 1024 * 1024 else { throw SubscriptionFailure("来源及其规则集合计超过 32 MiB。") }
                        let data = try tools.parse(bytes, item.format, item.behavior)
                        guard data.providers.isEmpty else { throw SubscriptionFailure("不支持递归规则集。") }
                        rules = data.rules
                    } else if response.notModified == true, validator != nil,
                              let cached = old?.source.providers.first(where: { $0.name == item.name }) {
                        rules = cached.rules
                    } else {
                        throw SubscriptionFailure("没有返回新内容且无可用缓存。")
                    }
                    result.cache.nested[item.name] = response.cache?.usable
                } catch {
                    throw SubscriptionFailure("第 \(index + 1) 个规则集：\(SubscriptionFailure.describe(error))")
                }
                result.approvals[item.name] = approval
            }
            count += rules.count
            guard count <= 100_000 else { throw SubscriptionFailure("单一来源及其规则集最多包含 100000 条规则。") }
            providers.append(.init(name: item.name, behavior: item.behavior, rules: rules))
        }
        if draft.behavior != .config {
            providers = [.init(name: "payload", behavior: draft.behavior, rules: document.rules)]
        }
        result.sets = providers
        let delta = result.diff(providers)
        let items = preview.providers.map {
            SubscriptionProvider(name: $0.name, format: $0.format, behavior: $0.behavior,
                                 url: $0.url, requiresConfirmation: false, inline: $0.inline)
        }
        result.preview = SubscriptionPreview(
            draft: draft, providers: items, policies: preview.policies, groups: preview.groups,
            mapping: preview.mapping, oldCount: preview.oldCount, newCount: count,
            added: delta.added, removed: delta.removed, orderChanged: delta.orderChanged, ready: true
        )
        return result
    }

    func version(mapping: [String: String], at date: Date) throws -> SubscriptionVersion {
        guard let sets, Set(mapping.keys) == Set(preview.policies), !mapping.values.contains(""),
              mapping["DIRECT"].map({ $0 == "direct" }) != false,
              mapping["REJECT"].map({ $0 == "reject" }) != false else {
            throw SubscriptionFailure("请确认所有本地动作；DIRECT 和 REJECT 不能改写。")
        }
        let rules = draft.behavior == .config ? document.rules : [
            SubscriptionRule(type: "RULE-SET", value: "payload", policy: "payload",
                             noResolve: draft.noResolve, line: 1)
        ]
        let source = SubscriptionSnapshot.Source(id: draft.id, allowResolve: draft.allowResolve,
                                                 rules: rules, providers: sets, mapping: mapping)
        var summary = "新增 \(preview.added) 条，移除 \(preview.removed) 条"
        if preview.orderChanged { summary += "，命中顺序变化" }
        if let old, old.source.mapping != mapping { summary += "，动作映射变化" }
        return SubscriptionVersion(draft: draft, approvals: approvals, source: source, updatedAt: date,
                                   cache: cache, changeSummary: summary)
    }

    /// 行号变化不算删除重加；重复规则按次数统计，顺序仍按原序列比较。
    private struct Key: Hashable {
        let provider: String?
        let behavior: SubscriptionBehavior
        let type: String
        let value: String
        let policy: String?
        let noResolve: Bool
    }

    private func diff(_ providers: [SubscriptionSnapshot.Provider]) -> (added: Int, removed: Int, orderChanged: Bool) {
        func keys(_ rules: [SubscriptionRule], _ sets: [SubscriptionSnapshot.Provider]) -> [Key] {
            func key(_ rule: SubscriptionRule, _ provider: SubscriptionSnapshot.Provider?) -> Key {
                Key(provider: provider?.name, behavior: provider?.behavior ?? .config,
                    type: rule.type, value: rule.value, policy: rule.policy, noResolve: rule.noResolve)
            }
            return rules.map { key($0, nil) } + sets.flatMap { item in item.rules.map { key($0, item) } }
        }
        let before = old.map { keys($0.draft.behavior == .config ? $0.source.rules : [], $0.source.providers) } ?? []
        let after = keys(draft.behavior == .config ? document.rules : [], providers)
        var frequencies: [Key: Int] = [:]
        for k in before { frequencies[k, default: 0] += 1 }
        var added = 0
        for k in after {
            if let count = frequencies[k], count > 0 { frequencies[k] = count - 1 }
            else { added += 1 }
        }
        let removed = before.count + added - after.count
        return (added, removed, added == 0 && removed == 0 && before != after)
    }
}
