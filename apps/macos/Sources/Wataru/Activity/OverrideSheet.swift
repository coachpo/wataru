import SwiftUI

struct CenterOverrideSheet: View {
    private struct Draft: Equatable {
        var choice: CenterOverrideSeed.Choice
        var value: String
        var target: String
        var host: String
        var port: String
    }

    let seed: CenterOverrideSeed
    let collection: EntryCollection
    let close: () -> Void
    @State private var draft: Draft
    @State private var original: LocalTunSettings?
    @State private var review: CenterOverrideReview?
    @State private var issue: String?
    @State private var busy = false

    init(seed: CenterOverrideSeed, collection: EntryCollection, close: @escaping () -> Void) {
        self.seed = seed
        self.collection = collection
        self.close = close
        let first = seed.choices[0]
        _draft = State(initialValue: Draft(choice: first, value: first.value, target: seed.initialTarget,
                                           host: seed.host ?? "", port: String(seed.port ?? 443)))
    }

    private var entry: ProxyEntry? { collection.entries.first { $0.localTunID == seed.entryID } }

    private var samplePort: Int? {
        guard draft.port.utf8.allSatisfy({ (48...57).contains($0) }),
              let value = Int(draft.port), (1...65535).contains(value) else { return nil }
        return value
    }

    private var invalidValue: String? {
        guard !draft.value.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else { return "请填写匹配值。" }
        if case .local(let type) = draft.choice.id {
            return LocalTunRule(type: type, value: draft.value).validationError
        }
        return nil
    }

    private var valid: Bool {
        guard !busy, invalidValue == nil else { return false }
        if seed.isLocalTun {
            guard let original else { return false }
            return !collection.localTun.busy && original.validTarget(draft.target, in: collection, enabled: true)
                && samplePort != nil && !draft.host.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
        }
        return entry != nil && RuleAction(rawValue: draft.target) != nil
    }

    private var nextAction: String {
        guard let review else { return "预览变更" }
        if !seed.isLocalTun { return "加入入口草稿" }
        if seed.futureTunOnly { return "仅为本地 TUN 保存" }
        return review.matchesSample ? "确认保存规则" : "仍要保存规则"
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 14) {
            HStack {
                Text("添加分流规则").font(.title2.bold())
                Spacer()
                Text(seed.isLocalTun ? "本地 TUN" : "入口 · \(entry?.name ?? "已移除")")
                    .foregroundStyle(Palette.secondary)
                    .lineLimit(1)
            }
            ScrollView {
                VStack(alignment: .leading, spacing: 12) {
                    fields.disabled(busy)
                    if seed.futureTunOnly {
                        FieldNote("此应用的普通代理连接不按进程分流。只为今后被本地 TUN 接管的新连接添加规则。", warning: true)
                    } else if seed.isLocalTun {
                        FieldNote("将规则加在本地规则首行，仅影响新连接。不会修改订阅或接管范围。")
                    } else {
                        FieldNote("只加入此入口的分流草稿。请到「分流规则」确认保存，重启入口会中断现有连接。")
                    }
                    if let review {
                        GroupCard {
                            if let before = review.before {
                                SettingRow(title: "当前命中") { Text(before) }
                                Divider()
                            }
                            SettingRow(title: "变更后") { Text(review.after) }
                        }
                        ForEach(Array(review.warnings.enumerated()), id: \.offset) { _, warning in
                            FieldNote(warning, warning: true)
                        }
                    }
                    if let issue { FieldNote(issue, warning: true) }
                }
                .padding(3)
            }
            .scrollBounceBehavior(.basedOnSize)
            FormFooter(saveTitle: nextAction, canSave: valid, action: proceed) {
                Button("取消", action: close).keyboardShortcut(.cancelAction).disabled(busy)
                if busy { ProgressView().controlSize(.small) }
                Spacer()
            }
        }
        .padding(20)
        .frame(width: 620, height: 535)
        .background(Palette.canvas)
        .interactiveDismissDisabled(busy)
        .onChange(of: draft) {
            review = nil
            if !seed.isLocalTun || original != nil { issue = nil }
        }
        .onAppear {
            guard seed.isLocalTun, original == nil else { return }
            do {
                let settings = try LocalTunSettings.load(from: collection.primary.store)
                guard !settings.domains.isEmpty || !settings.networks.isEmpty else {
                    issue = "请先在「本地 TUN」设置接管范围和默认动作。"
                    return
                }
                original = settings
                if draft.host.isEmpty {
                    draft.host = settings.domains.first
                        ?? settings.networks.first?.split(separator: "/").first.map(String.init) ?? ""
                }
                if draft.target.isEmpty { draft.target = settings.defaultEntry }
            } catch {
                issue = "无法载入本地 TUN 设置，请先核对配置。"
            }
        }
    }

    private var fields: some View {
        GroupCard {
            SettingRow(title: "匹配方式") {
                Picker("匹配方式", selection: $draft.choice) {
                    ForEach(seed.choices) { choice in Text(choice.title).tag(choice) }
                }
                .labelsHidden()
                .onChange(of: draft.choice) { draft.value = draft.choice.value }
            }
            Divider()
            SettingRow(title: "匹配值", error: invalidValue) {
                TextField("匹配值", text: $draft.value).labelsHidden()
            }
            Divider()
            SettingRow(title: "执行动作") {
                if seed.isLocalTun {
                    LocalTunTargetPicker(title: "执行动作", selection: $draft.target, collection: collection,
                                         groups: original?.groups ?? [])
                        .labelsHidden()
                } else {
                    Picker("执行动作", selection: $draft.target) {
                        ForEach(RuleAction.allCases, id: \.self) { Text($0.title).tag($0.rawValue) }
                    }
                    .labelsHidden()
                    .pickerStyle(.segmented)
                }
            }
            if seed.isLocalTun {
                Divider()
                SettingRow(title: "预览用目标", error: samplePort == nil ? "端口应为 1–65535。" : nil) {
                    HStack {
                        TextField("域名或 IP", text: $draft.host)
                        TextField("端口", text: $draft.port).frame(width: 80)
                    }
                    .labelsHidden()
                }
            }
        }
        .controlSize(.large)
        .textFieldStyle(.roundedBorder)
    }

    private func proceed() {
        guard valid else { return }
        busy = true
        issue = nil
        Task {
            defer { busy = false }
            do {
                if let review {
                    try await review.confirm(in: collection)
                    close()
                    return
                }
                switch draft.choice.id {
                case .local(let type):
                    guard let original, let port = samplePort else { return }
                    let rule = LocalTunRule(type: type, value: draft.value, entry: draft.target)
                    review = try await .local(rule, original: original, seed: seed,
                                              host: draft.host.trimmingCharacters(in: .whitespacesAndNewlines),
                                              port: port, in: collection)
                case .entry(let type):
                    guard let action = RuleAction(rawValue: draft.target) else { return }
                    let rule = PolicyRule(type: type, value: draft.value, action: action)
                    review = try await .entry(rule, seed: seed, in: collection)
                }
            } catch {
                review = nil
                issue = error.localizedDescription
            }
        }
    }
}
