import SwiftUI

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
        return snapshot.metrics?.routes?.first { $0.id == serviceConfig.remoteRoute?.id }
    }

    func chooseCapture(_ mode: CaptureMode) {
        guard canEdit, !showWizard, !config.proxy.isFixed, captureModes.contains(mode) else { return }
        var proposed = config
        proposed.capture.mode = mode
        if mode == .system && config.capture.serviceIDs.isEmpty || proposed.tunnelDNSRequirement != nil {
            openConsole()
            guardChanges {
                self.navigate(.settings) {
                    self.settingsTab = .capture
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

/// 接管方式、分流模式和默认出口互相独立。未授权或已中断的扩展不能靠已保存的选择显示为启用。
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
                Text(config.policy.mode.explanation)
                    .font(.callout)
                    .foregroundStyle(Palette.secondary)
                    .fixedSize(horizontal: false, vertical: true)
            }
            if model.showCaptureDetail {
                CaptureStatus()
            }
        }
    }

    @ViewBuilder private var controls: some View {
        Picker("接管方式", selection: Binding(get: { config.capture.mode }, set: { model.chooseCapture($0) })) {
            ForEach(model.captureModes) { mode in Text(mode.title).tag(mode) }
        }
        Picker("分流模式", selection: Binding(
            get: { config.policy.mode },
            set: { value in model.changeNetworkSettings { $0.policy.mode = value } }
        )) {
            ForEach(PolicyMode.allCases, id: \.self) { Text($0.title).tag($0) }
        }
    }
}
