import SwiftUI

struct RuleList: View {
    @Environment(AppModel.self) private var model
    @Binding var profile: PolicyProfile
    let conflicts: [String]
    @State private var editing: PolicyRule?
    @State private var deleting: PolicyRule?

    var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 12) {
                mode
                if !conflicts.isEmpty {
                    VStack(alignment: .leading, spacing: 4) {
                        ForEach(Array(conflicts.enumerated()), id: \.offset) { _, conflict in
                            FieldNote(conflict, warning: true)
                        }
                    }
                    .padding(12)
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .background(Palette.caution, in: .rect(cornerRadius: 10))
                }
                HStack(spacing: 10) {
                    FormCaption("覆盖规则")
                    Text("\(profile.rules.count(where: \.enabled)) / \(profile.rules.count) 已启用")
                        .font(.callout)
                        .foregroundStyle(Palette.secondary)
                    Spacer()
                    Button("添加规则", systemImage: "plus") { edit(PolicyRule()) }
                        .controlSize(.large)
                        .keyboardShortcut("n", modifiers: [.command, .shift])
                }
                if profile.rules.isEmpty {
                    ContentUnavailableView("没有覆盖规则", systemImage: "slider.horizontal.3",
                                           description: Text("添加规则，或在「连接」中根据应用、域名或 IP 建立规则。"))
                        .frame(minHeight: 128)
                } else {
                    Text("先匹配的规则优先。新规则排在首行，系统与防循环排除项不受覆盖。")
                        .font(.callout)
                        .foregroundStyle(Palette.secondary)
                    LazyVStack(spacing: 0) {
                        ForEach(Array(profile.rules.enumerated()), id: \.element.id) { index, rule in
                            if index > 0 { Divider() }
                            row(rule, rank: index + 1)
                        }
                    }
                    .background(Palette.group, in: .rect(cornerRadius: 10))
                    .overlay { RoundedRectangle(cornerRadius: 10).stroke(Palette.stroke).allowsHitTesting(false) }
                }
            }
            .padding(3)
        }
        .scrollBounceBehavior(.basedOnSize)
        .sheet(item: $editing, onDismiss: { model.editingPolicyRule = false }) { rule in
            RuleEditor(rule: rule, profile: profile) { edited in
                profile.insertOrReplace(edited)
            }
        }
        .confirmationDialog("从草稿删除这条规则？", isPresented: Binding(
            get: { deleting != nil }, set: { if !$0 { deleting = nil } }
        ), titleVisibility: .visible, presenting: deleting) { rule in
            Button("删除规则", role: .destructive) { profile.rules.removeAll { $0.id == rule.id } }
            Button("取消", role: .cancel) {}
        } message: { rule in
            Text("\(rule.type.title) · \(rule.value) → \(rule.destination(in: model.config))")
        }
    }

    private var mode: some View {
        VStack(alignment: .leading, spacing: 9) {
            GroupCard {
                SettingRow(title: "分流策略", icon: "arrow.triangle.branch") {
                    Picker("分流策略", selection: $profile.mode) {
                        ForEach(PolicyMode.allCases, id: \.self) { Text($0.title).tag($0) }
                    }
                    .labelsHidden()
                    .controlSize(.large)
                }
                if profile.mode == .smart {
                    Divider().padding(.horizontal, 12)
                    actionPicker("未知目标", value: $profile.unknownAction)
                } else if profile.mode == .custom {
                    Divider().padding(.horizontal, 12)
                    actionPicker("默认动作", value: $profile.defaultAction)
                }
            }
            FieldNote(profile.mode.explanation)
        }
    }

    private func actionPicker(_ label: String, value: Binding<PolicyAction>) -> some View {
        SettingRow(title: label, icon: "questionmark.circle") {
            Picker(label, selection: value) {
                ForEach(PolicyAction.allCases, id: \.self) { Text($0.title).tag($0) }
            }
            .labelsHidden()
            .controlSize(.large)
        }
    }

    private func row(_ rule: PolicyRule, rank: Int) -> some View {
        HStack(spacing: 10) {
            Text(String(rank))
                .font(.callout.monospacedDigit())
                .foregroundStyle(Palette.secondary)
                .frame(minWidth: 18)
            Toggle("启用 \(rule.value)", isOn: Binding(
                get: { rule.enabled },
                set: { enabled in
                    guard let index = profile.rules.firstIndex(where: { $0.id == rule.id }) else { return }
                    profile.rules[index].enabled = enabled
                }
            ))
            .labelsHidden()
            .toggleStyle(.switch).controlSize(.small)
            Button { edit(rule) } label: {
                VStack(alignment: .leading, spacing: 4) {
                    Text(rule.value).font(.body.weight(.medium))
                        .foregroundStyle(rule.enabled ? Palette.text : Palette.secondary)
                    Text("\(rule.type.title) → \(rule.destination(in: model.config))")
                        .font(.callout)
                        .foregroundStyle(rule.referenceError(in: model.config) == nil ? Palette.secondary : Palette.failure)
                }
                .lineLimit(1).truncationMode(.middle)
                .frame(maxWidth: .infinity, alignment: .leading)
                .contentShape(Rectangle())
            }
            .buttonStyle(.plain)
            .help("编辑 \(rule.value)")
            Button("上移", systemImage: "arrow.up") { move(rule, by: -1) }
                .disabled(rank == 1)
                .accessibilityLabel("上移 \(rule.value)")
                .help("提高优先级")
            Button("下移", systemImage: "arrow.down") { move(rule, by: 1) }
                .disabled(rank == profile.rules.count)
                .accessibilityLabel("下移 \(rule.value)")
                .help("降低优先级")
            Button("编辑", systemImage: "pencil") { edit(rule) }
                .accessibilityLabel("编辑 \(rule.value)")
                .help("编辑规则")
            Button("删除", systemImage: "trash", role: .destructive) { deleting = rule }
                .accessibilityLabel("删除 \(rule.value)")
                .help("删除规则")
        }
        .labelStyle(.iconOnly)
        .padding(.horizontal, 12)
        .frame(minHeight: 57)
    }

    private func move(_ rule: PolicyRule, by offset: Int) {
        guard let index = profile.rules.firstIndex(where: { $0.id == rule.id }),
              profile.rules.indices.contains(index + offset) else { return }
        profile.rules.swapAt(index, index + offset)
    }

    private func edit(_ rule: PolicyRule) {
        model.editingPolicyRule = true
        editing = rule
    }
}
