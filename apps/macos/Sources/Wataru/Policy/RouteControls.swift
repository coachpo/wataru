import SwiftUI

struct RoutePolicyPicker: View {
    @Environment(AppModel.self) private var model

    var body: some View {
        Picker("默认线路策略", selection: Binding(
            get: { model.serviceConfig.routePolicy },
            set: { value in model.changeNetworkSettings { $0.routePolicy = value } }
        )) {
            ForEach(RoutePolicy.allCases, id: \.self) { Text($0.title).tag($0) }
        }
        .fixedSize()
        .disabled(!model.canEdit || model.showWizard)
        .help("自动和优先模式只在同一出口内切换。锁定后不会自动换线。")
    }
}

struct RouteHealthView: View {
    @Environment(AppModel.self) private var model
    let route: Route

    var body: some View {
        if let status = model.snapshot.metrics?.routes?.first(where: { $0.id == route.id }) {
            VStack(alignment: .leading, spacing: 3) {
                Label("最近采样：\(status.summary)", systemImage: status.healthy == true ? "checkmark.circle" :
                        status.healthy == false ? "xmark.circle" : "minus.circle")
                    .foregroundStyle(status.healthy == false ? Palette.failure : Palette.secondary)
                    .help(status.summary)
                Text(status.details)
                    .foregroundStyle(Palette.secondary)
                    .help(status.details)
            }
            .font(.callout)
            .monospacedDigit()
            .accessibilityElement(children: .combine)
        } else {
            Label("暂无线路检查记录", systemImage: "minus.circle")
                .font(.callout)
                .foregroundStyle(Palette.secondary)
        }
    }
}

extension AppModel {
    var showCaptureDetail: Bool {
        capture.issue != nil || serviceConfig.capture.mode != .manual || capture.statusText != CaptureMode.manual.title
    }

    var selectedHealth: RouteHealth? {
        guard visibleState == .listening else { return nil }
        return snapshot.metrics?.routes?.first { $0.id == serviceConfig.selectedRouteID }
    }

    var lastProxyRoute: Route? {
        guard visibleState == .listening, let active = snapshot.metrics?.activeRouteID else { return nil }
        return serviceConfig.routes.first { $0.id == active }
    }

    func chooseCapture(_ mode: CaptureMode) {
        guard canEdit, !showWizard, !config.proxy.isFixed, captureModes.contains(mode) else { return }
        var proposed = config
        proposed.capture.mode = mode
        if mode == .system && config.capture.serviceIDs.isEmpty || proposed.tunnelDNSRequirement != nil {
            openConsole()
            guardChanges {
                self.navigate(.settings) {
                    self.settingsTab = .proxy
                    self.captureDraftMode = mode
                }
            }
            return
        }
        changeNetworkSettings { next in
            next.capture.mode = mode
            if !mode.usesNetworkExtension { next.capture.dnsProxy = false }
        }
    }
}

/// 接管设置与分流模式独立展示。未授权或已中断的扩展不能靠已保存的选择显示为启用。
struct NetworkSummary: View {
    @Environment(AppModel.self) private var model

    private var config: Configuration { model.serviceConfig }

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            if !config.proxy.isFixed {
                ViewThatFits(in: .horizontal) {
                    HStack(spacing: 24) { controls }.fixedSize()
                    VStack(alignment: .leading, spacing: 8) { controls }
                }
                .disabled(!model.canEdit || model.showWizard)
            } else {
                RoutePolicyPicker()
            }
            if model.showCaptureDetail {
                CaptureStatus()
            }
            if let summary = model.snapshot.metrics?.routingTitle {
                Label("当前网络：\(summary)", systemImage: "point.3.connected.trianglepath.dotted")
                    .font(.callout)
                    .foregroundStyle(Palette.secondary)
            }
            if let route = model.lastProxyRoute {
                Label("最近代理连接：\(config.routeSummary(route))", systemImage: "arrow.triangle.branch")
                    .font(.callout)
                    .foregroundStyle(Palette.secondary)
                    .lineLimit(1).truncationMode(.middle).help(config.routeSummary(route))
            }
        }
    }

    @ViewBuilder private var controls: some View {
        Picker("接管", selection: Binding(get: { config.capture.mode }, set: { model.chooseCapture($0) })) {
            ForEach(model.captureModes) { mode in Text(mode.title).tag(mode) }
        }
        Picker("分流", selection: Binding(
            get: { config.policy.mode },
            set: { value in model.changeNetworkSettings { $0.policy.mode = value } }
        )) {
            ForEach(PolicyMode.allCases, id: \.self) { Text($0.title).tag($0) }
        }
        RoutePolicyPicker()
    }
}
