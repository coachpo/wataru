import SwiftUI

struct MenuLabel: View {
    @Environment(AppModel.self) private var model

    private var badge: String? {
        if model.entries?.entries.contains(where: {
            $0.model !== model && ($0.model.confirmation != nil || $0.model.snapshot.restarting || $0.model.issue != nil ||
                                   $0.model.capture.issue != nil || $0.model.selectedHealth?.healthy == false ||
                                   $0.model.latestProbe.passed == false)
        }) == true { return "exclamationmark.circle.fill" }
        return switch model.visibleState {
        case .absent: nil
        case .listening:
            model.uuSummary.status == .checking ? "circle.dotted" :
                model.uuNeedsAttention || model.capture.issue != nil || model.selectedHealth?.healthy == false ? "exclamationmark.circle.fill" :
                model.probe.isRetrying ? "arrow.triangle.2.circlepath" :
                model.latestProbe.passed == false ? "exclamationmark.circle.fill" : nil
        case .unknown: "questionmark.circle"
        default: "circle.dotted"
        }
    }

    var body: some View {
        let image = Self.template(dim: model.visibleState == .absent && model.entries?.hasBackground != true, badge: badge)
        Image(nsImage: image)
            .renderingMode(.template)
            .accessibilityLabel(["Wataru", model.serviceTitle, model.uuStatus.map { _ in "UU \(model.uuSummary.text)" },
                                 model.latestProbeSummary].compactMap { $0 }.joined(separator: "，"))
    }

    // MenuBarExtra 需要可独立着色的模板位图；状态章占据独立的右侧槽。
    static func template(dim: Bool, badge: String?) -> NSImage {
        let size = NSSize(width: badge == nil ? 18 : 26, height: 18)
        let icon = NSImage(size: size, flipped: false) { _ in
            let mark = Bundle.wataruAssets.image(forResource: "WataruTemplate")!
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
        let limit = min(660, (NSScreen.main?.visibleFrame.height ?? 700) - 24)
        ViewThatFits(in: .vertical) {
            panel
            ScrollView { panel }.frame(height: limit)
        }
        .frame(width: 340)
        .frame(maxHeight: limit)
        // MenuBarExtra 会先用极小高度测量弹窗，不能让备用滚动区的最小尺寸决定窗口高度。
        .fixedSize(horizontal: false, vertical: true)
        .foregroundStyle(Palette.text)
        .onAppear { model.refresh() }
    }

    private var panel: some View {
        VStack(alignment: .leading, spacing: 12) {
            HStack(spacing: 10) {
                BrandIcon(size: 40)
                Text("Wataru").font(.title2.bold())
                Spacer()
                Button("设置", systemImage: "gearshape") { open(.settings) }
                    .disabled(!model.canNavigate)
                    .labelStyle(.iconOnly)
                    .font(.title3)
                    .buttonStyle(.plain)
                    .frame(width: 28, height: 28)
            }
            if let collection = model.entries, collection.entries.count > 1 {
                Picker("入口", selection: Binding(
                    get: { collection.selected.id },
                    set: { id in
                        if let entry = collection.entries.first(where: { $0.id == id }) {
                            collection.select(entry)
                        }
                    }
                )) {
                    ForEach(collection.entries) { entry in
                        let status = entry.model.confirmation == nil ? entry.model.serviceTitle : "待确认"
                        Text("\(entry.name) · \(status)").tag(entry.id)
                    }
                }
                .disabled(!collection.canSwitch)
            }
            ServiceHeader(compact: true).padding(.top, 4)
            Divider()
            VStack(spacing: 0) {
                routePicker
                if !model.serviceConfig.proxy.isFixed {
                    if !model.store.isAdditional { capturePicker }
                    policyPicker
                    if model.showCaptureDetail {
                        Text(model.capture.statusText)
                            .font(.callout)
                            .foregroundStyle(Palette.secondary)
                            .frame(maxWidth: .infinity, alignment: .leading)
                            .lineLimit(2)
                            .help(model.capture.issue ?? model.capture.statusText)
                    }
                }
                VStack(alignment: .leading, spacing: 3) {
                    if let summary = model.snapshot.metrics?.routingTitle {
                        Text("当前网络：\(summary)")
                    }
                    if let route = model.lastProxyRoute {
                        let name = model.serviceConfig.endpoints.first(where: { $0.id == route.endpointID })?.name
                        Text("最近代理：\(name ?? "未知出口") · \(route.name)")
                            .help(model.serviceConfig.routeSummary(route))
                    }
                }
                .font(.callout)
                .foregroundStyle(Palette.secondary)
                .frame(maxWidth: .infinity, alignment: .leading)
                .lineLimit(1).truncationMode(.middle)
            }
            Divider()
            if !model.busy && (model.showWizard || model.recovery != nil || model.loadFailed ||
                (model.needsReload && model.visibleState == .absent)) {
                Button { open(nil) } label: {
                    Text(model.showWizard ? "继续配置" : "打开控制台处理").frame(maxWidth: .infinity)
                }
                .buttonStyle(.borderedProminent).controlSize(.large)
            } else {
                CheckSummary(placement: .menu)
            }
            if let feedback = model.toast ?? model.issue {
                Text(feedback).font(.callout).foregroundStyle(Palette.secondary)
                    .lineLimit(2).help(feedback)
            }
            Divider()
            VStack(spacing: 0) {
                if model.serviceConfig.proxy.isFixed {
                    command("复制本地映射地址", "doc.on.doc") { model.copyProxy(.address) }
                        .disabled(model.address == nil)
                } else {
                    copyMenu
                }
                command("打开控制台", "terminal", "⌘O") { open(nil) }
                command("设置…", "gearshape", "⌘,") { open(.settings) }
                    .disabled(!model.canNavigate)
                Divider().padding(.vertical, 6)
                if model.visibleState == .listening || model.snapshot.restarting || model.entries?.hasBackground == true {
                    if !(model.entries?.primary.monitoringInBackground ?? model.monitoringInBackground) {
                        command("仅退出控制台，保留后台", "rectangle.portrait.and.arrow.right") {
                            dismiss()
                            model.requestQuit(keepRunning: true)
                        }
                    }
                    command((model.entries?.entries.count ?? 1) > 1 ? "停止全部入口并退出…" : "停止服务并退出…", "stop.circle") {
                        dismiss()
                        model.requestQuit(keepRunning: false)
                    }
                } else {
                    command("退出控制台", "rectangle.portrait.and.arrow.right", "⌘Q") {
                        dismiss()
                        NSApp.terminate(nil)
                    }
                }
            }
        }
        .padding(16)
        .disabled(model.confirmation != nil || model.showProbeOptions || model.editingPolicyRule)
    }

    private var routePicker: some View {
        MenuBranch { menu in
            for endpoint in model.serviceConfig.endpoints {
                menu.addItem(.sectionHeader(title: endpoint.name))
                for route in model.serviceConfig.routes where route.endpointID == endpoint.id {
                    let active = route.id == model.serviceConfig.selectedRouteID
                    menu.addAction(route.name, route.transport.symbol, subtitle: "\(route.transport.title) · \(route.address)",
                                   enabled: model.canEdit && !active && !model.showWizard, checked: active) {
                        dismiss()
                        model.selectRoute(route)
                    }
                }
            }
            if !model.serviceConfig.endpoints.isEmpty { menu.addItem(.separator()) }
            menu.addItem(.sectionHeader(title: "默认线路策略"))
            for policy in RoutePolicy.allCases {
                let selected = policy == model.serviceConfig.routePolicy
                menu.addAction(policy.title, policy == .locked ? "lock" : "arrow.triangle.branch",
                               enabled: canChange && !selected, checked: selected) {
                    dismiss()
                    model.changeNetworkSettings { $0.routePolicy = policy }
                }
            }
            menu.addItem(.separator())
            if model.visibleState == .listening {
                menu.addAction("切换线路会中断当前连接。", "exclamationmark.triangle", enabled: false) {}
            }
            menu.addAction("管理线路…", "slider.horizontal.3", enabled: model.canNavigate) { open(.routes) }
        } label: {
            HStack(spacing: 8) {
                Image(systemName: "arrow.triangle.branch").foregroundStyle(Palette.accent).frame(width: 22)
                if let route = model.serviceConfig.selectedRoute, let endpoint = model.serviceConfig.selectedEndpoint {
                    Text(endpoint.name).lineLimit(1).layoutPriority(0.5)
                    Text("·")
                    Text(route.name).frame(maxWidth: 138, alignment: .leading).layoutPriority(1)
                } else { Text("未选择线路") }
                Spacer(minLength: 2)
                Image(systemName: "chevron.up.chevron.down").font(.callout).foregroundStyle(Palette.secondary)
            }
            .lineLimit(1).truncationMode(.middle)
            .frame(minHeight: 32)
        }
        .accessibilityLabel("选择线路，\(model.routeLabel)")
        .help(model.routeLabel)
    }

    private var canChange: Bool { model.canEdit && !model.showWizard }

    private var capturePicker: some View {
        MenuBranch { menu in
            for mode in CaptureMode.allCases {
                let selected = mode == model.serviceConfig.capture.mode
                menu.addAction(mode.title, "network", enabled: canChange && !selected, checked: selected) {
                    dismiss()
                    model.chooseCapture(mode)
                }
            }
            menu.addItem(.separator())
            menu.addAction("接管设置…", "gearshape", enabled: model.canNavigate) {
                dismiss()
                model.openConsole()
                model.navigate(.settings) { model.settingsTab = .proxy }
            }
        } label: {
            menuRow("接管 · \(model.serviceConfig.capture.mode.title)", "network", symbol: "chevron.right")
        }
    }

    private var policyPicker: some View {
        MenuBranch { menu in
            for mode in PolicyMode.allCases {
                let selected = mode == model.serviceConfig.policy.mode
                menu.addAction(mode.title, "arrow.triangle.branch", enabled: canChange && !selected, checked: selected) {
                    dismiss()
                    model.changeNetworkSettings { $0.policy.mode = mode }
                }
            }
            menu.addItem(.separator())
            menu.addAction("管理分流规则…", "slider.horizontal.3", enabled: model.canNavigate) { open(.policy) }
        } label: {
            menuRow("分流 · \(model.serviceConfig.policy.mode.title)", "slider.horizontal.3", symbol: "chevron.right")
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
        .help("复制代理配置")
        .disabled(model.address == nil)
    }

    private func command(_ title: String, _ symbol: String, _ shortcut: String? = nil, action: @escaping () -> Void) -> some View {
        Button(action: action) {
            menuRow(title, symbol, shortcut: shortcut)
        }
        .buttonStyle(.plain)
        .help(title)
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
    }

    private func open(_ destination: Page?) {
        dismiss()
        model.openConsole()
        if let destination { model.navigate(destination) }
    }
}
