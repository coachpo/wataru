import SwiftUI

struct MenuLabel: View {
    @Environment(AppModel.self) private var model

    private var badge: String? {
        switch model.visibleState {
        case .absent: nil
        case .listening:
            model.uuSummary.status == .checking ? "circle.dotted" :
                model.uuNeedsAttention ? "exclamationmark.circle.fill" :
                model.probe.isRetrying ? "arrow.triangle.2.circlepath" :
                model.probe.passed == false ? "exclamationmark.circle.fill" : nil
        case .unknown: "questionmark.circle"
        default: "circle.dotted"
        }
    }

    var body: some View {
        let image = Self.template(dim: model.visibleState == .absent, badge: badge)
        Image(nsImage: image)
            .renderingMode(.template)
            .accessibilityLabel(["Simple Tunnel", model.serviceTitle, model.uuStatus.map { _ in "UU \(model.uuSummary.text)" },
                                 model.probe.summary].compactMap { $0 }.joined(separator: "，"))
    }

    // MenuBarExtra 需要可独立着色的模板位图；状态章占据独立的右侧槽。
    static func template(dim: Bool, badge: String?) -> NSImage {
        let size = NSSize(width: badge == nil ? 18 : 26, height: 18)
        let icon = NSImage(size: size, flipped: false) { _ in
            let mark = Bundle.tunnelAssets.image(forResource: "TunnelTemplate")!
            mark.draw(in: CGRect(x: 0, y: 0, width: 18, height: 18), from: .zero,
                      operation: .sourceOver, fraction: dim ? 0.55 : 1)
            if let badge, let symbol = NSImage(systemSymbolName: badge, accessibilityDescription: nil) {
                symbol.draw(in: CGRect(x: 18, y: 0, width: 8, height: 8))
            }
            return true
        }
        icon.isTemplate = true
        return icon
    }
}

struct TunnelMenu: View {
    @Environment(AppModel.self) private var model
    @Environment(\.dismiss) private var dismiss

    var body: some View {
        ViewThatFits(in: .vertical) {
            panel
            ScrollView { panel }
        }
        .frame(width: 340)
        .frame(maxHeight: min(660, (NSScreen.main?.visibleFrame.height ?? 700) - 24))
        .foregroundStyle(Palette.text)
        .onAppear { model.refresh() }
    }

    private var panel: some View {
        VStack(alignment: .leading, spacing: 12) {
            HStack(spacing: 10) {
                BrandIcon(size: 40)
                Text("Simple Tunnel").font(.title2.bold())
                Spacer()
                Button("设置", systemImage: "gearshape") { open(.settings) }
                    .labelStyle(.iconOnly)
                    .font(.title3)
                    .buttonStyle(.plain)
                    .frame(width: 28, height: 28)
            }
            ServiceHeader(compact: true).padding(.top, 4)
            Divider()
            routePicker
            Divider()
            if model.showWizard || model.recovery != nil || model.loadFailed {
                Button { open(nil) } label: {
                    Text(model.showWizard ? "继续配置" : "打开控制台处理").frame(maxWidth: .infinity)
                }
                .buttonStyle(.borderedProminent).controlSize(.large)
            } else {
                CheckSummary(compact: true)
            }
            if let feedback = model.toast ?? model.issue {
                Text(feedback).font(.callout).foregroundStyle(Palette.secondary)
                    .lineLimit(2).help(feedback)
            }
            Divider()
            VStack(spacing: 0) {
                if model.config.proxy.isFixed {
                    command("复制本地映射地址", "doc.on.doc") { model.copyProxy(.address) }
                        .disabled(model.address == nil)
                } else {
                    copyMenu
                }
                command("打开控制台", "terminal", "⌘O") { open(nil) }
                command("设置…", "gearshape", "⌘,") { open(.settings) }
                Divider().padding(.vertical, 6)
                command("退出控制台", "rectangle.portrait.and.arrow.right", "⌘Q") {
                    dismiss()
                    NSApp.terminate(nil)
                }
            }
        }
        .padding(16)
        .disabled(model.confirmation != nil || model.showProbeOptions)
    }

    private var routePicker: some View {
        MenuBranch { menu in
            for endpoint in model.config.endpoints {
                menu.addItem(.sectionHeader(title: endpoint.name))
                for route in model.config.routes where route.endpointID == endpoint.id {
                    let glyph = route.transport == .cloudflare ? "cloud" : route.transport == .uu ? "link" : "network"
                    let active = route.id == model.config.selectedRouteID
                    menu.addAction(route.name, glyph, subtitle: route.address,
                                   enabled: model.canEdit && !active && !model.showWizard, checked: active) {
                        dismiss()
                        model.selectRoute(route)
                    }
                }
            }
            if !model.config.endpoints.isEmpty { menu.addItem(.separator()) }
            if model.snapshot.state == .listening {
                menu.addAction("切换线路会中断当前连接。", "exclamationmark.triangle", enabled: false) {}
            }
            menu.addAction("管理线路…", "slider.horizontal.3") { open(.routes) }
        } label: {
            HStack(spacing: 8) {
                Image(systemName: "arrow.triangle.branch").foregroundStyle(Palette.accent).frame(width: 22)
                if let route = model.config.selectedRoute, let endpoint = model.config.selectedEndpoint {
                    Text(endpoint.name).lineLimit(1).layoutPriority(0.5)
                    Text("·")
                    Text(route.name).frame(maxWidth: 138, alignment: .leading).layoutPriority(1)
                } else { Text("未选择线路") }
                Spacer(minLength: 2)
                Image(systemName: "chevron.up.chevron.down").font(.callout).foregroundStyle(Palette.secondary)
            }
            .lineLimit(1).truncationMode(.middle)
            .frame(minHeight: 32).help(model.routeLabel)
        }
    }

    private var copyMenu: some View {
        MenuBranch { menu in
            if model.snapshot.state == .absent { menu.addItem(.sectionHeader(title: "配置地址，未监听")) }
            for kind in CopyKind.allCases {
                if kind == .environment { menu.addItem(.separator()) }
                let preview = model.copyValue(kind)
                menu.addAction(kind.title, kind.symbol, subtitle: kind == .environment || kind == .curl ? nil : preview,
                               enabled: preview != nil) { model.copyProxy(kind) }
            }
        } label: {
            menuRow("复制代理配置", "doc.text", symbol: "chevron.right")
        }
        .disabled(model.address == nil)
    }

    private func command(_ title: String, _ symbol: String, _ shortcut: String? = nil, action: @escaping () -> Void) -> some View {
        Button(action: action) {
            menuRow(title, symbol, shortcut: shortcut)
        }
        .buttonStyle(.plain)
    }

    private func menuRow(_ title: String, _ glyph: String, symbol: String? = nil, shortcut: String? = nil) -> some View {
        HStack(spacing: 10) {
            Image(systemName: glyph).frame(width: 22)
                .foregroundStyle(glyph == "arrow.triangle.branch" ? Palette.accent : Palette.secondary)
            Text(title).lineLimit(1).truncationMode(.middle)
            Spacer(minLength: 4)
            if let symbol { Image(systemName: symbol).font(.callout).foregroundStyle(Palette.secondary) }
            if let shortcut { Text(shortcut).foregroundStyle(Palette.secondary) }
        }
        .frame(maxWidth: .infinity, minHeight: 32)
        .contentShape(Rectangle())
        .help(title)
    }

    private func open(_ destination: Page?) {
        dismiss()
        model.openConsole()
        if let destination { model.navigate(destination) }
    }
}
