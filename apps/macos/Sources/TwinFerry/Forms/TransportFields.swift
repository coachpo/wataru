import SwiftUI

struct TransportMark: View {
    let kind: Transport
    var compact = false

    var body: some View {
        switch kind {
        case .cloudflare:
            TunnelArt(.cloud, width: 64, height: 39)
        case .uu:
            TunnelArt(.links, width: compact ? 48 : 60, height: compact ? 46 : 56)
        case .tcp:
            TunnelArt(.ethernet, width: compact ? 44 : 54, height: compact ? 44 : 54)
        }
    }
}

struct TransportPicker: View {
    @Binding var selection: Transport
    @FocusState private var focus: Transport?
    @Environment(\.accessibilityReduceMotion) private var reduceMotion

    var body: some View {
        HStack(spacing: 12) {
            ForEach(Transport.allCases, id: \.self) { item in
                let selected = item == selection
                Button {
                    selection = item
                } label: {
                    VStack(spacing: 6) {
                        TransportMark(kind: item)
                            .frame(height: 56)
                            .accessibilityHidden(true)
                        Text(item.title).font(.body.weight(.medium))
                    }
                    .frame(maxWidth: .infinity)
                    .padding(.vertical, 11)
                    .background(selected ? Palette.select : Palette.group, in: .rect(cornerRadius: 12))
                    .overlay {
                        RoundedRectangle(cornerRadius: 12)
                            .strokeBorder(selected ? Palette.accent : Palette.field, lineWidth: selected ? 2 : 1)
                    }
                    .overlay(alignment: .topTrailing) {
                        if selected {
                            Image(systemName: "checkmark.circle.fill")
                                .font(.title3)
                                .foregroundStyle(Palette.accent)
                                .padding(8)
                                .accessibilityHidden(true)
                        }
                    }
                    .contentShape(.rect)
                }
                .buttonStyle(.plain)
                .focused($focus, equals: item)
                .accessibilityAddTraits(selected ? .isSelected : [])
                .onMoveCommand { direction in
                    guard direction == .left || direction == .right,
                          let current = Transport.allCases.firstIndex(of: item) else { return }
                    let next = current + (direction == .left ? -1 : 1)
                    guard Transport.allCases.indices.contains(next) else { return }
                    selection = Transport.allCases[next]
                    focus = selection
                }
            }
        }
        .animation(reduceMotion ? nil : .easeInOut(duration: 0.12), value: selection)
        .accessibilityElement(children: .contain)
        .accessibilityLabel("转发方式")
    }
}

struct ForwardFields: View {
    @Binding var route: Route
    let runtime: RuntimeConfig
    let errors: [String: String]
    var includeName = false

    private var hint: String {
        if let client = route.externalClientName {
            return "请先用\(client)建立端口映射，填写映射的拨号地址和端口。运行期间请保持外部客户端开启。"
        }
        if route.transport == .cloudflare {
            return "填写发布到 Linux 出口的 Tunnel 主机名。使用 Access 时，请先在浏览器中登录，授权过期后可在此重新登录。"
        }
        return "填写 TCP 转发地址和端口；直连时填写出口服务的地址和端口。"
    }

    var body: some View {
        let managed = route.transport == .uu
        VStack(alignment: .leading, spacing: 8) {
            if route.provider != .tcp {
                Picker("\(route.provider.title) 客户端", selection: $route.isExternal) {
                    Text("内置客户端（推荐）").tag(false)
                    Text("外部客户端（已有端口映射）").tag(true)
                }
                .labelsHidden()
                .pickerStyle(.segmented)
                .controlSize(.large)
            }
            if includeName || !managed {
                GroupCard {
                    // 切换方式时保持同一个视图。空的名称框一旦重建就会抢走方式卡片的键盘焦点。
                    if includeName {
                        TextSetting("线路名称", field: "name", value: $route.name,
                                    placeholder: "输入线路名称", errors: errors)
                    }
                    if includeName && !managed { Divider().padding(.horizontal, 12) }
                    if route.transport == .cloudflare {
                        TextSetting("Tunnel 主机名", field: "hostname", value: $route.cloudflareHost,
                                    placeholder: "edge.example.com", errors: errors)
                    } else if !managed {
                        TextSetting("转发地址", field: "dialHost", value: $route.dialHost,
                                    placeholder: "输入主机名或 IP 地址", errors: errors)
                        Divider().padding(.horizontal, 12)
                        TextSetting("转发端口", field: "dialPort", value: $route.dialPort,
                                    placeholder: "输入端口", errors: errors)
                    }
                }
            }
            if managed {
                UURouteFields(destination: $route.uu, runtime: runtime, errors: errors)
            } else {
                FieldNote(hint)
                if route.transport == .cloudflare { CloudflareAccessButton(route: route) }
            }
        }
    }
}
