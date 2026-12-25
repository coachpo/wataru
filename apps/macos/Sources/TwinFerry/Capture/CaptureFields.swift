import SwiftUI

struct CaptureFields: View {
    @Environment(AppModel.self) private var model
    @Binding var profile: CaptureProfile
    @Binding var bypass: [String]
    @State private var choices: [ProxyServiceChoice] = []
    @State private var serviceError: String?
    @State private var bypassText = ""

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            FormCaption("接管方式")
            Picker("接管方式", selection: $profile.mode) {
                ForEach(model.captureModes) { mode in Text(mode.title).tag(mode) }
            }
            .labelsHidden()
            .pickerStyle(.segmented)
            .controlSize(.large)
            .onChange(of: profile.mode) { _, mode in
                if !mode.usesNetworkExtension { profile.dnsProxy = false }
            }
            switch profile.mode {
            case .manual:
                FieldNote(model.store.isAdditional ? "将代理地址填入应用。只有主入口可接管系统网络。" :
                          "将代理地址填入应用。不会修改系统代理、路由或 DNS。")
            case .system:
                systemFields
            case .transparent:
                FieldNote("透明代理本身不接管 DNS。关闭独立 DNS 代理时，应用可能先在本地查询域名。")
            case .tun:
                tunnelFields
            }
            if profile.mode.usesNetworkExtension {
                Toggle("同时启用独立的 DNS 代理", isOn: $profile.dnsProxy)
                if profile.mode == .tun {
                    FieldNote("UU、Cloudflare 或使用域名拨号的通用 TCP 需要此项，避免恢复连接时依赖中断的隧道。纯 IP 通用 TCP 可不选，沿用隧道 DNS。")
                }
                FieldNote("启用后会停用其他应用的 DNS 代理，停止后需自行重新启用。", warning: true)
                FieldNote("需要已签名并具备网络扩展能力的应用，首次启用时请在系统设置中批准。")
            }
            if let message = profile.validationError {
                FieldNote(message, warning: true)
            }
        }
        .id("capture")
    }

    private var systemFields: some View {
        VStack(alignment: .leading, spacing: 8) {
            HStack {
                Text("网络服务").fontWeight(.medium)
                Spacer()
                Button("刷新服务", action: refreshServices).buttonStyle(.link)
            }
            ForEach(choices) { service in
                Toggle(service.name, isOn: selected(service.id))
                    .help(service.id)
            }
            ForEach(profile.serviceIDs.filter { id in !choices.contains { $0.id == id } }, id: \.self) { id in
                Toggle("当前不可用：\(id)", isOn: selected(id))
                    .lineLimit(1)
                    .truncationMode(.middle)
            }
            if let serviceError { FieldNote(serviceError, warning: true) }
            FieldNote("仅修改所选服务的 HTTP、HTTPS 和 SOCKS 代理，暂时关闭自动发现与 PAC。原有代理例外仍然生效。")
        }
        .onAppear(perform: refreshServices)
    }

    private func selected(_ id: String) -> Binding<Bool> {
        Binding {
            profile.serviceIDs.contains(id)
        } set: { enabled in
            profile.serviceIDs.removeAll { $0 == id }
            if enabled { profile.serviceIDs.append(id) }
        }
    }

    private func refreshServices() {
        do {
            choices = try SystemProxyPreferences.services()
            serviceError = choices.isEmpty ? "当前网络位置没有可配置的服务。" : nil
        } catch {
            serviceError = error.localizedDescription
        }
    }

    private var tunnelFields: some View {
        VStack(alignment: .leading, spacing: 8) {
            HStack {
                Text("MTU")
                TextField("MTU", value: $profile.mtu, format: .number.grouping(.never))
                    .labelsHidden()
                    .frame(width: 82)
                Text("字节").foregroundStyle(.secondary)
            }
            TextField("额外排除的 IP 或 CIDR", text: $bypassText,
                      prompt: Text("192.0.2.1, 2001:db8::/64"), axis: .vertical)
                .lineLimit(1...4)
                .onAppear { bypassText = bypass.joined(separator: ", ") }
                .onChange(of: bypassText) { _, value in
                    bypass = value.split { $0.isWhitespace || $0 == "," || $0 == "，" }.map(String.init)
                }
            FieldNote("用逗号分隔。UU 信令、P2P、TURN、Cloudflare 和引导 DNS 的实际端点必须在隧道外；请核对动态地址。")
            FieldNote("TUN 依据 IP 路由接管双栈流量；按应用分流请选择透明代理。启用后可能停用其他企业 VPN。")
        }
    }
}
