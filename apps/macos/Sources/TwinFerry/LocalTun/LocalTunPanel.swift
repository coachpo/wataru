import SwiftUI
import UniformTypeIdentifiers

private enum LocalTunTab: String, CaseIterable {
    case scope = "接管与入口", groups = "策略组", rules = "规则与诊断", subscriptions = "规则订阅"
    case recommended = "推荐方案", dns = "DNS", service = "系统服务"
}

private struct LocalTunDocument: FileDocument {
    static let readableContentTypes = [UTType.json]
    let settings: LocalTunSettings

    init(_ settings: LocalTunSettings) { self.settings = settings }

    init(configuration: ReadConfiguration) throws {
        guard let data = configuration.file.regularFileContents else { throw ConfigStoreError.invalid }
        settings = try LocalTunSettings.read(data)
    }

    func fileWrapper(configuration: WriteConfiguration) throws -> FileWrapper {
        try FileWrapper(regularFileWithContents: settings.encoded())
    }
}

struct LocalTunPanel: View {
    @Environment(\.dismiss) private var dismiss
    let collection: EntryCollection
    @State private var draft = LocalTunSettings()
    @State private var saved = LocalTunSettings()
    @State private var tab = LocalTunTab.scope
    @State private var message: String?
    @State private var unreadable = false
    @State private var loaded = false
    @State private var importing = false
    @State private var exporting = false
    @State private var pending: LocalTunSettings?
    @State private var confirming: Confirmation?
    @State private var editID = UUID()

    private enum Confirmation: String, Identifiable {
        case discard = "放弃未保存的本地 TUN 更改？"
        case replace = "用导入内容替换当前草稿？"
        case install = "安装本地 TUN 系统服务？"
        case repair = "核对并恢复系统服务注册？"
        case uninstall = "卸载本地 TUN 系统服务？"
        case direct = "这些 TCP 线路都直连出口吗？"
        case start = "按所选范围接管本机流量？"
        var id: String { rawValue }
    }

    private var runtime: LocalTunRuntime { collection.localTun }
    private var editingDisabled: Bool { runtime.isRunning || runtime.busy || unreadable }
    private var dirty: Bool { draft != saved }
    private var validation: String? {
        do {
            try draft.validate()
            guard collection.subscriptions.activeTargets.allSatisfy({
                draft.validTarget($0, in: collection, enabled: true)
            }) else { return "订阅引用的入口或策略组不可用。请先调整映射。" }
            return nil
        } catch { return error.localizedDescription }
    }

    private var unavailable: String? {
        do {
            try draft.validate()
            let plan = try collection.recommended.plan(for: draft, in: collection)
            _ = try plan.settings.resolve(in: collection,
                                          additionalTargets: collection.subscriptions.activeTargets.union(plan.targets))
            return nil
        } catch { return error.localizedDescription }
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 12) {
            HStack(spacing: 10) {
                Image(systemName: "network").foregroundStyle(Palette.accent)
                Text("本地 TUN 代理").font(.title2.bold())
                if dirty { Text("未保存").font(.caption).foregroundStyle(Palette.secondary) }
                Spacer()
                if runtime.busy { ProgressView().controlSize(.small) }
                Text(runtime.status).font(.callout).foregroundStyle(runtime.isRunning ? Palette.positive : Palette.secondary)
                    .lineLimit(3).help(runtime.status)
            }
            Picker("本地 TUN 设置", selection: $tab) {
                ForEach(LocalTunTab.allCases, id: \.self) { Text($0.rawValue).tag($0) }
            }
            .labelsHidden()
            .pickerStyle(.segmented)
            ScrollView {
                Group {
                    switch tab {
                    case .scope:
                        LocalTunScope(settings: $draft, collection: collection)
                            .id(editID)
                            .disabled(editingDisabled)
                    case .groups:
                        LocalTunGroups(settings: $draft, collection: collection)
                            .disabled(editingDisabled)
                        LocalTunHealthView(collection: collection, settings: draft)
                    case .dns:
                        LocalTunDNSPanel(settings: draft, collection: collection)
                    case .rules:
                        if !draft.usesRules {
                            FieldNote("当前是全局模式。下列规则仍保留，切回按规则分流后生效。")
                        }
                        LocalTunRulesSection(settings: $draft, collection: collection, saved: saved)
                            .disabled(unreadable || !draft.usesRules)
                    case .subscriptions:
                        if dirty || unreadable {
                            FieldNote("请先保存当前配置，或放弃草稿后重新打开本地 TUN。")
                        } else {
                            SubscriptionPanel(collection: collection, settings: saved)
                        }
                    case .recommended:
                        RecommendedPanel(settings: $draft, collection: collection)
                            .disabled(unreadable)
                    case .service:
                        service
                    }
                }
                .frame(maxWidth: .infinity, alignment: .leading)
                .padding(3)
            }
            if let issue = message ?? (runtime.isRunning || tab == .service ? nil : unavailable) {
                FieldNote(issue, warning: true)
            }
            Divider()
            footer
        }
        .padding(20)
        .frame(width: 720, height: 550)
        .background(Palette.canvas)
        .foregroundStyle(Palette.text)
        .interactiveDismissDisabled(dirty || runtime.busy)
        .onAppear {
            if !loaded {
                load()
                loaded = true
                runtime.refresh()
            }
        }
        .onChange(of: draft) { if !unreadable { message = nil } }
        .alert(item: $confirming, content: dialog)
        .fileImporter(isPresented: $importing, allowedContentTypes: [.json]) { result in
            do {
                let url = try result.get()
                let scoped = url.startAccessingSecurityScopedResource()
                defer { if scoped { url.stopAccessingSecurityScopedResource() } }
                pending = try LocalTunSettings.read(Data(contentsOf: url))
                confirming = .replace
            } catch { message = "无法导入：\(error.localizedDescription)" }
        }
        .fileExporter(isPresented: $exporting, document: LocalTunDocument(draft),
                      contentType: .json, defaultFilename: "TwinFerry-Local-TUN") { result in
            if case .failure(let error) = result { message = "无法导出：\(error.localizedDescription)" }
        }
    }

    private var service: some View {
        VStack(alignment: .leading, spacing: 14) {
            FormCaption("系统服务")
            GroupCard {
                HStack {
                    Label(runtime.installed ? "已安装" : "未安装", systemImage: "lock.shield")
                    Spacer()
                    Button("刷新状态") { runtime.refresh() }
                    if runtime.installed {
                        Button("修复…") { confirming = .repair }
                            .disabled(runtime.isRunning)
                        Button("卸载…", role: .destructive) { confirming = .uninstall }
                            .disabled(runtime.isRunning)
                    } else {
                        Button("安装…") { confirming = .install }.disabled(runtime.isRunning)
                    }
                }
                .padding(12)
                .disabled(runtime.busy)
            }
            FieldNote("系统服务负责创建虚拟接口、设置目标路由和分域 DNS。首次安装需管理员授权；启动不保存密码，也不启用网络扩展。")
            FieldNote("升级前先停止本地 TUN，核对网络恢复，再由原用户卸载匹配的旧服务。安装新版后重新授权。若系统要求批准后台项目，请在系统设置中核对。")
            FormCaption("导入和导出")
            FieldNote("仅保存接管范围、本地规则、策略组和入口引用。文件可能包含域名、IP 和应用信息，不包含身份、推荐方案和订阅。导入后请重新核对入口。")
        }
    }

    private var footer: some View {
        HStack {
            Button("关闭") {
                if dirty { confirming = .discard } else { dismiss() }
            }
            .keyboardShortcut(.cancelAction)
            .disabled(runtime.busy)
            Button("导入…") { importing = true }.disabled(editingDisabled)
            Button("导出…") { exporting = true }.disabled(validation != nil || runtime.busy || unreadable)
            Spacer()
            if unreadable {
                Button("重新载入", action: load)
            } else if dirty {
                Button(runtime.isRunning ? "保存并应用规则" : "保存", action: save)
                    .disabled(runtime.busy || validation != nil)
            }
            if runtime.isRunning {
                Button("停止本地 TUN") { runtime.stop() }
                    .disabled(runtime.busy)
            } else if !draft.networks.isEmpty && collection.exactIPReview.needsConfirmation {
                Button("确认直连出口…") { confirming = .direct }
                    .disabled(editingDisabled || validation != nil)
            } else if !runtime.installed {
                Button("安装系统服务…") { confirming = .install }.disabled(runtime.busy)
            } else {
                Button("启动本地 TUN…") { confirming = .start }
                    .buttonStyle(.borderedProminent)
                    .disabled(dirty || unavailable != nil || editingDisabled)
            }
        }
    }

    private func dialog(_ choice: Confirmation) -> Alert {
        let title = Text(choice.rawValue)
        let cancel = Alert.Button.cancel()
        switch choice {
        case .discard:
            return Alert(title: title, primaryButton: .destructive(Text("放弃")) { dismiss() }, secondaryButton: cancel)
        case .replace:
            let text = "\(pending?.groups.count ?? 0) 个策略组，\(pending?.rules.count ?? 0) 条规则。导入后仍需保存，不会自动接管。"
            return Alert(title: title, message: Text(text), primaryButton: .default(Text("替换草稿")) {
                guard let pending, !editingDisabled else { return }
                draft = pending
                self.pending = nil
                editID = UUID()
                tab = .scope
            }, secondaryButton: cancel)
        case .install:
            return Alert(title: title, message: Text("macOS 将请求管理员授权。安装不会启动接管。"),
                         primaryButton: .default(Text("继续")) { runtime.install() }, secondaryButton: cancel)
        case .repair:
            return Alert(title: title, message: Text("macOS 将请求管理员授权。只恢复与当前用户和构件匹配的服务注册，不强制重启或覆盖原服务。"),
                         primaryButton: .default(Text("继续")) { runtime.repair() }, secondaryButton: cancel)
        case .uninstall:
            return Alert(title: title, primaryButton: .destructive(Text("卸载")) { runtime.uninstall() }, secondaryButton: cancel)
        case .direct:
            let review = collection.exactIPReview
            return Alert(title: title, message: Text(review.detail), primaryButton: .default(Text("确认直连")) {
                if !collection.exactIPReview.confirmDirect(matching: review) {
                    message = DesktopError.conflict.message
                }
            }, secondaryButton: cancel)
        case .start:
            let action = collection.recommended.isEnabled ? "推荐方案指定策略" : draft.targetName(draft.defaultEntry, in: collection)
            let mode = draft.mode ?? .rules
            let effect = mode == .rules ? "未命中规则时：\(action)。" :
                "\(mode.title)，不匹配本地及订阅规则。"
            let scope = "\(draft.domains.count) 个域名后缀、\(draft.networks.count) 个目标 IP。\(effect)"
            return Alert(title: title, message: Text("\(scope) 将设置路由和分域 DNS。仅转发范围内的 TCP；无法核实来源或不支持的报文不会转入其他线路。作用范围外的连接仍按系统网络处理。"),
                         primaryButton: .default(Text("启动")) { runtime.start(draft, in: collection) }, secondaryButton: cancel)
        }
    }

    private func load() {
        do {
            saved = try LocalTunSettings.load(from: collection.primary.store)
            draft = saved
            editID = UUID()
            message = nil
            unreadable = false
        } catch {
            unreadable = true
            message = "无法读取本地 TUN 设置：\(error.localizedDescription)"
        }
    }

    private func save() {
        guard validation == nil else { return }
        if runtime.isRunning {
            let next = draft
            Task {
                do {
                    try await runtime.applyRules(next, replacing: saved, in: collection)
                    saved = next
                    message = nil
                } catch { message = error.localizedDescription }
            }
            return
        }
        do {
            try draft.save(to: collection.primary.store, replacing: saved)
            saved = draft
            message = nil
        } catch { message = "无法保存：\(error.localizedDescription)" }
    }
}

private struct LocalTunScope: View {
    @Binding var settings: LocalTunSettings
    let collection: EntryCollection
    @State private var domains = ""
    @State private var networks = ""

    var body: some View {
        VStack(alignment: .leading, spacing: 12) {
            Picker("分流模式", selection: Binding(get: { settings.mode ?? .rules }, set: { settings.mode = $0 })) {
                ForEach(LocalTunMode.allCases, id: \.rawValue) { Text($0.title).tag($0) }
            }
            .pickerStyle(.segmented)
            if settings.mode != .direct {
                GroupCard {
                    LocalTunTargetPicker(title: settings.usesRules ? "未命中规则时" : "指定入口或组",
                                         selection: $settings.defaultEntry, collection: collection, groups: settings.groups)
                        .padding(12)
                }
            }
            if !settings.usesRules {
                FieldNote("全局只指下方接管范围。此模式暂停本地覆盖、订阅和推荐规则，包括拒绝规则；已保存的规则仍保留。", warning: true)
            } else if collection.recommended.isEnabled {
                FieldNote("推荐方案已启用。此处的默认动作将在停用推荐后生效。")
            }
            FieldNote("复用已启动的手动代理入口。仅接管下列目标的 TCP，不代理 UDP、QUIC 或 ICMP。其他目标仍走系统原有路径。")
            FormCaption("接管范围")
            GroupCard {
                VStack(alignment: .leading, spacing: 10) {
                    Toggle("Fake-IP 分域 DNS", isOn: $settings.fakeIP)
                    if settings.fakeIP || !domains.isEmpty {
                        TextField("域名后缀，如 example.org, docs.example.net", text: $domains, axis: .vertical)
                            .lineLimit(1...4)
                            .onChange(of: domains) { settings.domains = split($1) }
                    }
                    Divider()
                    TextField("公网目标 IP，如 IPv4 /32 或 IPv6 /128", text: $networks, axis: .vertical)
                        .lineLimit(1...4)
                        .onChange(of: networks) { settings.networks = split($1) }
                }
                .textFieldStyle(.roundedBorder)
                .padding(12)
            }
            FieldNote("多项用逗号或空格分隔，域名后缀包含子域。只有全部运行线路都以 IP 直连出口时，才能接管目标 IP。")
        }
        .onAppear {
            domains = settings.domains.joined(separator: ", ")
            networks = settings.networks.joined(separator: ", ")
        }
    }

    private func split(_ text: String) -> [String] {
        text.split { $0.isWhitespace || $0 == "," || $0 == "，" }.map(String.init)
    }
}
