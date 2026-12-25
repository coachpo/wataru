import SwiftUI

extension LocalTunSettings {
    mutating func insertOrReplace(_ rule: LocalTunRule) {
        if let index = rules.firstIndex(where: { $0.id == rule.id }) {
            rules[index] = rule
        } else {
            rules.insert(rule, at: 0)
        }
    }
}

struct LocalTunRuleFilter {
    enum Scope: String, CaseIterable {
        case all = "全部", enabled = "已启用", disabled = "已停用", covered = "相同条件"
    }

    struct Row: Identifiable {
        let rank: Int
        let rule: LocalTunRule
        let target: String
        let conflict: String?
        var id: String { rule.id }
    }

    private struct Key: Hashable {
        let kind: LocalTunRuleKind
        let bytes: Data
    }

    var search = ""
    var scope = Scope.all
    var active: Bool { scope != .all || !search.isEmpty }

    /// 搜索只影响可见行。重复检测和优先级均以完整草稿为准，不在 Swift 中模拟分流。
    func rows(_ rules: [LocalTunRule], label: (String) -> String) -> [Row] {
        var seen: [Key: Int] = [:]
        var result: [Row] = []
        for (index, rule) in rules.enumerated() {
            var conflict: String?
            if rule.enabled {
                let key = Key(kind: rule.type, bytes: Data(rule.value.utf8))
                if let first = seen[key] {
                    let cause = rules[first].entry == rule.entry ? "条件重复" : "动作冲突"
                    conflict = "\(cause)，已被第 \(first + 1) 条覆盖"
                } else {
                    seen[key] = index
                }
            }
            switch scope {
            case .enabled where !rule.enabled, .disabled where rule.enabled, .covered where conflict == nil:
                continue
            default: break
            }
            let target = label(rule.entry)
            if !search.isEmpty && ![rule.value, rule.type.title, target].contains(where: {
                $0.localizedCaseInsensitiveContains(search)
            }) { continue }
            result.append(Row(rank: index + 1, rule: rule, target: target, conflict: conflict))
        }
        return result
    }
}

struct LocalTunRulesSection: View {
    @Binding var settings: LocalTunSettings
    let collection: EntryCollection
    var saved: LocalTunSettings?
    @State private var filter = LocalTunRuleFilter()
    @State private var editing: LocalTunRule?
    @State private var deleting: LocalTunRule?
    @State private var preview = false

    private var runtime: LocalTunRuntime { collection.localTun }
    private var locked: Bool { runtime.busy }

    var body: some View {
        let rows = filter.rows(settings.rules) { settings.targetName($0, in: collection) }
        VStack(alignment: .leading, spacing: 12) {
            HStack(spacing: 10) {
                FormCaption("分流规则")
                Text("\(settings.rules.count(where: \.enabled)) / \(settings.rules.count) 已启用")
                    .font(.callout)
                    .foregroundStyle(Palette.secondary)
                Spacer()
                Button("规则预览", systemImage: "magnifyingglass") { preview = true }
                    .disabled(runtime.busy)
                Button("添加规则", systemImage: "plus") {
                    editing = LocalTunRule(entry: settings.defaultEntry)
                }
                .disabled(locked)
            }
            if runtime.isRunning {
                LocalTunRecentDecisions(settings: saved ?? settings, collection: collection)
                FieldNote("保存后仅新连接使用新规则；最近命中显示已生效的规则。")
            }
            FieldNote("只处理接管范围内的连接。先按顺序匹配已启用的本地规则，再看订阅、内置推荐和默认动作。")
            if !settings.rules.isEmpty || filter.active {
                HStack {
                    TextField("搜索匹配值、类型或动作", text: $filter.search)
                        .textFieldStyle(.roundedBorder)
                    Picker("筛选规则", selection: $filter.scope) {
                        ForEach(LocalTunRuleFilter.Scope.allCases, id: \.self) { Text($0.rawValue).tag($0) }
                    }
                    .labelsHidden()
                    .frame(width: 124)
                    if filter.active { Button("清除筛选") { filter = LocalTunRuleFilter() } }
                }
            }
            if rows.isEmpty && filter.active {
                Text("没有匹配的规则。").foregroundStyle(Palette.secondary)
            } else if !rows.isEmpty {
                GroupCard {
                    LazyVStack(spacing: 0) {
                        ForEach(rows) { item in
                            if item.id != rows.first?.id { Divider() }
                            row(item)
                        }
                    }
                }
                .disabled(locked)
            }
        }
        .sheet(item: $editing) { rule in
            LocalTunRuleEditor(rule: rule, settings: settings, collection: collection) { edited in
                if let edited {
                    settings.insertOrReplace(edited)
                    filter = LocalTunRuleFilter()
                }
                editing = nil
            }
        }
        .sheet(isPresented: $preview) {
            LocalTunRulePreview(settings: settings, collection: collection) { preview = false }
        }
        .confirmationDialog("从草稿删除这条规则？", isPresented: Binding(
            get: { deleting != nil }, set: { if !$0 { deleting = nil } }
        ), titleVisibility: .visible, presenting: deleting) { rule in
            Button("删除规则", role: .destructive) {
                if !locked { settings.rules.removeAll { $0.id == rule.id } }
            }
            Button("取消", role: .cancel) {}
        } message: { rule in
            Text("\(rule.type.title) · \(rule.value) → \(settings.targetName(rule.entry, in: collection))")
        }
    }

    private func row(_ item: LocalTunRuleFilter.Row) -> some View {
        let (rule, rank, target) = (item.rule, item.rank, item.target)
        let valid = settings.validTarget(rule.entry, in: collection, enabled: rule.enabled)
        return HStack(spacing: 10) {
            Text(String(rank))
                .monospacedDigit()
                .frame(minWidth: 18)
                .foregroundStyle(Palette.secondary)
            Toggle("启用 \(rule.value)", isOn: Binding(
                get: { rule.enabled },
                set: { enabled in
                    guard let index = settings.rules.firstIndex(where: { $0.id == rule.id }) else { return }
                    settings.rules[index].enabled = enabled
                }
            ))
            .labelsHidden()
            .toggleStyle(.switch)
            .controlSize(.small)
            VStack(alignment: .leading, spacing: 3) {
                Text(rule.value)
                    .font(.body.weight(.medium))
                    .foregroundStyle(rule.enabled ? Palette.text : Palette.secondary)
                Text("\(rule.type.title) → \(target)")
                    .font(.callout)
                    .foregroundStyle(valid ? Palette.secondary : Palette.failure)
                if let message = item.conflict {
                    Text(message).font(.caption).foregroundStyle(Palette.warning)
                }
            }
            .lineLimit(1)
            .truncationMode(.middle)
            .frame(maxWidth: .infinity, alignment: .leading)
            .help("\(rule.type.title) · \(rule.value) → \(target)")
            LocalTunReorder(name: rule.value, index: rank - 1, items: $settings.rules)
                .disabled(filter.active)
                .help(filter.active ? "清除筛选后调整优先级" : "调整优先级")
            Button("编辑", systemImage: "pencil") { editing = rule }
                .accessibilityLabel("编辑 \(rule.value)")
                .help("编辑规则")
            Button("删除", systemImage: "trash", role: .destructive) { deleting = rule }
                .accessibilityLabel("删除 \(rule.value)")
                .help("删除规则")
        }
        .labelStyle(.iconOnly)
        .padding(.horizontal, 12)
        .frame(minHeight: 55)
    }
}
