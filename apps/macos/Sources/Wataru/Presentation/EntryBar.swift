import SwiftUI

struct EntryBar: View {
    let collection: EntryCollection
    @State private var editor: EntryEdit?
    @State private var showingLocalTun = false

    var body: some View {
        HStack(spacing: 12) {
            ViewThatFits(in: .horizontal) {
                tabs.fixedSize()
                ScrollViewReader { reader in
                    ScrollView(.horizontal, showsIndicators: false) { tabs }
                        .onChange(of: collection.selected.id, initial: true) { _, id in reader.scrollTo(id) }
                }
            }
            Spacer(minLength: 0)
            Button {
                showingLocalTun = true
            } label: {
                Label(collection.localTun.isRunning ? "本地 TUN · 开" : "本地 TUN", systemImage: "network")
                    .foregroundStyle(collection.localTun.isRunning ? Palette.positive : Palette.text)
            }
            .accessibilityLabel("本地 TUN")
            .accessibilityValue(collection.localTun.status)
            .help("本地 TUN 代理 · \(collection.localTun.status)")
            .fixedSize()
            Button("新增入口…", systemImage: "plus") { editor = .add }
                .fixedSize()
            Menu {
                Section("切换入口") {
                    ForEach(collection.entries) { entry in
                        Button {
                            collection.select(entry)
                        } label: {
                            if entry.id == collection.selected.id {
                                Label(entry.name, systemImage: "checkmark")
                            } else {
                                Text(entry.name)
                            }
                        }
                    }
                }
                Divider()
                Button("停止全部入口…", action: collection.requestStopAll)
                    .disabled(!collection.hasBackground)
                Button("重命名入口…") { editor = .rename }
                if !collection.selected.isPrimary {
                    Button("移除入口…", role: .destructive, action: collection.requestRemoval)
                        .disabled(!collection.canRemove)
                }
            } label: {
                Image(systemName: "ellipsis.circle")
            }
            .menuIndicator(.hidden)
            .fixedSize()
            .help("管理入口")
            .accessibilityLabel("管理入口")
        }
        .disabled(!collection.canSwitch)
        // 窗口使用隐藏标题栏，左上角为系统按钮和拖移窗口留出空间。
        .padding(.leading, 120)
        .padding(.trailing, 16)
        .frame(height: 54)
        .background(Palette.group)
        .sheet(item: $editor) { action in
            EntryEditor(collection: collection, action: action)
        }
        .sheet(isPresented: $showingLocalTun) {
            LocalTunPanel(collection: collection)
        }
    }

    private var tabs: some View {
        HStack(spacing: 6) {
            ForEach(collection.entries) { entry in
                EntryTab(entry: entry, selected: collection.selected.id == entry.id) {
                    collection.select(entry)
                }
                .id(entry.id)
            }
        }
        .padding(.horizontal, 4)
        .frame(height: 54)
    }
}

private struct EntryTab: View {
    let entry: ProxyEntry
    let selected: Bool
    let select: () -> Void

    private var model: AppModel { entry.model }

    private var problem: String? {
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

    private var status: String {
        if model.confirmation != nil { return "待确认" }
        switch model.visibleState {
        case .listening:
            guard let metrics = model.snapshot.metrics else { return "已监听" }
            return "已监听 · \(metrics.activeCount) 条连接"
        case .absent: return "未启动"
        default: return model.serviceTitle
        }
    }

    private var port: String {
        if model.visibleState == .listening, let bound = model.snapshot.boundPort { return ":\(bound)" }
        let value = model.serviceConfig.proxy.listenPort
        return value == "0" ? "自动端口" : ":\(value)"
    }

    var body: some View {
        Button(action: select) {
            HStack(spacing: 8) {
                if problem != nil || model.visibleState == .unknown || model.visibleState == .backoff {
                    Image(systemName: "exclamationmark.triangle.fill")
                        .foregroundStyle(Palette.warning)
                } else {
                    Circle()
                        .fill(model.visibleState == .listening ? Palette.positive : Palette.secondary)
                        .frame(width: 8, height: 8)
                }
                VStack(alignment: .leading, spacing: 2) {
                    HStack(spacing: 6) {
                        Text(entry.name)
                            .font(.headline)
                            .truncationMode(.middle)
                        Text(port).fixedSize()
                    }
                    Text(status).foregroundStyle(Palette.secondary)
                }
                .font(.caption)
                .monospacedDigit()
                .lineLimit(1)
            }
            .padding(.horizontal, 12)
            .frame(minWidth: 144, maxWidth: 218, minHeight: 42, alignment: .leading)
            .background(selected ? Palette.hint : Color.clear, in: .rect(cornerRadius: 9))
            .overlay {
                if selected { RoundedRectangle(cornerRadius: 9).strokeBorder(Palette.accent) }
            }
            .contentShape(.rect)
        }
        .buttonStyle(.plain)
        .help([entry.name, model.routeLabel, model.serviceTitle, problem].compactMap { $0 }.joined(separator: "\n"))
        .accessibilityLabel(entry.name)
        .accessibilityValue([port, status, problem].compactMap { $0 }.joined(separator: "，"))
        .accessibilityAddTraits(selected ? .isSelected : [])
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
                if collection.selected.model.config.selectedRoute != nil {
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
