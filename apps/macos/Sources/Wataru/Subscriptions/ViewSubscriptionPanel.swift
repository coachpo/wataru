import SwiftUI

struct SubscriptionPanel: View {
    private struct Editor: Identifiable {
        let draft: SubscriptionDraft
        var checkNow = false
        var id: String { draft.id }
    }

    private enum Confirmation: Identifiable {
        case remove(SubscriptionSource)
        case rollback(SubscriptionSource)
        case updateAll

        var id: String {
            switch self {
            case .remove(let source): "remove:" + source.id
            case .rollback(let source): "rollback:" + source.id
            case .updateAll: "updateAll"
            }
        }
    }

    let collection: EntryCollection
    let settings: LocalTunSettings
    @State private var editor: Editor?
    @State private var confirmation: Confirmation?

    private var store: SubscriptionStore { collection.subscriptions }

    var body: some View {
        VStack(alignment: .leading, spacing: 12) {
            HStack {
                FormCaption("规则来源")
                if !store.sources.isEmpty {
                    Text("\(store.sources.filter(\.enabled).count) / \(store.sources.count) 已启用")
                        .font(.caption).foregroundStyle(Palette.secondary)
                }
                Spacer()
                if store.busy { ProgressView().controlSize(.small) }
                Button("全部更新…", systemImage: "arrow.clockwise") { confirmation = .updateAll }
                    .disabled(!store.sources.contains(where: \.enabled))
                Button("添加规则源…", systemImage: "plus") {
                    editor = Editor(draft: SubscriptionDraft())
                }
                .disabled(store.loadFailed || collection.workspaceIssue != nil)
            }
            FieldNote("仅作用于本地 TUN 已接管的连接。本地规则优先，再按下列顺序匹配，最后使用已启用的推荐方案或默认动作。订阅不添加代理节点。")
            if let summary = store.lastBatchSummary { Text(summary).font(.callout) }
            if let issue = store.issue, !store.sources.contains(where: { $0.error == issue }) {
                FieldNote(issue, warning: true)
            }
            if store.loadFailed {
                Button("重新载入订阅") { store.activate(collection.primary.store) }
                    .disabled(collection.localTun.ownsCapture || collection.workspaceIssue != nil)
            } else if store.sources.isEmpty {
                GroupCard {
                    ContentUnavailableView("尚未添加规则源", systemImage: "list.bullet.rectangle",
                        description: Text("从文件或 HTTPS 地址导入 Clash / Mihomo 规则，预览后绑定本地入口或策略组。"))
                        .padding(12)
                }
            } else {
                GroupCard {
                    ForEach(Array(store.sources.enumerated()), id: \.element.id) { index, source in
                        if index != 0 { Divider() }
                        row(source, at: index)
                    }
                }
            }
        }
        .disabled(store.busy || collection.localTun.busy)
        .sheet(item: $editor) { editor in
            SubscriptionEditor(original: editor.draft, checkNow: editor.checkNow,
                               settings: settings, collection: collection) { self.editor = nil }
                .environment(store)
        }
        .alert(item: $confirmation, content: dialog)
    }

    private func row(_ source: SubscriptionSource, at index: Int) -> some View {
        let name = source.draft.name
        return VStack(alignment: .leading, spacing: 6) {
            HStack(spacing: 10) {
                Text(String(index + 1)).monospacedDigit().foregroundStyle(Palette.secondary)
                Toggle("启用 \(name)", isOn: Binding(
                    get: { source.enabled },
                    set: { enabled in Task { await store.setEnabled(source.id, enabled) } }
                ))
                .labelsHidden()
                .toggleStyle(.switch)
                VStack(alignment: .leading, spacing: 4) {
                    Text(name).fontWeight(.medium).foregroundStyle(source.enabled ? Palette.text : Palette.secondary)
                    Text("\(source.ruleCount) 条 · \(source.draft.format.label) · \(source.draft.behavior.label)")
                        .foregroundStyle(Palette.secondary)
                }
                .lineLimit(1)
                .truncationMode(.middle)
                .frame(maxWidth: .infinity, alignment: .leading)
                HStack(spacing: 6) {
                    Button("上移 \(name)", systemImage: "chevron.up") {
                        Task { await store.move(source.id, by: -1) }
                    }
                    .disabled(index == 0)
                    Button("下移 \(name)", systemImage: "chevron.down") {
                        Task { await store.move(source.id, by: 1) }
                    }
                    .disabled(index + 1 == store.sources.count)
                }
                .labelStyle(.iconOnly)
                Button("检查更新…") { editor = Editor(draft: source.draft, checkNow: true) }
                    .accessibilityLabel("检查 \(name) 的更新")
                Menu {
                    Button("编辑来源与映射…") { editor = Editor(draft: source.draft) }
                    Menu("更新频率") {
                        Picker("更新频率", selection: Binding(
                            get: { source.draft.intervalMinutes },
                            set: { minutes in Task { await store.setInterval(source.id, minutes: minutes) } }
                        )) {
                            ForEach(source.intervals, id: \.self) { interval in
                                Text(interval == 0 ? "仅手动" : "每 \(interval) 分钟").tag(interval)
                            }
                        }
                        .labelsHidden()
                        .pickerStyle(.inline)
                    }
                    Button("切回上一版…") { confirmation = .rollback(source) }
                        .disabled(!source.canRollback)
                    Divider()
                    Button("移除规则源…", role: .destructive) { confirmation = .remove(source) }
                } label: {
                    Image(systemName: "ellipsis.circle")
                }
                .menuIndicator(.hidden)
                .fixedSize()
                .accessibilityLabel("管理 \(name)")
            }
            HStack(alignment: .top) {
                VStack(alignment: .leading, spacing: 3) {
                    Text(source.origin(in: collection)).lineLimit(1).truncationMode(.middle)
                    Text(source.updateSummary)
                    if let change = source.changeSummary { Text(change) }
                }
                .font(.caption)
                .foregroundStyle(Palette.secondary)
                Spacer()
                if !source.mapping.isEmpty {
                    Menu("已保存的映射") {
                        ForEach(source.mapping.keys.sorted(), id: \.self) { policy in
                            let target = source.mapping[policy] ?? ""
                            let name = target == "reject" ? "拒绝连接" : settings.targetName(target, in: collection)
                            Text(verbatim: "\(policy) → \(name)")
                        }
                    }
                    .fixedSize()
                    .controlSize(.small)
                }
            }
            if let error = source.error { FieldNote(error, warning: true) }
        }
        .padding(12)
    }

    private func dialog(_ choice: Confirmation) -> Alert {
        switch choice {
        case .updateAll:
            return Alert(title: Text("更新全部已启用的规则源？"),
                         message: Text("按已确认的下载路径和策略映射逐项更新。失败或需要新授权的来源保留原版，可单独检查。"),
                         primaryButton: .default(Text("全部更新")) { Task { await store.refreshAll() } },
                         secondaryButton: .cancel())
        case .remove(let source):
            return Alert(title: Text("移除「\(source.draft.name)」？"),
                         message: Text("移除该来源的订阅与规则。不删除原文件或本地策略。"),
                         primaryButton: .destructive(Text("移除")) { Task { await store.remove(source.id) } },
                         secondaryButton: .cancel())
        case .rollback(let source):
            return Alert(title: Text("将「\(source.draft.name)」切回上一版？"),
                         message: Text("只影响后续匹配。如需保留该版本，切回后请将「更新频率」设为「仅手动」。"),
                         primaryButton: .default(Text("切回上一版")) { Task { await store.rollback(source.id) } },
                         secondaryButton: .cancel())
        }
    }
}

private extension SubscriptionSource {
    var intervals: [Int] {
        Set([0, 15, 60, 360, 1440, 10080, draft.intervalMinutes]).sorted()
    }

    var updateSummary: String {
        let interval = draft.intervalMinutes == 0 ? "手动更新"
            : draft.intervalMinutes == 1440 ? "每 24 小时" : "每 \(draft.intervalMinutes) 分钟"
        let time = updatedAt.formatted(date: .abbreviated, time: .shortened)
        var summary = "\(interval) · 上次更新 \(time)"
        if enabled, let nextAttempt {
            summary += " · 下次检查 \(nextAttempt.formatted(date: .abbreviated, time: .shortened))"
        }
        return summary
    }

    @MainActor
    func origin(in collection: EntryCollection) -> String {
        let label = draft.file.map { "本地文件 · " + $0.lastPathComponent }
            ?? SubscriptionInput.host(draft.url) ?? "来源地址不可用"
        if let id = draft.downloadEntry {
            let name = collection.entries.first(where: { $0.localTunID == id })?.name ?? "原入口已失效"
            return "\(label) · 下载入口：\(name)"
        }
        return draft.file == nil ? "\(label) · 直接下载" : label
    }
}

extension SubscriptionFormat {
    var label: String { rawValue.uppercased() }
}

extension SubscriptionBehavior {
    var label: String {
        switch self {
        case .config: "完整配置"
        case .classical: "混合规则"
        case .domain: "域名"
        case .ipcidr: "IP 网段"
        }
    }
}
