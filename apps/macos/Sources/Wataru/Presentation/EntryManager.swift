import SwiftUI

extension ProxyEntry {
    /// 需要用户处理的事。后台入口的确认框只能在切换过去之后显示，这里先说明原因。
    @MainActor var problem: String? {
        if let prompt = model.confirmation { return prompt.title }
        if model.issue != nil || model.notice != nil || model.loadFailed || model.needsReload || model.recovery != nil {
            return model.feedbackMessage
        }
        if let message = model.capture.issue { return message }
        if model.uuNeedsAttention { return model.uuTargetProblem?.title ?? model.uuSummary.text }
        if model.latestProbe.passed == false { return model.latestProbeSummary }
        if let route = model.selectedHealth, route.healthy == false { return route.summary }
        return nil
    }

    @MainActor var status: String {
        if model.confirmation != nil { return "待确认" }
        switch model.visibleState {
        case .listening:
            guard let metrics = model.snapshot.metrics else { return "已监听" }
            return "已监听 · \(metrics.activeCount) 条连接"
        case .absent: return "未启动"
        default: return model.serviceTitle
        }
    }

    @MainActor var port: String {
        if model.visibleState == .listening, let bound = model.snapshot.boundPort { return ":\(bound)" }
        let value = model.serviceConfig.proxy.listenPort
        return value == "0" ? "自动端口" : ":\(value)"
    }
}

private struct EntryMark: View {
    let entry: ProxyEntry

    var body: some View {
        let state = entry.model.visibleState
        if entry.problem != nil || state == .unknown || state == .backoff {
            Image(systemName: "exclamationmark.triangle.fill").foregroundStyle(Palette.warning)
        } else {
            Circle().fill(state == .listening ? Palette.positive : Palette.secondary).frame(width: 8, height: 8)
        }
    }
}

/// 只有一个入口时不出现。日常使用围绕出口进行，附加入口在「设置 → 高级」管理。
struct EntrySwitcher: View {
    let collection: EntryCollection

    var body: some View {
        if collection.entries.count > 1 {
            Menu {
                ForEach(collection.entries) { entry in
                    Button {
                        collection.select(entry)
                    } label: {
                        let title = "\(entry.name) \(entry.port) · \(entry.status)"
                        if entry.id == collection.selected.id { Label(title, systemImage: "checkmark") }
                        else { Text(title) }
                    }
                }
            } label: {
                HStack(spacing: 8) {
                    EntryMark(entry: collection.selected)
                    Text(collection.selected.name).lineLimit(1).truncationMode(.middle)
                }
            }
            .menuStyle(.borderlessButton)
            .disabled(!collection.canSwitch)
            .help("切换正在查看的代理入口")
            .accessibilityLabel("当前入口")
            .accessibilityValue("\(collection.selected.name)，\(collection.selected.status)")
        }
    }
}

/// 其他入口等待处理时的提示。点按后切换过去，确认框随之显示。
struct EntryAttention: View {
    let collection: EntryCollection

    var body: some View {
        let waiting = collection.entries.filter { $0.id != collection.selected.id && $0.problem != nil }
        if let entry = waiting.first {
            HStack(spacing: 10) {
                Image(systemName: "exclamationmark.triangle.fill").foregroundStyle(Palette.warning)
                Text("「\(entry.name)」\(entry.model.confirmation == nil ? "需要处理" : "待确认")：\(entry.problem ?? "")")
                    .lineLimit(2).help(entry.problem ?? "")
                if waiting.count > 1 { Text("另有 \(waiting.count - 1) 个").foregroundStyle(Palette.secondary).fixedSize() }
                Spacer(minLength: 4)
                Button("查看") { collection.select(entry) }
                    .disabled(!collection.canSwitch)
                    .accessibilityLabel("查看入口 \(entry.name)")
                    .accessibilityValue(entry.status)
            }
            .padding(.horizontal, 16)
            .frame(minHeight: 40)
            .background(Palette.caution)
        }
    }
}

/// 附加入口有各自的端口、出口选择和后台，互不影响。
struct EntryManager: View {
    let collection: EntryCollection
    @State private var editor: EntryEdit?

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            FormCaption("代理入口")
            GroupCard {
                ForEach(collection.entries) { entry in
                    if entry.id != collection.entries.first?.id { Divider().padding(.horizontal, 12) }
                    row(entry)
                }
            }
            HStack {
                Button("新增入口…", systemImage: "plus") { editor = .add }
                Button("停止全部入口…", action: collection.requestStopAll).disabled(!collection.hasBackground)
            }
            FieldNote("一个入口就能在多个出口之间切换。只有需要多个应用同时使用不同出口，或为本地 TUN 准备多条线路时，才需要附加入口。")
        }
        .disabled(!collection.canSwitch)
        .sheet(item: $editor) { action in EntryEditor(collection: collection, action: action) }
    }

    private func row(_ entry: ProxyEntry) -> some View {
        let selected = entry.id == collection.selected.id
        return HStack(spacing: 12) {
            EntryMark(entry: entry).frame(width: 14)
            VStack(alignment: .leading, spacing: 2) {
                HStack(spacing: 6) {
                    Text(entry.name).fontWeight(.medium).truncationMode(.middle)
                    Text(entry.port).foregroundStyle(Palette.secondary).fixedSize()
                }
                Text("\(entry.status) · \(entry.model.routeLabel)").font(.callout).foregroundStyle(Palette.secondary)
            }
            .monospacedDigit()
            .lineLimit(1)
            .help([entry.name, entry.model.routeLabel, entry.model.serviceTitle, entry.problem]
                .compactMap { $0 }.joined(separator: "\n"))
            Spacer(minLength: 4)
            if selected {
                Text("当前").foregroundStyle(Palette.secondary)
                Menu {
                    Button("重命名入口…") { editor = .rename }
                    if !entry.isPrimary {
                        Button("移除入口…", role: .destructive, action: collection.requestRemoval)
                            .disabled(!collection.canRemove)
                    }
                } label: { Image(systemName: "ellipsis").frame(width: 28, height: 28) }
                .menuStyle(.borderlessButton)
                .menuIndicator(.hidden)
                .fixedSize()
                .help("管理入口")
                .accessibilityLabel("管理入口 \(entry.name)")
            } else {
                Button("切换到此入口") { collection.select(entry, showing: .advanced) }
                    .accessibilityLabel("切换到入口 \(entry.name)")
            }
        }
        .padding(.horizontal, 16)
        .frame(minHeight: 52)
        .accessibilityElement(children: .contain)
    }
}

private enum EntryEdit: Identifiable {
    case add, rename
    var id: Self { self }
}

private struct EntryEditor: View {
    @Environment(\.dismiss) private var dismiss
    let collection: EntryCollection
    let action: EntryEdit
    @State private var name: String
    @State private var port = "0"
    @State private var copyCurrent = false

    init(collection: EntryCollection, action: EntryEdit) {
        self.collection = collection
        self.action = action
        _name = State(initialValue: action == .add ? "" : collection.selected.name)
    }

    var body: some View {
        let adding = action == .add
        let error = collection.validationMessage(name: name, port: adding ? port : nil, renaming: !adding)
        VStack(alignment: .leading, spacing: 16) {
            Text(adding ? "新增入口" : "重命名入口").font(.title2.bold())
            LabeledContent("入口名称") {
                TextField("入口名称", text: $name).labelsHidden()
            }
            if adding {
                LabeledContent("监听端口") {
                    TextField("监听端口", text: $port).labelsHidden().monospacedDigit()
                }
                FieldNote("填 0 可在启动时自动分配端口。")
                if collection.selected.model.config.outbound != nil {
                    Toggle("复制“\(collection.selected.name)”的已保存配置", isOn: $copyCurrent)
                        .lineLimit(2)
                    if copyCurrent {
                        FieldNote("新入口不会自动启动。请先核对线路和出口身份。")
                    }
                }
            }
            if let error, !name.isEmpty { FieldNote(error, warning: true) }
            Divider()
            HStack {
                Spacer()
                Button("取消") { dismiss() }.keyboardShortcut(.cancelAction)
                Button(adding ? "新增" : "保存") {
                    dismiss()
                    if adding { collection.add(name: name, port: port, copyCurrent: copyCurrent) }
                    else { collection.rename(name) }
                }
                .keyboardShortcut(.defaultAction)
                .disabled(error != nil || !collection.canSwitch)
            }
        }
        .textFieldStyle(.roundedBorder)
        .padding(22)
        .frame(width: 400)
    }
}
