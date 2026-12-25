import SwiftUI

struct SetupRouteFields: View {
    @Environment(AppModel.self) private var model
    @Binding var draft: WizardDraft
    @Binding var editProxy: Bool
    @Binding var editExpectation: Bool
    let errors: [String: String]

    private var configuredAddress: String {
        let proxy = draft.proxy
        let host = proxy.listenHost.contains(":") ? "[\(proxy.listenHost)]" : proxy.listenHost
        return Int(proxy.listenPort) == 0 ? "\(host) · 自动分配端口" : "\(host):\(proxy.listenPort)"
    }

    var body: some View {
        SetupHeading(title: "添加第一条线路", subtitle: "选择这台 Mac 连接\(draft.endpoint.name)的方式。")
        TransportPicker(selection: $draft.route.provider)
        ForwardFields(route: $draft.route, runtime: draft.runtime, errors: errors, includeName: true)
        EntryModeFields(proxy: $draft.proxy, errors: errors)
            .onChange(of: draft.proxy.isFixed) { _, fixed in
                if fixed { draft.capture = CaptureProfile() }
            }
        if !draft.proxy.isFixed {
            if draft.offersFixedProxy(in: model.config) {
                fixedProxySettings
            }
            CaptureFields(profile: $draft.capture, bypass: $draft.bypass)
                .frame(maxWidth: .infinity, alignment: .leading)
            if let message = model.wizardCandidate.tunnelDNSRequirement { FieldNote(message, warning: true) }
            if let message = errors["bypass"] { FieldNote(message, warning: true) }
            if model.capture.issue != nil { CaptureStatus() }
            checkFields
        }
        HStack(spacing: 8) {
            Text(draft.proxy.addressLabel)
            Text(configuredAddress)
                .monospacedDigit()
                .lineLimit(1)
                .truncationMode(.middle)
                .help(configuredAddress)
            Button(editProxy ? "收起" : "修改…") { editProxy.toggle() }
                .buttonStyle(.link)
                .accessibilityLabel(editProxy ? "收起监听设置" : "修改监听地址")
        }
        .foregroundStyle(Palette.secondary)
        if editProxy || errors["listenHost"] != nil || errors["listenPort"] != nil {
            ProxyFields(proxy: $draft.proxy, errors: errors)
        } else if !draft.proxy.isLoopback {
            FieldNote("本地入口无认证，可能被其他设备使用。", warning: true)
        }
    }

    private var fixedProxySettings: some View {
        let config = model.config
        let enabled = draft.usesFixedProxy(in: config)
        return VStack(alignment: .leading, spacing: 6) {
            Toggle("沿用固定代理设置", isOn: Binding(
                get: { draft.usesFixedProxy(in: config) },
                set: {
                    if draft.route.isExternal { draft.externalFixedProxy = $0 }
                    else { draft.managedFixedProxy = $0 }
                }
            ))
            .toggleStyle(.switch)
            FieldNote("开启后使用全局代理，锁定所选线路，建链超时 \(WizardDraft.fixedProxyTimeout) 秒。已有规则仍生效，回环地址、组件通信和必要的系统地址除外。")
            if !enabled {
                FieldNote("保留当前设置：\(config.policy.mode.title) · \(config.routePolicy.title) · 建链超时 \(config.limits.connectSeconds) 秒。")
            }
        }
        .frame(maxWidth: .infinity, alignment: .leading)
    }

    private var checkFields: some View {
        GroupCard {
            HStack(spacing: 0) {
                TextSetting("检查目标", field: "url", value: $draft.probes.connect.url,
                            placeholder: "https://…（可稍后填写）", literalUTF8: true, errors: errors)
                Button(editExpectation ? "收起" : "预期…") { editExpectation.toggle() }
                    .buttonStyle(.link)
                    .padding(.trailing, 16)
                    .accessibilityLabel(editExpectation ? "收起检查预期" : "设置检查预期")
            }
            if editExpectation || errors["expectedStatus"] != nil {
                Divider().padding(.horizontal, 12)
                TextSetting("预期状态码", field: "expectedStatus", value: $draft.probes.connect.expectedStatus,
                            placeholder: "200", errors: errors)
                Divider().padding(.horizontal, 12)
                TextSetting("预期正文片段", field: "expectedText", value: $draft.probes.connect.expectedText,
                                placeholder: "可选", literalUTF8: true, errors: errors)
            }
        }
    }
}
