import SwiftUI

struct RecommendedPanel: View {
    @Binding var settings: LocalTunSettings
    let collection: EntryCollection
    @State private var action: Prompt?
    @State private var problem: String?
    @State private var expanded = false

    private enum Prompt: String, Identifiable {
        case enable = "启用推荐订阅？"
        case restore = "恢复推荐默认值？"
        var id: String { rawValue }
    }

    private var store: RecommendedStore { collection.recommended }
    private var preferences: RecommendedPreferences { store.preferences }
    private var editingDisabled: Bool {
        collection.localTun.isRunning || collection.localTun.busy || store.busy
    }
    private var available: [String] { RecommendedEntries(collection).ids }
    private var emptyScope: Bool { settings.domains.isEmpty && settings.networks.isEmpty }

    var body: some View {
        VStack(alignment: .leading, spacing: 12) {
            GroupCard {
                HStack {
                    Toggle("智能分流（推荐）", isOn: Binding(
                        get: { store.isEnabled },
                        set: { enabled in
                            if enabled { action = .enable }
                            else { change { $0.enabled = false } }
                        }
                    ))
                    .toggleStyle(.switch)
                    .disabled(editingDisabled || store.unreadable || (!store.isEnabled && store.snapshot == nil))
                    Spacer()
                    if store.isEnabled && emptyScope {
                        Button("填入推荐范围", action: enable).disabled(editingDisabled)
                    }
                    Button("恢复推荐默认值…") { action = .restore }
                        .disabled(editingDisabled)
                }
                .padding(12)
                if store.isEnabled {
                    Divider()
                    routing.padding(12).disabled(editingDisabled)
                }
            }
            FieldNote("只处理接管范围内的 TCP。自定义规则与用户订阅优先；推荐规则让内网及大陆目标直连，境外和未分类目标走代理。代理失败不会改为直连。")
            if available.isEmpty {
                FieldNote("请先在控制台启动至少一个回环手动代理入口，选择全局代理并锁定线路，停用额外分流规则。", warning: true)
            } else {
                presets
            }
            if let message = problem ?? store.issue { FieldNote(message, warning: true) }
            subscription
        }
        .task {
            if store.snapshot == nil { await store.perform(.status) }
        }
        .confirmationDialog(action?.rawValue ?? "", isPresented: Binding(
            get: { action != nil }, set: { if !$0 { action = nil } }
        ), titleVisibility: .visible, presenting: action) { choice in
            switch choice {
            case .enable: Button("启用推荐订阅", action: enable)
            case .restore:
                Button("恢复推荐默认值", role: .destructive) {
                    problem = nil
                    Task { await store.perform(.restore) }
                }
            }
        } message: { choice in
            switch choice {
            case .enable:
                let scope = emptyScope
                    ? "将把 \(store.snapshot?.domains.count ?? 0) 个常用域名后缀填入 Fake-IP 分域草稿。请核对后保存。"
                    : "保留已选接管范围。"
                Text("\(scope) 推荐偏好单独保存，未分类流量按推荐策略处理。不启动服务或修改系统设置。")
            case .restore:
                Text("将推荐策略恢复为自动选择，重置顺序、更新偏好和离线快照。保留推荐开关、接管范围、自定义规则、订阅和入口。")
            }
        }
    }

    private var routing: some View {
        VStack(alignment: .leading, spacing: 10) {
            Picker("默认代理", selection: Binding(
                get: { preferences.strategy },
                set: { mode in
                    change { value in
                        value.strategy = mode
                        if mode == .fixed, value.fixedEntry == nil { value.fixedEntry = available.first }
                    }
                }
            )) {
                ForEach(RecommendedStrategy.allCases, id: \.self) { Text($0.title).tag($0) }
            }
            .pickerStyle(.segmented)
            if preferences.strategy == .fixed {
                entryPicker("固定入口", key: \.fixedEntry)
            }
            entryPicker("AI 稳定入口", key: \.stableEntry, automatic: true)
            Toggle("拒绝常见广告域名", isOn: flag(\.blockAds))
        }
    }

    private var presets: some View {
        let groups = store.groups(in: collection)
        return DisclosureGroup("内置策略组与故障转移顺序") {
            VStack(alignment: .leading, spacing: 10) {
                FieldNote("即使停用推荐订阅，也可在本地规则和订阅映射中选用这些组。成员来自已启动的代理入口。")
                GroupCard {
                    ForEach(groups) { group in
                        if group.id != groups.first?.id { Divider() }
                        if group.mode == .fallback {
                            priority(group)
                        } else {
                            LabeledContent(group.mode.title) {
                                Text(group.members.map { settings.targetName($0, in: collection) }
                                    .joined(separator: "、"))
                            }
                            .padding(12)
                        }
                    }
                }
            }
            .padding(.top, 6)
        }
    }

    private func priority(_ group: LocalTunGroup) -> some View {
        let order = Binding(get: { group.members }, set: { ids in
            change { $0.fallbackOrder = ids }
        })
        return VStack(alignment: .leading, spacing: 8) {
            Text(group.mode.title)
            ForEach(Array(group.members.enumerated()), id: \.element) { index, id in
                let name = settings.targetName(id, in: collection)
                HStack {
                    Text("\(index + 1). \(name)")
                    Spacer()
                    LocalTunReorder(name: name, index: index, items: order)
                }
            }
        }
        .disabled(editingDisabled || store.unreadable)
        .padding(12)
    }

    private func entryPicker(_ label: String, key: WritableKeyPath<RecommendedPreferences, String?>,
                             automatic: Bool = false) -> some View {
        let selection = preferences[keyPath: key]
        return Picker(label, selection: Binding(
            get: { preferences[keyPath: key] ?? "" },
            set: { id in change { $0[keyPath: key] = id.isEmpty ? nil : id } }
        )) {
            if automatic { Text(preferences.strategy == .fixed ? "沿用固定入口" : "推荐 · 稳定出口").tag("") }
            else if selection == nil { Text("请选择入口").tag("") }
            if let selection, !available.contains(selection) {
                Text("\(settings.targetName(selection, in: collection)) · 不可用").tag(selection)
            }
            ForEach(available, id: \.self) { id in Text(settings.targetName(id, in: collection)).tag(id) }
        }
    }

    private var subscription: some View {
        VStack(alignment: .leading, spacing: 10) {
            HStack {
                FormCaption("推荐规则订阅")
                Spacer()
                if store.busy { ProgressView().controlSize(.small) }
                if store.isEnabled {
                    Button("检查更新", systemImage: "arrow.triangle.2.circlepath") {
                        problem = nil
                        Task { await store.perform(.update) }
                    }
                    .disabled(store.busy || collection.localTun.busy)
                } else {
                    Button("读取离线快照") { Task { await store.perform(.status) } }
                        .disabled(store.busy)
                }
            }
            GroupCard {
                VStack(alignment: .leading, spacing: 10) {
                    if let data = store.snapshot {
                        LabeledContent(data.bundled ? "内置快照" : "已更新快照") {
                            Text("\(data.version) · \(data.count.formatted()) 个域名和地址段")
                        }
                        LabeledContent("来源") { Text(data.source).textSelection(.enabled) }
                        DisclosureGroup("来源地址、摘要与推荐范围", isExpanded: $expanded) {
                            VStack(alignment: .leading, spacing: 6) {
                                Text(data.url)
                                Text("SHA-256 · \(data.digest)").monospaced()
                                Text(data.domains.joined(separator: "、"))
                            }
                            .frame(maxWidth: .infinity, alignment: .leading)
                            .textSelection(.enabled)
                            .font(.caption)
                        }
                    }
                    if store.isEnabled {
                        Divider()
                        HStack {
                            Toggle("自动检查", isOn: flag(\.autoUpdate))
                            Spacer()
                            if preferences.autoUpdate {
                                Stepper("每 \(preferences.intervalHours) 小时", value: Binding(
                                    get: { preferences.intervalHours },
                                    set: { hours in change { $0.intervalHours = hours } }
                                ), in: 1...168)
                                .fixedSize()
                            }
                        }
                        .disabled(store.busy)
                        if let date = preferences.lastSuccess {
                            LabeledContent("上次成功", value: date.formatted(date: .abbreviated, time: .shortened))
                        }
                        if let attempt = preferences.lastAttempt, attempt != preferences.lastSuccess {
                            LabeledContent("上次尝试", value: attempt.formatted(date: .abbreviated, time: .shortened))
                        }
                        if store.waitingForEntry {
                            LabeledContent("下次检查", value: "等候可用代理入口")
                        } else if let next = preferences.nextCheck {
                            LabeledContent("下次检查", value: next.formatted(date: .abbreviated, time: .shortened))
                        }
                    }
                }
                .padding(12)
            }
            FieldNote("Wataru运行期间通过已核实的代理入口检查更新。更新只替换推荐数据，不扩展接管范围；断网或校验失败保留可用快照。")
        }
    }

    private func flag(_ key: WritableKeyPath<RecommendedPreferences, Bool>) -> Binding<Bool> {
        Binding(get: { preferences[keyPath: key] },
                set: { flag in change { $0[keyPath: key] = flag } })
    }

    private func enable() {
        guard !editingDisabled else { return }
        do {
            settings = try store.enable(with: settings)
            problem = nil
        } catch { problem = error.localizedDescription }
    }

    private func change(_ update: (inout RecommendedPreferences) -> Void) {
        do {
            try store.configure(update)
            problem = nil
        } catch { problem = error.localizedDescription }
    }
}
