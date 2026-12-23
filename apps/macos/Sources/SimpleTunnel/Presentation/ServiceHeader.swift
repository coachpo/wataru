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
        switch visibleState {
        case .absent: "本地代理未启动"
        case .starting: phase == .cancelling ? "正在取消启动" : snapshot.restarting ? "正在重新启动" : "正在启动本地代理"
        case .listening: "本地代理运行中"
        case .stopping: "正在停止本地代理"
        case .backoff: "等待自动重启"
        case .unknown: "无法确认代理状态"
        case .loading: "正在读取状态"
        }
    }

    var fixedAddress: String {
        let proxy = config.proxy
        guard let port = Int(proxy.listenPort), port > 0 else { return "自动分配端口" }
        return authority(proxy.listenHost, port)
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
                    Toggle("本地代理", isOn: Binding(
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
                Text("本地代理异常退出，当前连接已中断。")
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
                    .help("复制应用代理地址")
                    .accessibilityLabel("复制应用代理地址")
                    if !compact {
                        Divider().frame(height: 16)
                        Text("SOCKS5 / HTTP").foregroundStyle(Palette.secondary)
                    }
                }
            } else if model.visibleState != .unknown {
                Text("配置地址  \(model.fixedAddress)")
                    .foregroundStyle(Palette.secondary)
                    .lineLimit(1).truncationMode(.middle)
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
            Label(model.canStart ? "启动代理后即可检查链路" : "请先完成线路与代理配置", systemImage: "info.circle")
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
                Button(action: model.start) { actionText("启动代理") }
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
