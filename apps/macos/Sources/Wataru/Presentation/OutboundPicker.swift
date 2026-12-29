import SwiftUI

extension OutboundStatus {
    var tint: Color {
        switch level {
        case .good: Palette.positive
        case .bad: Palette.failure
        case .attention: Palette.warning
        case .progress: Palette.accent
        case .unknown: Palette.secondary
        }
    }

    var summary: String { [text, latencyMs.map { "\($0) ms" }].compactMap { $0 }.joined(separator: " · ") }
}

struct OutboundStatusLabel: View {
    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    let status: OutboundStatus

    var body: some View {
        HStack(spacing: 6) {
            if status.level == .progress && !reduceMotion {
                ProgressView().controlSize(.mini)
            } else {
                Image(systemName: status.symbol).foregroundStyle(status.tint).accessibilityHidden(true)
            }
            Text(status.summary)
                .foregroundStyle(status.level == .bad ? Palette.failure : Palette.secondary)
                .monospacedDigit()
                .lineLimit(1)
                .truncationMode(.middle)
        }
        .help(status.summary)
        .accessibilityElement(children: .combine)
    }
}

/// 默认出口的快捷选择。Local、各出口的自动选路和每条线路都来自已保存的配置。
struct OutboundPicker: View {
    @Environment(AppModel.self) private var model

    private var config: Configuration { model.serviceConfig }

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            HStack(spacing: 10) {
                Text("默认出口").font(.title3.bold()).accessibilityAddTraits(.isHeader)
                if let status = model.outboundStatus { OutboundStatusLabel(status: status) }
                Spacer(minLength: 4)
                if model.switchTarget != nil { Button("取消切换", action: model.cancelSwitch) }
                Button("管理出口…") { model.navigate(.routes) }.disabled(!model.canNavigate)
            }
            GroupCard {
                if !config.proxy.isFixed {
                    row(.local, title: "Local", detail: "本机直连", symbol: "desktopcomputer", status: nil)
                }
                ForEach(config.endpoints) { endpoint in
                    let routes = config.routes(of: endpoint.id)
                    if !config.proxy.isFixed || endpoint.id != config.endpoints.first?.id {
                        Divider().padding(.horizontal, 12)
                    }
                    Text(endpoint.name)
                        .font(.callout.weight(.semibold))
                        .foregroundStyle(Palette.secondary)
                        .lineLimit(1).truncationMode(.middle).help("\(endpoint.name) · \(endpoint.serverName)")
                        .padding(.horizontal, 16).padding(.top, 10)
                        .accessibilityAddTraits(.isHeader)
                    if routes.isEmpty {
                        Text("还没有线路").foregroundStyle(Palette.secondary)
                            .padding(.horizontal, 16).padding(.vertical, 8)
                    } else {
                        row(.automatic(endpointID: endpoint.id), title: "自动", detail: automaticDetail(endpoint),
                            symbol: "arrow.triangle.branch", status: nil)
                        ForEach(routes) { route in
                            row(.route(id: route.id), title: route.name, detail: route.transport.title,
                                symbol: route.transport.symbol, status: model.status(of: route))
                        }
                    }
                }
                if config.endpoints.isEmpty {
                    Divider().padding(.horizontal, 12)
                    HStack {
                        Text("还没有远端出口").foregroundStyle(Palette.secondary)
                        Spacer()
                        Button("添加出口…") {
                            if model.record.wizard != nil { model.continueSetup() }
                            else { model.navigate(.routes) { model.editor = .endpoint(Endpoint()) } }
                        }
                        .disabled(!model.canEdit)
                    }
                    .padding(.horizontal, 16)
                    .frame(minHeight: 44)
                }
            }
            if model.visibleState == .listening, !config.proxy.isFixed {
                FieldNote("切换后代理地址不变，新连接使用新的出口，已有连接留在原来的路径上。")
            }
        }
    }

    private func automaticDetail(_ endpoint: Endpoint) -> String {
        guard config.outbound == .automatic(endpointID: endpoint.id), let route = model.preferredRoute else {
            return config.preference == .automatic ? "在此出口的线路之间选路" : config.preference.title
        }
        return "当前使用 \(route.name)"
    }

    private func row(_ outbound: Outbound, title: String, detail: String, symbol: String,
                     status: OutboundStatus?) -> some View {
        let active = config.outbound == outbound
        let pending = model.switchTarget != nil && model.requestedOutbound == outbound
        return Button { model.choose(outbound) } label: {
            HStack(spacing: 12) {
                Image(systemName: active ? "largecircle.fill.circle" : "circle")
                    .foregroundStyle(active ? Palette.accent : Palette.secondary)
                Image(systemName: symbol).frame(width: 20).foregroundStyle(Palette.accent)
                Text(title).fontWeight(active ? .semibold : .regular).layoutPriority(1)
                Text(detail).foregroundStyle(Palette.secondary)
                Spacer(minLength: 6)
                if pending { OutboundStatusLabel(status: .init(level: .progress, text: "正在切换")) }
                else if let status { OutboundStatusLabel(status: status) }
            }
            .lineLimit(1)
            .truncationMode(.middle)
            .padding(.horizontal, 16)
            .frame(minHeight: 38)
            .background(active ? Palette.select : .clear)
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .disabled(!model.canChoose)
        .help(config.title(of: outbound))
        .accessibilityLabel(config.title(of: outbound))
        .accessibilityValue([pending ? "正在切换" : nil, detail, status?.summary].compactMap { $0 }.joined(separator: "，"))
        .accessibilityAddTraits(active ? .isSelected : [])
    }
}

extension AppModel {
    /// 菜单栏里的同一组选择。
    func addOutbounds(to menu: NSMenu, before action: @escaping () -> Void) {
        let config = serviceConfig
        func add(_ outbound: Outbound, _ title: String, _ symbol: String, _ subtitle: String?) {
            let active = config.outbound == outbound
            menu.addAction(title, symbol, subtitle: subtitle, enabled: canChoose && !active, checked: active) {
                action()
                self.choose(outbound)
            }
        }
        if !config.proxy.isFixed { add(.local, "Local", "desktopcomputer", "本机直连") }
        for endpoint in config.endpoints {
            let routes = config.routes(of: endpoint.id)
            guard !routes.isEmpty else { continue }
            menu.addItem(.sectionHeader(title: endpoint.name))
            add(.automatic(endpointID: endpoint.id), "自动", "arrow.triangle.branch", "在此出口的线路之间选路")
            for route in routes {
                add(.route(id: route.id), route.name, route.transport.symbol,
                    "\(route.transport.title) · \(status(of: route).summary)")
            }
        }
    }
}
