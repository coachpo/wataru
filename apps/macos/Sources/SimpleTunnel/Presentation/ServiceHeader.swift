import SwiftUI

extension AppModel {
    var visibleState: ServiceState {
        switch phase {
        case .starting, .cancelling: .starting
        case .stopping: .stopping
        default: snapshot.state
        }
    }

    var serviceTitle: String {
        let name = "本地\(config.proxy.entryName)"
        return switch visibleState {
        case .absent: "\(name)未启动"
        case .starting: phase == .cancelling ? "正在取消启动" : snapshot.restarting ? "正在重新启动" : "正在启动\(name)"
        case .listening: config.proxy.isFixed ? "本地 TCP 入口已监听" : "\(name)运行中"
        case .stopping: "正在停止\(name)"
        case .backoff: "等待自动重启"
        case .unknown: "无法确认本地服务状态"
        case .loading: "正在读取状态"
        }
    }

    var fixedAddress: String {
        let proxy = config.proxy
        guard let port = Int(proxy.listenPort), port > 0 else { return "自动分配端口" }
        return authority(proxy.listenHost, port)
    }

    /// 线路类型只说明配置来源。使用上一轮检查的分段回执，不额外连接映射端口。
    var uuForwardSummary: String? {
        guard let route = config.selectedRoute, route.transport == .uu else { return nil }
        let tls = switch probe.status(at: .transport) {
        case .pending: "出口 TLS 未检查"
        case .checking: "正在检查出口 TLS"
        case .passed: "出口 TLS 检查通过"
        case .failed: "出口 TLS 检查失败"
        case .cancelled: "出口 TLS 检查已取消"
        case .unknown: "出口 TLS 状态未知"
        }
        return "UU 转发 \(route.dialAddress) · \(tls)"
    }

    var canStart: Bool {
        canEdit && !showWizard && config.selectedRoute != nil && config.errors.isEmpty
    }

    var needsSetup: Bool {
        config.endpoints.isEmpty || record.wizard != nil && config.routes.isEmpty
    }
}

struct ServiceHeader: View {
    @Environment(AppModel.self) private var model
    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    var compact = false

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            HStack(spacing: 9) {
                statusSymbol.accessibilityHidden(true)
                Text(model.serviceTitle)
                    .font(.system(size: compact ? 16 : 18, weight: .semibold))
                    .accessibilityAddTraits(.isHeader)
                Spacer(minLength: 4)
                switch model.visibleState {
                case .listening, .absent:
                    Toggle("本地\(model.config.proxy.entryName)", isOn: Binding(
                        get: { model.visibleState == .listening },
                        set: { enabled in
                            if enabled { model.start() } else { model.requestStop() }
                        }
                    ))
                    .labelsHidden()
                    .toggleStyle(.switch)
                    .tint(.green)
                    .disabled(model.busy || (model.snapshot.state == .absent && !model.canStart))
                case .starting where model.canCancelStart && !compact:
                    Button("取消启动", action: model.cancelStart)
                case .backoff where !compact, .starting where !compact && model.snapshot.restarting:
                    Button("停止重试") { model.requestStop() }
                default: EmptyView()
                }
            }
            if model.visibleState == .backoff {
                Text("本地服务异常退出，当前连接已中断。")
                    .foregroundStyle(Palette.secondary)
            } else if model.visibleState == .listening, let address = model.address {
                HStack(spacing: 8) {
                    Text(address)
                        .font(.system(.body, design: .monospaced))
                        .truncationMode(.middle).lineLimit(1).help(address)
                    Button { model.copyProxy(.address) } label: {
                        Image(systemName: "doc.on.doc").frame(width: 28, height: 28)
                    }
                    .buttonStyle(.plain)
                    .help("复制\(model.config.proxy.addressLabel)")
                    .accessibilityLabel("复制\(model.config.proxy.addressLabel)")
                    if !compact && !model.config.proxy.isFixed {
                        Divider().frame(height: 16)
                        Text("SOCKS5 / HTTP").foregroundStyle(Palette.secondary)
                    }
                }
            } else if model.visibleState != .unknown {
                Text("配置地址  \(model.fixedAddress)")
                    .foregroundStyle(Palette.secondary)
                    .lineLimit(1).truncationMode(.middle)
            }
            if let target = model.config.proxy.fixedTarget {
                Text("固定目标  \(target)")
                    .foregroundStyle(Palette.secondary)
                    .lineLimit(1).truncationMode(.middle).help(target)
            }
            if let summary = model.uuForwardSummary {
                Text(summary)
                    .font(.callout)
                    .foregroundStyle(Palette.secondary)
                    .lineLimit(2).truncationMode(.middle)
                    .help("\(summary)\n此处不读取 UU 进程或网络路径状态。")
            }
        }
        .frame(maxWidth: .infinity, alignment: .leading)
    }

    @ViewBuilder private var statusSymbol: some View {
        switch model.visibleState {
        case .listening, .absent:
            Circle().fill(model.visibleState == .listening ? Palette.positive : Palette.secondary)
                .frame(width: 12, height: 12)
        case .backoff:
            Image(systemName: "arrow.triangle.2.circlepath").foregroundStyle(Palette.warning)
        case .unknown:
            Image(systemName: "exclamationmark.triangle").foregroundStyle(Palette.warning)
        default:
            if reduceMotion { Image(systemName: "hourglass").foregroundStyle(Palette.accent) }
            else { ProgressView().controlSize(.small) }
        }
    }
}

struct CheckSummary: View {
    @Environment(AppModel.self) private var model
    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    var compact = false

    private var probe: ProbeController { model.probe }

    var body: some View {
        let layout = compact ? AnyLayout(VStackLayout(alignment: .leading, spacing: 12)) :
            AnyLayout(HStackLayout(spacing: 12))
        layout {
            summary.frame(maxWidth: .infinity, alignment: .leading)
            HStack(spacing: 8) { actions }.controlSize(.large)
        }
    }

    @ViewBuilder private var summary: some View {
        switch model.visibleState {
        case .listening:
            Button {
                model.openConsole()
                model.navigate(.diagnostics)
            } label: {
                HStack(alignment: .firstTextBaseline, spacing: 10) {
                    Image(systemName: probe.isRunning ? "arrow.triangle.2.circlepath" :
                            probe.passed == true ? "checkmark.circle" :
                            probe.passed == false ? "exclamationmark.triangle" : "info.circle")
                        .foregroundStyle(probe.passed == true ? Palette.positive :
                                         probe.passed == false ? Palette.warning : Palette.accent)
                    VStack(alignment: .leading, spacing: 4) {
                        HStack(spacing: 10) {
                            Text(probe.summary).fontWeight(.semibold)
                            if compact { Spacer(minLength: 0) }
                            Text([probe.timeText, probe.durationText].compactMap { $0 }.joined(separator: " · "))
                                .foregroundStyle(Palette.secondary)
                                .font(.callout.monospacedDigit())
                        }
                        if let detail = detail {
                            Text(detail)
                                .foregroundStyle(Palette.secondary)
                                .font(.callout)
                                .fixedSize(horizontal: false, vertical: true)
                        }
                    }
                }
                .frame(maxWidth: .infinity, alignment: .leading)
                .contentShape(Rectangle())
            }
            .buttonStyle(.plain).help("查看诊断详情")
        case .absent:
            Label(model.canStart ? "启动\(model.config.proxy.entryName)后即可检查链路" : "请先完成线路与入口配置", systemImage: "info.circle")
                .foregroundStyle(Palette.secondary)
        case .starting, .stopping, .loading:
            VStack(alignment: .leading, spacing: 6) {
                Text(model.visibleState == .starting && model.phase != .cancelling ?
                     "正在等待本地端口开始监听…" : model.serviceTitle)
                if !reduceMotion {
                    ProgressView().progressViewStyle(.linear)
                }
            }
        case .backoff:
            TimelineView(.periodic(from: .now, by: 1)) { context in
                let seconds = Int(ceil(model.retryDate?.timeIntervalSince(context.date) ?? 0))
                Label("\(seconds > 0 ? "\(seconds) 秒后重试" : "等待监管回执") · 第 \(model.snapshot.restartCount) 次重启",
                      systemImage: "arrow.clockwise.circle")
                    .foregroundStyle(Palette.warning)
                    .monospacedDigit()
            }
        case .unknown:
            Label("无法核实运行状态，不会重复启动。", systemImage: "questionmark.circle")
        }
    }

    private var detail: String? {
        if probe.failure?.code == "ECONNREFUSED", probe.failure?.stage == .transport,
           let route = model.config.selectedRoute {
            return "无法连接 \(route.dialAddress)"
        }
        return probe.detail
    }

    @ViewBuilder private var actions: some View {
        switch model.visibleState {
        case .absent:
            if model.canStart {
                Button(action: model.start) { actionText("启动\(model.config.proxy.entryName)") }
                    .buttonStyle(.borderedProminent)
            } else {
                Button {
                    model.openConsole()
                    if model.needsSetup { model.continueSetup() }
                    else { model.navigate(.routes) }
                } label: { actionText(model.needsSetup ? "继续配置" : "管理线路") }
            }
        case .starting where compact && model.canCancelStart:
            Button(action: model.cancelStart) { actionText("取消启动") }
        case .starting where compact && model.snapshot.restarting:
            Button { model.requestStop() } label: { actionText("停止重试") }
        case .backoff, .unknown:
            Button {
                model.openConsole()
                model.navigate(.logs)
            } label: { actionText("查看日志") }
            if model.visibleState == .unknown {
                Button(action: model.refresh) { actionText("刷新状态") }
            } else if compact {
                Button { model.requestStop() } label: { actionText("停止重试") }
            }
        case .listening:
            if probe.isRunning {
                Button(action: probe.cancel) { actionText(probe.isRetrying ? "停止重试" : "取消检查") }
            } else {
                if probe.passed == false {
                    Button {
                        model.openConsole()
                        model.navigate(.diagnostics)
                    } label: { actionText("查看诊断") }
                }
                Button(action: model.runCheck) {
                    actionText(probe.passed == false ? "重新检查" : "检查链路")
                }
                .buttonStyle(.borderedProminent)
                .disabled(!model.canProbe)
            }
        default: EmptyView()
        }
    }

    private func actionText(_ title: String) -> some View {
        Text(title).frame(maxWidth: compact ? .infinity : nil)
    }
}
