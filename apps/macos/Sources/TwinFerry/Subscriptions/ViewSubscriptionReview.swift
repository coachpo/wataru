import SwiftUI

struct SubscriptionReview {
    var approved: Set<String> = []
    var files: [String: URL] = [:]
    var mapping: [String: String] = [:]

    init() {}

    init(_ preview: SubscriptionPreview) {
        for policy in preview.policies {
            mapping[policy] = Self.fixed(policy) ?? preview.mapping[policy]
        }
    }

    static func fixed(_ policy: String) -> String? {
        switch policy {
        case "DIRECT": "direct"
        case "REJECT": "reject"
        default: nil
        }
    }

    func approvedAll(_ providers: [SubscriptionProvider]) -> Bool {
        let pending = providers.filter(\.requiresConfirmation)
        return approved == Set(pending.filter { $0.url != nil }.map(\.name))
            && Set(files.keys) == Set(pending.filter { $0.url == nil }.map(\.name))
            && files.values.allSatisfy(\.isFileURL)
    }

    @MainActor
    func valid(_ policy: String, in collection: EntryCollection, settings: LocalTunSettings) -> Bool {
        guard let target = mapping[policy] else { return false }
        if let fixed = Self.fixed(policy) { return target == fixed }
        if target == "direct" || target == "reject" { return true }
        if RecommendedGroups.isTarget(target) {
            return collection.recommended.groups(in: collection).contains { $0.target == target }
        }
        if let group = settings.groups.first(where: { $0.target == target }) {
            return group.enabled && group.members.allSatisfy { member in
                collection.entries.contains { $0.localTunID == member && !$0.model.config.proxy.isFixed }
            }
        }
        return collection.entries.contains { $0.localTunID == target && !$0.model.config.proxy.isFixed }
    }
}

struct SubscriptionProviderList: View {
    let providers: [SubscriptionProvider]
    @Binding var review: SubscriptionReview
    let choose: (String) -> Void

    var body: some View {
        VStack(alignment: .leading, spacing: 10) {
            FormCaption("关联的规则集")
            if providers.contains(where: \.requiresConfirmation) {
                FieldNote("请逐项确认下载站点或选择文件。未确认前不会读取新地址，也不会访问配置指定的本机路径。")
            }
            GroupCard {
                ForEach(Array(providers.enumerated()), id: \.element.name) { index, item in
                    if index > 0 { Divider() }
                    HStack(spacing: 16) {
                        VStack(alignment: .leading, spacing: 4) {
                            Text(verbatim: item.name).fontWeight(.medium)
                            Text("\(item.format.label) · \(item.behavior.label)")
                                .font(.caption).foregroundStyle(Palette.secondary)
                            if let url = item.url {
                                Text(SubscriptionInput.host(url) ?? "不支持的地址")
                                    .font(.callout).textSelection(.enabled)
                            } else if let file = review.files[item.name] {
                                Text(file.lastPathComponent).font(.callout)
                                    .lineLimit(1).truncationMode(.middle)
                            }
                        }
                        .frame(maxWidth: .infinity, alignment: .leading)
                        if !item.requiresConfirmation {
                            Text(item.inline ? "内嵌规则" : "已确认").foregroundStyle(Palette.secondary)
                        } else if let url = item.url {
                            Toggle("允许下载", isOn: Binding(
                                get: { review.approved.contains(item.name) },
                                set: { allowed in
                                    if allowed { review.approved.insert(item.name) }
                                    else { review.approved.remove(item.name) }
                                }
                            ))
                            .disabled(SubscriptionInput.host(url) == nil)
                            .accessibilityLabel("允许下载 \(item.name)")
                        } else {
                            Button("选择文件…") { choose(item.name) }
                                .accessibilityLabel("为 \(item.name) 选择文件")
                        }
                    }
                    .padding(12)
                }
            }
        }
    }
}

struct SubscriptionMappingList: View {
    let preview: SubscriptionPreview
    @Binding var review: SubscriptionReview
    let settings: LocalTunSettings
    let collection: EntryCollection

    var body: some View {
        VStack(alignment: .leading, spacing: 10) {
            FormCaption("确认本地动作")
            FieldNote("请将来源策略绑定到本地动作。不会导入节点、替换组成员或扩大接管范围。DIRECT 和 REJECT 沿用原义。")
            LazyVStack(spacing: 8) {
                ForEach(preview.policies, id: \.self) { policy in
                    assignment(policy)
                        .padding(12)
                        .background(Palette.group, in: .rect(cornerRadius: 10))
                }
            }
        }
    }

    private func assignment(_ policy: String) -> some View {
        let presets = collection.recommended.groups(in: collection)
        let group = preview.groups.first { $0.name == policy }
        let target = review.mapping[policy] ?? ""
        let stale = !target.isEmpty && !review.valid(policy, in: collection, settings: settings)
        let title = preview.draft.behavior == .config ? policy : "整套规则"
        return HStack(spacing: 16) {
            VStack(alignment: .leading, spacing: 4) {
                Text(verbatim: title).fontWeight(.medium)
                if let group {
                    Text("来源策略组 · \(group.type)").font(.caption).foregroundStyle(Palette.secondary)
                }
                if stale {
                    Text("原动作不可用，请重新选择。").font(.caption).foregroundStyle(Palette.failure)
                }
            }
            .frame(maxWidth: .infinity, alignment: .leading)
            if let fixed = SubscriptionReview.fixed(policy) {
                Text(fixed == "direct" ? "直连" : "拒绝连接")
            } else {
                Picker("映射 \(title)", selection: Binding(
                    get: { review.mapping[policy] ?? "" },
                    set: { review.mapping[policy] = $0 }
                )) {
                    Text("请选择").tag("")
                    if stale {
                        Text(RecommendedGroups.name(for: target).map { "\($0)（无可用成员）" } ?? "原动作不可用")
                            .tag(target).disabled(true)
                    }
                    Section("代理入口") {
                        ForEach(collection.entries.filter { !$0.model.config.proxy.isFixed }) { entry in
                            Text(entry.name).tag(entry.localTunID)
                        }
                    }
                    if !presets.isEmpty {
                        Section("内置策略组") {
                            ForEach(presets) { item in Text(item.name).tag(item.target) }
                        }
                    }
                    Section("策略组") {
                        ForEach(settings.groups.filter { $0.enabled && (!stale || $0.target != target) }) { item in
                            Text("\(item.name) · \(item.mode.title)").tag(item.target)
                        }
                    }
                    Divider()
                    Text("直连").tag("direct")
                    Text("拒绝连接").tag("reject")
                }
                .labelsHidden()
                .frame(width: 252)
            }
        }
    }
}
