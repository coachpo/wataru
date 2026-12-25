import SwiftUI

struct LocalTunDecisionSummary {
    let path: String
    let detail: String
    let failed: Bool

    static func recommendedTitle(_ ruleID: String?) -> String {
        switch ruleID {
        case "recommended:ads": "内置推荐 · 广告拦截"
        case "recommended:stable": "内置推荐 · 稳定入口"
        case "recommended:development": "内置推荐 · 开发服务"
        case "recommended:media": "内置推荐 · Google / YouTube"
        case "recommended:apple-cn": "内置推荐 · Apple 中国大陆"
        default: "内置推荐"
        }
    }

    @MainActor
    init(_ decision: LocalTunDecision, settings: LocalTunSettings, collection: EntryCollection, preview: Bool) {
        // 订阅与本地规则各有自己的标识空间，不能拿订阅的行号查用户草稿。
        let rule = decision.sourceID == nil
            ? decision.ruleID.flatMap { id in settings.rules.firstIndex { $0.id == id } } : nil
        let target = rule.map { settings.rules[$0].entry } ?? (decision.reason == "default" ? settings.defaultEntry : nil)
        let group = target.flatMap { $0.hasPrefix("group:") ? settings.targetName($0, in: collection) : nil }
        var detail: [String] = []
        if let sourceID = decision.sourceID {
            if sourceID == "recommended" {
                detail.append(Self.recommendedTitle(decision.ruleID))
            } else if let source = collection.subscriptions.sources.first(where: { $0.id == sourceID }) {
                detail.append("订阅 · \(source.draft.name)")
                if let id = decision.ruleID, let line = Int(id), line > 0 { detail.append("第 \(line) 行") }
            } else {
                detail.append("未知订阅")
            }
        } else if let rule {
            let item = settings.rules[rule]
            detail.append("第 \(rule + 1) 条 · \(item.type.title) · \(item.value)")
        } else if decision.reason == "default" {
            detail.append("默认动作")
        }
        if let group { detail.append(group) }

        var path: String
        switch decision.action {
        case "direct": path = "直连"
        case "proxy":
            if preview, group != nil {
                // 不把空白历史下的首选候选项当作当前策略组的真实选择。
                path = "代理 · 由策略组选择入口"
            } else if let id = decision.entryID, id != "direct" {
                let selected = settings.targetName(id, in: collection)
                path = preview ? "代理候选 · \(selected)" : "代理 · \(selected)"
            } else {
                path = "代理 · 入口未知"
            }
        case "reject":
            switch decision.reason {
            case "outside" where preview: path = "不在接管范围"
            case "resolution_required" where preview: path = "需在运行时解析"
            default: path = "拒绝连接"
            }
        default: path = "未取得选路结果"
        }
        failed = decision.success == false || decision.action == "reject"
        if !preview, let success = decision.success {
            path += success ? " · 建连成功" : " · 建连失败"
            if let milliseconds = decision.latencyMs {
                detail.append("\(milliseconds.formatted(.number.precision(.fractionLength(0...1)))) ms")
            }
        } else if !preview, decision.action == "proxy" || decision.action == "direct" {
            path += " · 尚未确认"
        }
        if let explanation = Self.explanation(decision.reason) { detail.append(explanation) }
        self.path = path
        self.detail = detail.joined(separator: " · ")
    }

    private static func explanation(_ reason: String?) -> String? {
        switch reason {
        case "owner_unknown": "来源应用未知，无法判定应用规则。"
        case "source_unknown": "缺少来源端口，无法判定来源端口规则。"
        case "resolution_required": "此规则需要目标 IP，预览不会发起 DNS 查询。"
        case "subscription_invalid": "请检查订阅规则和策略映射。"
        case "no_entry": "所选入口或策略组没有可用成员。"
        case "outside": "请核对接管的域名后缀和目标 IP。"
        case "invalid": "请检查规则、域名和端口。"
        case "dns_failed": "直连目标解析失败。"
        case "stale_fake": "Fake-IP 映射不存在或已过期，请重新解析域名。"
        case "loop": "本机地址或外层路径受防回环保护。"
        case "unsupported": "此目标或协议不受支持。"
        default: nil
        }
    }
}
