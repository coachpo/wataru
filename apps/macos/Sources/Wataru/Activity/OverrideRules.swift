import Foundation

/// 一次预览固定目标入口和写入基线。确认时仍按该基线核对，不能改写后来切换的工作区。
@MainActor
struct CenterOverrideReview {
    private enum Change {
        case local(LocalTunSettings, LocalTunSettings)
        case draft(ProxyEntry, Configuration, PolicyRule)
    }

    private let change: Change
    private let workspace: URL
    let before: String?
    let after: String
    let warnings: [String]
    let matchesSample: Bool

    static func local(_ rule: LocalTunRule, original: LocalTunSettings, seed: CenterOverrideSeed,
                      host: String, port: Int, in collection: EntryCollection) async throws -> Self {
        guard seed.isLocalTun, original.validTarget(rule.entry, in: collection, enabled: true) else {
            throw CaptureFailure("请选择可用的目标。")
        }
        let workspace = collection.primary.store.directory
        var next = original
        next.insertOrReplace(rule)
        try next.validate()

        func preview(_ settings: LocalTunSettings) async throws -> (LocalTunDecision, String) {
            let item = try await collection.localTun.preview(settings, in: collection, host: host, port: port,
                                                             process: seed.process, bundle: seed.bundle,
                                                             sourcePort: seed.sourcePort)
            let summary = LocalTunDecisionSummary(item, settings: settings, collection: collection, preview: true)
            return (item, [summary.path, summary.detail].filter { !$0.isEmpty }.joined(separator: " · "))
        }

        let (previous, before) = try await preview(original)
        let (candidate, after) = try await preview(next)
        guard candidate.reason != "invalid", candidate.reason != "no_entry" else {
            throw CaptureFailure("请检查匹配值、入口和策略组。")
        }
        let hit = candidate.sourceID == nil && candidate.ruleID == rule.id
        var warnings: [String] = []
        if let index = original.rules.firstIndex(where: { $0.enabled && $0.type == rule.type && $0.value == rule.value }) {
            warnings.append("首行新规则会覆盖原第 \(index + 1) 条的相同条件，原规则仍保留。")
        } else if hit && previous.ruleID != nil {
            warnings.append("该示例将优先采用新规则，不修改原命中项或订阅。")
        }
        if candidate.reason == "outside" {
            warnings.append("示例不在本地 TUN 接管范围。保存规则不会扩大范围。")
        } else if !hit {
            warnings.append("未确认新规则会命中此示例。请核对匹配条件和接管范围。")
        }
        return Self(change: .local(original, next), workspace: workspace, before: before,
                    after: after, warnings: warnings, matchesSample: hit)
    }

    static func entry(_ rule: PolicyRule, seed: CenterOverrideSeed, in collection: EntryCollection) async throws -> Self {
        guard !seed.isLocalTun, let entry = collection.entries.first(where: { $0.localTunID == seed.entryID }),
              !entry.model.config.proxy.isFixed, entry.model.config.capture.mode != .tun else {
            throw CaptureFailure("该入口不能使用普通分流规则，请核对入口和接管方式。")
        }
        let workspace = collection.primary.store.directory
        let config = entry.model.config
        var next = config
        next.policy.insertOrReplace(rule)
        let preview = if let host = seed.host {
            try await entry.model.preview(next, host: host, app: seed.signingID)
        } else {
            try await entry.model.preview(next.policy)
        }
        let result = preview.decision
        let after = result.map { "\($0.action.title) · \($0.reason)" }
            ?? "\(rule.type.title) · \(rule.value) → \(rule.action.title)"
        return Self(change: .draft(entry, config, rule), workspace: workspace, before: nil,
                    after: after, warnings: preview.conflicts, matchesSample: result?.ruleID == rule.id)
    }

    func confirm(in collection: EntryCollection) async throws {
        guard collection.primary.store.directory == workspace else { throw ConfigStoreError.conflict }
        switch change {
        case let .local(original, next):
            try await collection.localTun.applyRules(next, replacing: original, in: collection)
            collection.selected.model.notify("已保存本地 TUN 规则")
        case let .draft(entry, original, rule):
            let model = entry.model
            guard collection.entries.contains(where: { $0.model === model }), original == model.config else {
                throw ConfigStoreError.conflict
            }
            guard collection.canSwitch, !collection.selected.model.dirty, !model.dirty, !model.showWizard,
                  model.canEdit, model.canEditDraft, model.canNavigate, model.policySeed == nil else {
                throw CaptureFailure("请先完成入口上的编辑或待确认操作。")
            }
            collection.select(entry)
            guard collection.selected.model === model else { throw ConfigStoreError.conflict }
            // 普通入口仍走原有草稿和冲突检查，不能在连接中心直接改动正在使用的规则。
            model.navigate(.policy) { model.policySeed = rule }
        }
    }
}
