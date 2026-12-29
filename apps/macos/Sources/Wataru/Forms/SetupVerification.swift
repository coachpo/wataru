import Accessibility
import SwiftUI

extension WizardDraft {
    /// 重新进入引导时，其他线路或不同检查预期的通过记录不能用于结束本次配置。
    func matchesCheck(_ request: ProbeRequest?, snapshot: ServiceSnapshot) -> Bool {
        guard snapshot.state == .listening, snapshot.routeID == route.id, let request else { return false }
        if proxy.isFixed { return request.mode == .fixed }
        guard request.mode == .quick, let item = request.cases.first,
              let url = item.url, let status = item.expectedStatus else { return false }
        return probes.connect == ProbeTarget(url: url, expectedStatus: String(status), expectedText: item.expectedText ?? "")
    }
}

struct SetupVerification: View {
    @Environment(AppModel.self) private var model
    let compact: Bool
    let repair: (ProbeRepair) -> Void

    private var draft: WizardDraft { model.wizard }

    private var service: ServicePresentation { model.servicePresentation }
    private var showingDraft: Bool { service.context == .status }
    private var proxyConfig: ProxyConfig { showingDraft ? draft.proxy : service.config.proxy }
    private var current: Bool { showingDraft && !model.busy && model.wizardCheckIsCurrent }
    private var ready: Bool { current && model.probe.passed == true }
    private var failed: Bool { current && model.probe.passed == false }
    private var finding: ProbeFinding? { model.probe.finding(for: draft.route) }

    private var title: String {
        switch service.context {
        case .awaitingStop: return "等待停止本地服务"
        case .awaitingSave: return "等待保存配置"
        case .transition: return model.operationTitle
        case .switching: return "正在切换线路"
        case .status: break
        }
        if model.busy { return model.operationTitle }
        if ready { return draft.proxy.isFixed ? "TCP 建链成功" : "代理链路已验证" }
        if failed { return "验证未通过" }
        if current && model.probe.isRunning { return "正在验证\(draft.proxy.entryName)" }
        if current && model.probe.cancelled { return "验证已取消" }
        return "等待验证"
    }

    var body: some View {
        let height: CGFloat = compact ? 80 : 112
        TunnelArt(.arches, width: 152, height: height)
            .overlay(alignment: .bottomTrailing) {
                if ready || failed {
                    Image(systemName: ready ? "checkmark.circle.fill" : "exclamationmark.triangle.fill")
                        .font(.system(size: 36))
                        .symbolRenderingMode(.palette)
                        .foregroundStyle(Palette.group, ready ? Palette.positive : Palette.warning)
                        .accessibilityHidden(true)
                }
            }
        SetupHeading(title: title, subtitle: showingDraft ? "\(draft.endpoint.name) · \(draft.route.name)" : model.routeLabel)
            .onChange(of: model.probe.currentStage) { _, value in
                if current, let stage = value.flatMap(ProbeStage.init(rawValue:)) {
                    AccessibilityNotification.Announcement("正在检查：\(stage.title)").post()
                }
            }
            .onChange(of: title) {
                guard current, failed || ready || model.probe.cancelled else { return }
                let message = finding?.title
                AccessibilityNotification.Announcement(message.map { "\(title)：\($0)" } ?? title).post()
            }
        GroupCard {
            listener
            if model.usesUU && service.state == .listening && (!showingDraft || model.wizardListenerIsCurrent) {
                Divider().padding(.horizontal, 12)
                CheckRow("UU 连接", model.uuSummary.status, model.uuSummary.text)
                if current && model.probe.failure?.stage == .uu {
                    stage(.uu, title: "UU 检查")
                }
            }
            if current && model.probe.failure?.stage == .local {
                stage(.local, title: "本地接入")
            }
            if current && model.probe.status(at: .authentication) != .passed {
                stage(.transport, title: model.probe.repair == .identity ? "出口身份" : "TCP / TLS")
                stage(.authentication, title: "客户端认证")
            } else {
                stage(.authentication, title: "出口认证")
            }
            if proxyConfig.isFixed || (current && [.failed, .checking, .cancelled].contains(model.probe.status(at: .target))) {
                stage(.target, title: "目标连接")
            }
            if !proxyConfig.isFixed { stage(.response, title: "HTTPS 请求") }
        }
        if ready, let address = model.address {
            proxy(address)
        } else if failed, let finding {
            suggestion(finding)
        } else if current, let detail = model.probe.detail {
            FieldNote(detail, warning: failed)
        }
    }

    @ViewBuilder private var listener: some View {
        let name = "本地\(proxyConfig.entryName)"
        switch service.state {
        case .listening:
            if service.context == .awaitingStop {
                CheckRow(name, .checking, "等待停止")
            } else if service.context == .awaitingSave || model.wizardListenerIsCurrent {
                CheckRow(name, .passed, "已监听")
            } else {
                CheckRow(name, .pending, "正在运行其他配置")
            }
        case .starting:
            CheckRow(name, .checking, model.phase == .cancelling ? "正在取消启动" :
                        model.snapshot.restarting ? "正在重新启动" : "正在启动")
        case .absent: CheckRow(name, .pending, "未启动")
        case .stopping: CheckRow(name, .checking, "正在停止")
        case .backoff: CheckRow(name, .checking, "等待自动重启")
        case .loading: CheckRow(name, .checking, "正在读取状态")
        case .unknown: CheckRow(name, .unknown, "状态未知")
        }
    }

    @ViewBuilder private func stage(_ stage: ProbeStage, title: String) -> some View {
        let status: ProbeStepStatus = current ? model.probe.status(at: stage) : .pending
        Divider().padding(.horizontal, 12)
        CheckRow(title, status, value(status, stage: stage))
    }

    private func value(_ status: ProbeStepStatus, stage: ProbeStage) -> String {
        switch status {
        case .passed:
            if stage == .target, let target = draft.proxy.fixedTarget { return "\(target) · 已连接" }
            if stage == .response, let duration = model.probe.durationText,
               let host = draft.probes.connect.targetComponents?.host {
                return "\(host) · \(duration)"
            }
            return "已通过"
        case .pending: return "未执行"
        case .checking: return "检查中"
        case .cancelled: return "已取消"
        case .unknown: return "未知"
        case .failed: return finding?.title ?? "检查失败"
        }
    }

    @ViewBuilder private func proxy(_ address: String) -> some View {
        HStack {
            VStack(alignment: .leading, spacing: 4) {
                Text(draft.proxy.addressLabel).foregroundStyle(Palette.secondary)
                Text(address)
                    .font(.system(.title2, design: .monospaced, weight: .semibold))
                    .textSelection(.enabled)
            }
            Spacer()
            Button("复制地址", systemImage: "doc.on.doc") { model.copyProxy(.address) }
                .controlSize(.large)
                .fixedSize()
        }
        .padding(16)
        .background(Palette.hint, in: .rect(cornerRadius: 12))
        if draft.proxy.isFixed {
            FieldNote("直接连接上方地址，无需设置代理。本次检查不验证应用响应。")
        } else if draft.capture.mode == .manual {
            FieldNote("在应用中选择 SOCKS5 或 HTTP，填入上方地址。")
        } else {
            CaptureStatus()
            FieldNote("本次检查只验证本地入口到目标的链路，不代表系统流量已通过。")
        }
    }

    @ViewBuilder private func suggestion(_ finding: ProbeFinding) -> some View {
        HStack {
            VStack(alignment: .leading, spacing: 4) {
                Text(finding.suggestion).font(.body.weight(.medium))
                if finding.repair == .identity && model.probe.failure?.stage == .transport {
                    Text("当前证书名称：\(draft.endpoint.serverName)")
                        .foregroundStyle(Palette.secondary)
                        .lineLimit(1)
                        .truncationMode(.middle)
                        .help(draft.endpoint.serverName)
                }
            }
            Spacer(minLength: 8)
            if let destination = finding.repair {
                Button(destination.title) { repair(destination) }
                    .controlSize(.large)
                    .fixedSize()
            }
        }
        .padding(16)
        .background(Palette.caution, in: .rect(cornerRadius: 12))
    }
}

private struct CheckRow: View {
    let title: String
    let status: ProbeStepStatus
    let value: String

    init(_ title: String, _ status: ProbeStepStatus, _ value: String) {
        self.title = title
        self.status = status
        self.value = value
    }

    var body: some View {
        HStack(spacing: 12) {
            ProbeStatusIcon(status: status)
                .font(.system(size: 18))
                .frame(width: 20)
                .accessibilityHidden(true)
            Text(title).fontWeight(.semibold).fixedSize()
            Spacer(minLength: 0)
            Text(value)
                .multilineTextAlignment(.trailing)
                .foregroundStyle(status == .failed ? Palette.failure : Palette.secondary)
                .lineLimit(2)
                .truncationMode(.middle)
                .help(value)
        }
        .padding(.horizontal, 16)
        .frame(minHeight: 40)
        .accessibilityElement(children: .combine)
    }
}
