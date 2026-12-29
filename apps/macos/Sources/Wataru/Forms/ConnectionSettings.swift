import SwiftUI

private struct FormValues: Equatable {
    let saved: Configuration
    let candidate: Configuration
}

/// 一组设置的草稿。改动保存后才生效，离开前由模型提示。
private struct DraftForm<Content: View, Extra: View>: View {
    @Environment(AppModel.self) private var model
    let candidate: Configuration
    let errors: [String: String]
    var ready = true
    @ViewBuilder let content: () -> Content
    @ViewBuilder let extra: () -> Extra

    private var reported: [String: String] {
        errors.merging(model.showingFailedForm ? model.formErrors : [:]) { _, reported in reported }
    }
    private var changed: Bool { candidate != model.config }
    private var canSave: Bool { changed && ready && model.canEdit && reported.isEmpty }

    var body: some View {
        VStack(spacing: 12) {
            FormScroll(field: reported.keys.sorted().first) {
                VStack(alignment: .leading, spacing: 22, content: content)
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .disabled(model.busy)
                    .onSubmit { if canSave && model.snapshot.state == .absent { model.apply(candidate) } }
            }
            FormFooter(saveTitle: "应用更改", canSave: canSave, action: { model.apply(candidate) }) {
                extra()
                Spacer()
            }
        }
        .onChange(of: FormValues(saved: model.config, candidate: candidate)) { previous, current in
            // 写回会先更新配置，再同步各字段的草稿。不要把中间状态当作用户编辑。
            guard previous.saved == current.saved else { return }
            model.dirty = current.candidate != current.saved
            model.draftChanged(to: current.candidate)
        }
    }
}

struct ProxySettings: View {
    @Environment(AppModel.self) private var model
    @State private var draft: ProxyConfig

    init(_ config: Configuration) { _draft = State(initialValue: config.proxy) }

    private var candidate: Configuration {
        var config = model.config
        config.proxy = draft
        return config
    }

    private var errors: [String: String] {
        var result = draft.errors
        if let route = model.config.remoteRoute, draft.conflicts(with: route) {
            result["listenPort"] = "此端口与所选线路的拨号端口冲突。"
        }
        if let message = model.entries?.conflict(draft, excluding: model) { result["listenPort"] = message }
        return result
    }

    var body: some View {
        DraftForm(candidate: candidate, errors: errors) {
            VStack(alignment: .leading, spacing: 8) {
                FormCaption(draft.isFixed ? "本地监听" : "固定代理入口")
                ProxyFields(proxy: $draft, errors: errors.merging(model.formErrors) { _, reported in reported })
                FieldNote("更换监听地址或端口需要重启入口。更换出口和线路不影响这个地址。")
            }
            EntryUsageView(draft: draft)
        } extra: {}
        .onChange(of: model.config.proxy) { _, saved in if !model.dirty { draft = saved } }
    }
}

struct CaptureSettings: View {
    @Environment(AppModel.self) private var model
    @State private var capture: CaptureProfile
    @State private var bypass: [String]

    init(_ config: Configuration) {
        _capture = State(initialValue: config.capture)
        _bypass = State(initialValue: config.bypass)
    }

    private var candidate: Configuration {
        var config = model.config
        config.capture = capture
        config.bypass = bypass
        return config
    }

    private var errors: [String: String] {
        guard !model.config.proxy.isFixed, let message = capture.validationError ?? candidate.tunnelDNSRequirement else {
            return [:]
        }
        return ["capture": message]
    }

    var body: some View {
        DraftForm(candidate: candidate, errors: errors) {
            if model.config.proxy.isFixed {
                FieldNote("固定 TCP 映射只支持应用手动连接，不能接管系统网络。")
            } else {
                CaptureFields(profile: $capture, bypass: $bypass)
                if let message = candidate.tunnelDNSRequirement { FieldNote(message, warning: true) }
                if let message = model.formErrors["bypass"] { FieldNote(message, warning: true) }
            }
            if !model.config.proxy.isFixed || model.capture.issue != nil { CaptureStatus() }
            if let collection = model.entries { LocalTunSection(collection: collection) }
        } extra: {}
        .onChange(of: model.captureDraftMode, initial: true) { _, mode in
            guard let mode else { return }
            model.captureDraftMode = nil
            capture.mode = mode
            if !mode.usesNetworkExtension { capture.dnsProxy = false }
        }
        .onChange(of: model.config.capture) { _, saved in if !model.dirty { capture = saved } }
    }
}

/// 本地 TUN 按自己的规则把整机流量分给各个代理入口，与上面的接管方式互斥。
private struct LocalTunSection: View {
    let collection: EntryCollection
    @State private var showing = false

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            FormCaption("本地 TUN")
            GroupCard {
                SettingRow(title: collection.localTun.isRunning ? "正在接管" : "未开启", icon: "network") {
                    HStack {
                        Text(collection.localTun.status)
                            .foregroundStyle(Palette.secondary)
                            .lineLimit(2)
                            .help(collection.localTun.status)
                        Spacer()
                        Button("打开本地 TUN…") { showing = true }
                    }
                }
            }
            FieldNote("用虚拟网卡把指定域名和地址交给已启动的代理入口。使用的入口须为手动全局代理并锁定一条线路。")
        }
        .sheet(isPresented: $showing) { LocalTunPanel(collection: collection) }
    }
}

struct DNSSettings: View {
    @Environment(AppModel.self) private var model
    @State private var draft: ResolverDraft

    init(_ config: Configuration) { _draft = State(initialValue: ResolverDraft(config.dnsServers)) }

    private var candidate: Configuration {
        var config = model.config
        if draft.servers != config.dnsServers { config.dnsServers = draft.servers }
        return config
    }

    private var errors: [String: String] { draft.error.map { ["dnsServers": $0] } ?? [:] }

    var body: some View {
        DraftForm(candidate: candidate, errors: errors) {
            VStack(alignment: .leading, spacing: 8) {
                FormCaption("出口 DNS")
                GroupCard {
                    TextSetting("DNS 服务器", field: "dnsServers", value: $draft.text,
                                placeholder: "1.1.1.1, 2606:4700:4700::1111", errors: errors, icon: "network")
                }
                FieldNote("经由出口查询这些服务器。留空时使用 1.1.1.1 和 2606:4700:4700::1111。各出口的结果分开缓存，切换出口后重新查询。")
            }
            VStack(alignment: .leading, spacing: 8) {
                FormCaption("谁来解析域名")
                FieldNote("手动与系统代理收到域名后，经过代理的目标由出口解析，直连的目标由这台 Mac 解析。")
                FieldNote("独立 DNS 代理按分流规则选择本机或出口解析，在「系统接管」中配合透明代理或远端 IP 隧道启用。")
                FieldNote("远端 IP 隧道使用 UU、Cloudflare 或按域名拨号的线路时必须启用独立 DNS 代理，防止断线后无法解析线路地址。")
            }
        } extra: {}
        .onChange(of: model.config.dnsServers) { _, saved in if !model.dirty { draft = ResolverDraft(saved) } }
    }
}

struct RoutingSettings: View {
    @Environment(AppModel.self) private var model
    @State private var preference: RoutePolicy
    @State private var policies: [String: RoutePolicy]

    init(_ config: Configuration) {
        _preference = State(initialValue: config.preference)
        _policies = State(initialValue: config.routePolicies)
    }

    private var candidate: Configuration {
        var config = model.config
        if preference != config.preference { config.preference = preference }
        config.routePolicies = policies
        return config
    }

    var body: some View {
        DraftForm(candidate: candidate, errors: [:]) {
            VStack(alignment: .leading, spacing: 8) {
                FormCaption("自动选路")
                GroupCard {
                    SettingRow(title: "线路偏好", icon: "arrow.triangle.branch") {
                        Spacer()
                        Picker("线路偏好", selection: $preference) {
                            ForEach(RoutePolicy.allCases.filter { $0 != .locked }, id: \.self) { Text($0.title).tag($0) }
                        }
                        .labelsHidden()
                        .fixedSize()
                    }
                }
                FieldNote("只在同一个出口的线路之间选择，不会改用其他出口，也不会改为直连。选定一条线路后不再自动换线。")
            }
            NetworkSettings(policies: $policies)
            VStack(alignment: .leading, spacing: 8) {
                FormCaption("健康检查")
                FieldNote("运行期间持续核对会用到的线路，只完成身份核对和认证，不访问业务目标。没有结果的线路显示为未知。")
                Button("设置定时检查…") { model.navigate(.diagnostics) }.disabled(!model.canNavigate)
            }
        } extra: {}
        .onChange(of: model.config.preference) { _, saved in if !model.dirty { preference = saved } }
        .onChange(of: model.config.routePolicies) { _, saved in if !model.dirty { policies = saved } }
    }
}

struct AdvancedSettings: View {
    @Environment(AppModel.self) private var model
    private let runtime: RuntimeConfig
    @State private var proxy: ProxyConfig
    @State private var limits: Limits
    @State private var check = FileCheck()
    @State private var revision = 0

    init(_ config: Configuration) {
        runtime = config.runtime
        _proxy = State(initialValue: config.proxy)
        _limits = State(initialValue: config.limits)
    }

    private var candidate: Configuration {
        var config = model.config
        config.proxy.fixedTarget = proxy.fixedTarget
        if proxy.isFixed && !config.capture.isManual { config.capture = CaptureProfile() }
        config.limits = limits
        return config
    }

    private var errors: [String: String] {
        var result = runtime.errors.merging(limits.errors) { _, current in current }
            .merging(check.errors) { _, checked in checked }
        result["fixedTarget"] = proxy.errors["fixedTarget"]
        if proxy.isFixed && model.config.usesLocal {
            result["fixedTarget"] = "固定 TCP 映射由远端出口连接目标。请先在概览中选用一个远端出口。"
        }
        return result
    }

    var body: some View {
        let reported = errors.merging(model.showingFailedForm ? model.formErrors : [:]) { _, reported in reported }
        DraftForm(candidate: candidate, errors: errors,
                  ready: check.ready(runtime: runtime, revision: revision)) {
            if let collection = model.entries { EntryManager(collection: collection) }
            VStack(alignment: .leading, spacing: 8) {
                FormCaption("入口模式")
                EntryModeFields(proxy: $proxy, errors: reported)
            }
            connection(reported)
            VStack(alignment: .leading, spacing: 8) {
                FormCaption("内置组件")
                ComponentCheck(check: check, errors: reported) {
                    model.reselectRuntime()
                    revision += 1
                }
            }
        } extra: {
            Button("恢复默认连接参数") { limits = Limits() }.disabled(model.busy || limits == Limits())
        }
        .checkFiles(runtime: runtime, revision: revision, state: $check)
        .onChange(of: model.config.limits) { _, saved in if !model.dirty { limits = saved } }
        .onChange(of: model.config.proxy) { _, saved in if !model.dirty { proxy = saved } }
    }

    private func connection(_ errors: [String: String]) -> some View {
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
            FieldNote("连接上限设为 0 表示不限制，更改上限需要重启入口。期限的变化只影响之后的连接。")
        }
    }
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
