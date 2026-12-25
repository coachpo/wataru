import SwiftUI

struct SettingsView: View {
    @Environment(AppModel.self) private var model

    var body: some View {
        ConsolePage("设置") {
            VStack(spacing: 22) {
                Picker("设置分类", selection: Binding(
                    get: { model.settingsTab },
                    set: { tab in
                        guard tab != model.settingsTab else { return }
                        model.guardChanges { model.settingsTab = tab }
                    }
                )) {
                    Text("通用").tag(SettingsTab.general)
                    Text("入口").tag(SettingsTab.proxy)
                    Text("高级").tag(SettingsTab.advanced)
                }
                .labelsHidden()
                .pickerStyle(.segmented)
                .controlSize(.large)
                .frame(maxWidth: 360)
                .disabled(model.busy)
                if model.settingsTab != .general { PendingEditNote() }
                switch model.settingsTab {
                case .general:
                    GeneralSettings()
                case .proxy:
                    ProxySettings(model.config)
                        .disabled(!model.canEditDraft)
                case .advanced:
                    AdvancedSettings(model.config)
                        .disabled(!model.canEditDraft)
                }
            }
        }
    }
}

private struct GeneralSettings: View {
    @Environment(AppModel.self) private var model

    var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 22) {
                BackupControls()
                if model.canImportLegacy {
                    Button("从 Simple Tunnel 导入…", action: model.requestLegacyImport)
                }
                VStack(alignment: .leading, spacing: 8) {
                    FormCaption("启动与退出")
                    GroupCard {
                        if !model.store.isAdditional {
                            option("登录时打开控制台", icon: "person", key: \.launchAtLogin)
                            Divider().padding(.horizontal, 12)
                        }
                        option("打开控制台时启动此入口", icon: "play.circle", key: \.startOnOpen)
                        if !model.store.isAdditional {
                            Divider().padding(.horizontal, 12)
                            option("退出控制台后保持本地服务运行", icon: "power", key: \.keepRunningOnQuit)
                                .help("设置退出确认的首选项，仍会在退出前询问。")
                        }
                    }
                    if model.loginNeedsApproval {
                        approval("请在系统设置中允许登录时启动。", action: model.openLoginSettings)
                    }
                }
                if model.store.isAdditional {
                    FieldNote("登录、外观、菜单栏和退出偏好由主入口统一设置。")
                } else {
                    FormCaption("外观")
                    GroupCard {
                        HStack(spacing: 10) {
                            icon("display")
                            Text("显示模式")
                            Spacer()
                            Picker("显示模式", selection: binding(\.appearance)) {
                                ForEach(Appearance.allCases, id: \.self) { Text($0.title).tag($0) }
                            }
                            .labelsHidden()
                            .controlSize(.large)
                            .fixedSize()
                        }
                        .padding(.horizontal, 16)
                        .frame(minHeight: 48)
                        Divider().padding(.horizontal, 12)
                        option("在菜单栏显示图标", icon: "menubar.rectangle", key: \.showMenuBar)
                    }
                }
                VStack(alignment: .leading, spacing: 8) {
                    FormCaption("通知")
                    GroupCard {
                        option("本地服务异常停止时通知我", icon: "bell", key: \.notifyOnUnexpectedExit)
                    }
                    if model.notificationsDenied {
                        approval("通知未获授权，异常仍会在应用内显示。", action: model.openNotificationSettings)
                    }
                }
            }
            .font(.body)
            .disabled(model.busy)
        }
    }

    private func binding<Value>(_ key: WritableKeyPath<Preferences, Value>) -> Binding<Value> {
        Binding {
            model.config.preferences[keyPath: key]
        } set: { value in
            var preferences = model.config.preferences
            preferences[keyPath: key] = value
            model.updatePreferences(preferences)
        }
    }

    private func icon(_ symbol: String) -> some View {
        Image(systemName: symbol)
            .foregroundStyle(Palette.accent)
            .font(.title3)
            .frame(width: 20)
            .accessibilityHidden(true)
    }

    private func option(_ title: String, icon symbol: String,
                        key: WritableKeyPath<Preferences, Bool>) -> some View {
        HStack(spacing: 10) {
            icon(symbol)
            Text(title)
            Spacer()
            Toggle(title, isOn: binding(key))
                .labelsHidden()
                .toggleStyle(.switch)
                .tint(.green)
                .accessibilityLabel(title)
        }
        .padding(.horizontal, 16)
        .padding(.vertical, 6)
        .frame(minHeight: 48)
    }

    private func approval(_ message: String, action: @escaping () -> Void) -> some View {
        HStack {
            FieldNote(message, warning: true)
            Spacer(minLength: 4)
            Button("打开系统设置", action: action).buttonStyle(.link)
        }
    }
}

private struct ProxySettings: View {
    @Environment(AppModel.self) private var model
    @State private var draft: ProxyConfig
    @State private var capture: CaptureProfile
    @State private var bypass: [String]

    init(_ config: Configuration) {
        _draft = State(initialValue: config.proxy)
        _capture = State(initialValue: config.capture)
        _bypass = State(initialValue: config.bypass)
    }

    private var errors: [String: String] {
        var result = draft.errors
        if !draft.isFixed { result["capture"] = capture.validationError ?? candidate.tunnelDNSRequirement }
        if let route = model.config.selectedRoute, draft.conflicts(with: route) {
            result["listenPort"] = "此端口与已选线路的转发端口冲突。"
        }
        if let message = model.entries?.conflict(draft, excluding: model) { result["listenPort"] = message }
        return result.merging(model.showingFailedForm ? model.formErrors : [:]) { _, reported in reported }
    }

    private var canSave: Bool {
        changed && model.canEdit && errors.isEmpty
    }

    var body: some View {
        VStack(spacing: 12) {
            FormScroll(field: errors.keys.sorted().first) {
                VStack(alignment: .leading, spacing: 24) {
                    VStack(alignment: .leading, spacing: 8) {
                        FormCaption("本地入口")
                        EntryModeFields(proxy: $draft, errors: errors)
                            .disabled(model.busy)
                        ProxyFields(proxy: $draft, errors: errors)
                            .disabled(model.busy)
                    }
                    if !draft.isFixed {
                        CaptureFields(profile: $capture, bypass: $bypass)
                        if let message = candidate.tunnelDNSRequirement { FieldNote(message, warning: true) }
                        if let message = errors["bypass"] { FieldNote(message, warning: true) }
                    }
                    if !draft.isFixed || model.capture.issue != nil { CaptureStatus() }
                    EntryUsageView(draft: draft)
                }
                .onSubmit { if canSave && model.snapshot.state == .absent { save() } }
            }
            FormFooter(saveTitle: "应用更改", canSave: canSave, action: save) { Spacer() }
        }
        .onChange(of: model.captureDraftMode, initial: true) { _, mode in
            guard let mode else { return }
            model.captureDraftMode = nil
            capture.mode = mode
            if !mode.usesNetworkExtension { capture.dnsProxy = false }
        }
        .onChange(of: draft.isFixed) { _, fixed in
            if fixed { capture = CaptureProfile() }
        }
        .onChange(of: draft) { edited() }
        .onChange(of: capture) { edited() }
        .onChange(of: bypass) { edited() }
        .onChange(of: model.config.capture) { _, saved in
            if !model.dirty { capture = saved }
        }
    }

    private var changed: Bool {
        draft != model.config.proxy || capture != model.config.capture || bypass != model.config.bypass
    }

    private func edited() {
        model.dirty = changed
        model.draftChanged(to: candidate)
    }

    private var candidate: Configuration {
        var config = model.config
        config.proxy = draft
        config.capture = draft.isFixed ? CaptureProfile() : capture
        config.bypass = bypass
        return config
    }

    private func save() { model.apply(candidate) }
}

/// 应用使用的只读参数独立于上方可编辑的输入。
struct EntryUsageView: View {
    @Environment(AppModel.self) private var model
    let draft: ProxyConfig

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            FormCaption(model.visibleState == .absent ? "应用配置 · 未监听" : "应用配置")
            GroupCard {
                if model.serviceConfig.proxy.isFixed {
                    copyRow("本地映射地址", kind: .address)
                } else {
                    copyRow("SOCKS5", kind: .socks)
                    Divider().padding(.horizontal, 12)
                    copyRow("HTTP / HTTPS", kind: .http)
                    Divider().padding(.horizontal, 12)
                    SettingRow(title: "终端环境变量", icon: "terminal") {
                        HStack {
                            Spacer()
                            Button("复制命令") { model.copyProxy(.environment) }
                                .disabled(model.address == nil)
                                .controlSize(.large)
                        }
                    }
                }
            }
            if model.busy, let message = model.entryWaitMessage {
                FieldNote(message)
            } else if draft != model.config.proxy {
                FieldNote("此处只显示已保存的配置。应用更改后，请同步更新应用的连接设置。")
            } else if model.entryAddress == nil {
                FieldNote(model.entryWaitMessage ?? "监听地址尚未确定，启动后即可复制。")
            } else if draft.isFixed {
                FieldNote("应用直接连接本地映射地址，无需设置代理。")
            } else if model.config.capture.mode == .manual {
                FieldNote("手动接入时，请在应用中填写代理地址。")
            }
        }
    }

    private func copyRow(_ title: String, kind: CopyKind) -> some View {
        let url = model.entryValue(kind) ?? "—"
        return SettingRow(title: title) {
            HStack(spacing: 8) {
                Spacer(minLength: 0)
                Text(url)
                    .font(.system(.body, design: .monospaced))
                    .lineLimit(1)
                    .truncationMode(.middle)
                    .help(url)
                Button { model.copyProxy(kind) } label: {
                    Image(systemName: "doc.on.doc").frame(width: 28, height: 28)
                }
                .buttonStyle(.plain)
                .foregroundStyle(Palette.accent)
                .disabled(model.address == nil)
                .help("复制 \(title)")
                .accessibilityLabel("复制 \(title)")
            }
        }
    }
}

private struct AdvancedSettings: View {
    @Environment(AppModel.self) private var model
    private let runtime: RuntimeConfig
    @State private var limits: Limits
    @State private var routePolicies: [String: RoutePolicy]
    @State private var check = FileCheck()
    @State private var revision = 0

    init(_ config: Configuration) {
        runtime = config.runtime
        _limits = State(initialValue: config.limits)
        _routePolicies = State(initialValue: config.routePolicies)
    }

    private var changed: Bool {
        limits != model.config.limits || routePolicies != model.config.routePolicies
    }

    private var errors: [String: String] {
        runtime.errors
            .merging(limits.errors) { _, current in current }
            .merging(check.errors) { _, checked in checked }
            .merging(model.showingFailedForm ? model.formErrors : [:]) { _, reported in reported }
    }

    private var canSave: Bool {
        changed && model.canEdit && errors.isEmpty && check.ready(runtime: runtime, revision: revision)
    }

    var body: some View {
        VStack(spacing: 12) {
            FormScroll(field: errors.keys.sorted().first) {
                VStack(alignment: .leading, spacing: 20) {
                    VStack(alignment: .leading, spacing: 8) {
                        FormCaption("应用状态")
                        ComponentCheck(check: check, errors: errors) {
                            model.reselectRuntime()
                            revision += 1
                        }
                    }
                    connectionSettings
                    NetworkSettings(policies: $routePolicies)
                }
                .disabled(model.busy)
                .onSubmit { if canSave && model.snapshot.state == .absent { save() } }
            }
            FormFooter(saveTitle: "应用更改", canSave: canSave, action: save) {
                Button("恢复默认值") { limits = Limits() }
                    .disabled(model.busy || limits == Limits())
                Spacer()
            }
        }
        .checkFiles(runtime: runtime, revision: revision, state: $check)
        .onChange(of: limits) { draftChanged() }
        .onChange(of: routePolicies) { draftChanged() }
    }

    private var connectionSettings: some View {
        VStack(alignment: .leading, spacing: 8) {
            FormCaption("连接参数")
            GroupCard {
                TextSetting("建链超时", field: "connectSeconds", value: $limits.connectSeconds,
                            errors: errors, icon: "clock", unit: "秒", inputWidth: 98)
                Divider().padding(.horizontal, 12)
                TextSetting("心跳超时", field: "heartbeatSeconds", value: $limits.heartbeatSeconds,
                            errors: errors, icon: "waveform.path.ecg", unit: "秒", inputWidth: 98)
                Divider().padding(.horizontal, 12)
                TextSetting("无进展超时", field: "stallSeconds", value: $limits.stallSeconds,
                            errors: errors, icon: "hourglass", unit: "秒", inputWidth: 98)
                Divider().padding(.horizontal, 12)
                TextSetting("连接上限", field: "maxConnections", value: $limits.maxConnections,
                            errors: errors, icon: "square.stack", unit: "条", inputWidth: 98)
            }
            FieldNote("连接上限设为 0 表示不限制。")
        }
    }

    private func draftChanged() {
        model.draftChanged(to: candidate)
        model.dirty = changed
    }

    private var candidate: Configuration {
        var config = model.config
        config.limits = limits
        config.routePolicies = routePolicies
        return config
    }

    private func save() { model.apply(candidate) }
}
