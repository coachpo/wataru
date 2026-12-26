import SwiftUI

struct LocalTunTargetPicker: View {
    let title: String
    @Binding var selection: String
    let collection: EntryCollection
    let groups: [LocalTunGroup]

    var body: some View {
        let presets = collection.recommended.groups(in: collection)
        Picker(title, selection: $selection) {
            Text("请选择").tag("")
            if !selection.isEmpty && selection != "direct" && selection != "reject"
                && !collection.entries.contains(where: { $0.localTunID == selection })
                && !(groups + presets).contains(where: { $0.target == selection }) {
                if let name = RecommendedGroups.name(for: selection) {
                    Text("\(name)（无可用成员）").tag(selection).disabled(true)
                } else {
                    Text("目标已失效").tag(selection)
                }
            }
            Section("代理入口") {
                ForEach(collection.entries) { entry in
                    Text(entry.localTunLabel).tag(entry.localTunID)
                        .disabled(entry.model.config.proxy.isFixed)
                }
            }
            if !presets.isEmpty {
                Section("内置策略组") {
                    ForEach(presets) { group in Text(group.name).tag(group.target) }
                }
            }
            if !groups.isEmpty {
                Section("策略组") {
                    ForEach(groups) { group in
                        Text(group.enabled ? group.name : "\(group.name)（已停用）")
                            .tag(group.target)
                            .disabled(!group.enabled)
                    }
                }
            }
            Divider()
            Text("直连").tag("direct")
            Text("拒绝").tag("reject")
        }
    }
}

private extension ProxyEntry {
    var localTunLabel: String {
        if model.config.proxy.isFixed { return "\(name)（固定映射）" }
        if model.snapshot.state == .listening, let port = model.snapshot.boundPort {
            return "\(name) · :\(port)"
        }
        return "\(name)（未监听）"
    }
}

struct LocalTunGroups: View {
    @Binding var settings: LocalTunSettings
    let collection: EntryCollection
    @State private var draft: LocalTunGroup?
    @State private var deleting: LocalTunGroup?

    var body: some View {
        VStack(alignment: .leading, spacing: 12) {
            HStack {
                FormCaption("策略组")
                Spacer()
                Button("新增策略组…", systemImage: "plus") { draft = LocalTunGroup() }
            }
            FieldNote("把组设为默认动作或规则目标后生效。只为新连接选择入口，不重放已发送的请求。代理全部不可用时不会改为直连。")
            if !settings.groups.isEmpty {
                GroupCard {
                    ForEach(Array(settings.groups.enumerated()), id: \.element.id) { index, group in
                        if index != 0 { Divider() }
                        row(group, index: index)
                    }
                }
            }
        }
        .sheet(item: $draft) { original in
            LocalTunGroupEditor(group: original, collection: collection, settings: $settings)
        }
        .confirmationDialog("删除「\(deleting?.name ?? "")」？", isPresented: Binding(
            get: { deleting != nil }, set: { if !$0 { deleting = nil } }
        ), titleVisibility: .visible, presenting: deleting) { group in
            Button("删除策略组", role: .destructive) { settings.groups.removeAll { $0.id == group.id } }
            Button("取消", role: .cancel) {}
        }
    }

    private func row(_ group: LocalTunGroup, index: Int) -> some View {
        let referenced = settings.defaultEntry == group.target || settings.rules.contains { $0.entry == group.target }
            || collection.subscriptions.activeTargets.contains(group.target)
        let members = group.members.map { settings.targetName($0, in: collection) }.joined(separator: " → ")
        return HStack(spacing: 10) {
            Toggle("启用 \(group.name)", isOn: Binding(
                get: { group.enabled },
                set: { enabled in
                    if let i = settings.groups.firstIndex(where: { $0.id == group.id }) { settings.groups[i].enabled = enabled }
                }
            ))
            .labelsHidden()
            .toggleStyle(.switch)
            VStack(alignment: .leading, spacing: 4) {
                Text(group.name).fontWeight(.medium)
                Text("\(group.mode.title) · \(members)").foregroundStyle(Palette.secondary)
                if referenced { Text("删除前请先修改引用此组的动作或订阅映射。").font(.caption).foregroundStyle(Palette.secondary) }
            }
            Spacer()
            LocalTunReorder(name: group.name, index: index, items: $settings.groups)
            Button("编辑…") { draft = group }
            Button("删除", role: .destructive) { deleting = group }.disabled(referenced)
        }
        .padding(12)
    }
}

struct LocalTunReorder<Element>: View {
    let name: String
    let index: Int
    @Binding var items: [Element]

    var body: some View {
        HStack(spacing: 6) {
            Button("上移 \(name)", systemImage: "chevron.up") { move(to: index - 1) }
                .disabled(index == 0)
            Button("下移 \(name)", systemImage: "chevron.down") { move(to: index + 1) }
                .disabled(index + 1 == items.count)
        }
        .labelStyle(.iconOnly)
    }

    private func move(to destination: Int) {
        guard items.indices.contains(index), items.indices.contains(destination) else { return }
        items.swapAt(index, destination)
    }
}

private struct LocalTunGroupEditor: View {
    @Environment(\.dismiss) private var dismiss
    @State var group: LocalTunGroup
    let collection: EntryCollection
    @Binding var settings: LocalTunSettings

    private var issue: String? {
        if let message = group.validationError { return message }
        if settings.groups.contains(where: { $0.id != group.id && $0.name == trimmedName }) { return "组名已存在。" }
        if group.members.contains(where: { !settings.validTarget($0, in: collection, enabled: true) }) {
            return "有入口已移除，请从成员中移除后重新选择。"
        }
        return nil
    }

    private var trimmedName: String { group.name.trimmingCharacters(in: .whitespacesAndNewlines) }

    var body: some View {
        VStack(alignment: .leading, spacing: 14) {
            Text("编辑策略组").font(.title2.bold())
            LabeledContent("名称") { TextField("组名", text: $group.name).textFieldStyle(.roundedBorder) }
            Picker("选择方式", selection: $group.mode) {
                ForEach(LocalTunGroupMode.allCases, id: \.self) { Text($0.title).tag($0) }
            }
            if group.mode == .stable {
                FieldNote("持续使用当前入口。只有它不可用时才为新连接选择其他成员。")
            }
            HStack {
                FormCaption("入口顺序")
                Spacer()
                Menu("添加成员") {
                    ForEach(collection.entries) { entry in
                        Button(entry.localTunLabel) { group.members.append(entry.localTunID) }
                            .disabled(group.members.contains(entry.localTunID) || entry.model.config.proxy.isFixed)
                    }
                }
                .fixedSize()
            }
            ScrollView {
                GroupCard {
                    ForEach(Array(group.members.enumerated()), id: \.element) { index, id in
                        let name = settings.targetName(id, in: collection)
                        if index > 0 { Divider() }
                        HStack {
                            Text("\(index + 1). \(name)")
                            Spacer()
                            LocalTunReorder(name: name, index: index, items: $group.members)
                            Button("移除 \(name)", systemImage: "minus.circle") {
                                group.members.removeAll { $0 == id }
                            }.labelStyle(.iconOnly)
                        }
                        .padding(10)
                    }
                }
            }
            if let issue { FieldNote(issue, warning: true) }
            HStack {
                Button("取消") { dismiss() }.keyboardShortcut(.cancelAction)
                Spacer()
                Button("更新草稿") {
                    group.name = trimmedName
                    if let i = settings.groups.firstIndex(where: { $0.id == group.id }) { settings.groups[i] = group }
                    else { settings.groups.append(group) }
                    dismiss()
                }
                .keyboardShortcut(.defaultAction)
                .disabled(issue != nil)
            }
        }
        .padding(20)
        .frame(width: 520, height: 410)
        .background(Palette.canvas)
    }
}
