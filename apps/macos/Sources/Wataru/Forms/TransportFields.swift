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
        .accessibilityLabel("线路类型")
    }
}

struct ForwardFields: View {
    @Binding var route: Route
    let runtime: RuntimeConfig
    let errors: [String: String]
    var includeName = false

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            if includeName || route.transport != .uu {
                GroupCard {
                    // 切换方式时保持同一个视图。空的名称框一旦重建就会抢走方式卡片的键盘焦点。
                    if includeName {
                        TextSetting("线路名称", field: "name", value: $route.name,
                                    placeholder: "输入线路名称", errors: errors)
                    }
                    if includeName && route.transport != .uu { Divider().padding(.horizontal, 12) }
                    if route.transport == .cloudflare {
                        TextSetting("Tunnel 主机名", field: "hostname", value: $route.cloudflareHost,
                                    placeholder: "edge.example.com", errors: errors)
                    } else if route.transport == .tcp {
                        TextSetting("地址", field: "dialHost", value: $route.dialHost,
                                    placeholder: "输入主机名或 IP 地址", errors: errors)
                        Divider().padding(.horizontal, 12)
                        TextSetting("端口", field: "dialPort", value: $route.dialPort,
                                    placeholder: "输入端口", errors: errors)
                    }
                }
            }
            switch route.transport {
            case .uu:
                UURouteFields(destination: $route.uu, runtime: runtime, errors: errors)
            case .cloudflare:
                FieldNote("填写已发布的 Tunnel 主机名。使用 Access 时，请先登录，授权过期后可在此重新登录。")
                CloudflareAccessButton(route: route)
            case .tcp:
                FieldNote("填写出口服务或已有端口映射的地址和端口。复用映射时，请保持原转发程序运行。")
            }
        }
    }
}
