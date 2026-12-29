import SwiftUI

/// 同一份只读状态供窗口和菜单展示；不能据此编辑、探测或提交候选。
struct ServicePresentation {
    enum Context { case status, transition, awaitingStop, awaitingSave, switching }

    let state: ServiceState
    let config: Configuration
    let context: Context
}

extension AppModel {
    var servicePresentation: ServicePresentation {
        // 命令结束和变更完成是两件事。控制回执丢失后，仍须标明待停止或待写回的实例。
        switch phase {
        case .starting, .cancelling:
            return ServicePresentation(state: .starting, config: record.pending?.config ?? config, context: .transition)
        case .stopping:
            return ServicePresentation(state: .stopping, config: config, context: .transition)
        case .validating, .idle, .switching: break
        }
        let context: ServicePresentation.Context = switch snapshot.state {
        case .starting, .stopping, .backoff: .transition
        case .listening where recovery == .cancelledStart: .awaitingStop
        case .listening where recovery == .writeBack: .awaitingSave
        case .listening where phase == .switching: .switching
        default: .status
        }
        return ServicePresentation(state: snapshot.state, config: config, context: context)
    }

    var visibleState: ServiceState { servicePresentation.state }
    var serviceConfig: Configuration { servicePresentation.config }
    var entryDisplayName: String {
        entries?.entries.first { $0.model === self }?.name ?? record.entryName ?? "主入口"
    }

    var operationTitle: String {
        if capture.busy { return serviceTitle }
        return phase == .validating ? "正在校验配置…" : serviceTitle
    }

    var serviceTitle: String {
        if recoveringNetworkOnly { return "正在恢复网络设置…" }
        if capture.busy { return "正在更新系统接管…" }
        let name = "本地\(serviceConfig.proxy.entryName)"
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

    // 命令暂不可用不等于服务未启动。概览、诊断和地址说明共用实际运行阶段。
    var entryWaitMessage: String? {
        if phase == .validating { return operationTitle }
        switch visibleState {
        case .absent, .listening:
            if loadFailed || (needsReload && visibleState == .absent) { return "请先重新载入本机配置" }
            if recovery != nil { return "请先处理上次变更" }
            return nil
        default: return serviceTitle
        }
    }

    var fixedAddress: String {
        let proxy = serviceConfig.proxy
        guard let port = Int(proxy.listenPort), port > 0 else { return "自动分配端口" }
        return authority(proxy.listenHost, port)
    }

    /// 外层会话此刻的状态，来自运行中的组件，不由检查结果、设备在线与否或监听状态推断。
    var uuSummary: (status: ProbeStepStatus, text: String) {
        guard usesUU else { return (.unknown, "") }
        guard let live = uuStatus else {
            return switch visibleState {
            case .listening, .starting: (.checking, "组件正在启动")
            case .backoff: (.checking, "等待组件重启")
            case .loading: (.checking, "正在读取状态")
            case .unknown: (.unknown, "状态未知")
            default: (.pending, "未启动")
            }
        }
        let problem = live.problem.flatMap(UUProblem.init(rawValue:))
        switch live.session {
        case .connected:
            let path = switch live.route {
            case .p2p: "P2P 直连"
            case .relay: "TURN 中继"
            case .unknown: "路径未知"
            }
            return (.passed, "已连接 · \(path)")
        case .waitingLogin:
            return (.failed, problem?.title ?? "需要登录")
        case .connecting, .reconnecting:
            let title = live.session == .connecting ? "正在连接" : "正在重连"
            guard let problem, problem != .connecting else { return (.checking, title) }
            return (problem == .deviceMissing ? .failed : .checking, "\(title) · \(problem.title)")
        case .unknown:
            return (.unknown, "状态未知")
        }
    }

    /// 会话连通后，映射仍可能在本地排队、等待确认或遭到被控端拒绝。
    var uuTargetProblem: UUProblem? {
        guard let live = uuStatus, live.session == .connected else { return nil }
        return live.problem.flatMap(UUProblem.init(rawValue:))
    }

    var uuNeedsAttention: Bool { uuSummary.status == .failed || uuTargetProblem != nil }

    /// 出口 TLS 与隧道认证只有链路检查能确认，注明它发生的时间。连不上隧道服务时不再沿用旧结果。
    func checkedSummary(_ stage: ProbeStage) -> (status: ProbeStepStatus, text: String) {
        if stage == .transport, let problem = uuTargetProblem { return (.failed, problem.title) }
        let probe = latestProbe
        if let summary = probe.fullSummary(at: stage) { return summary }
        let status = probe.status(at: stage)
        let text = switch status {
        case .pending: "未检查"
        case .checking: "正在检查"
        case .passed: "通过" + (probe.timeText.map { " · 检查于 \($0)" } ?? "")
        case .failed: probe.selectedResult?.finding(for: serviceConfig.remoteRoute)?.title ?? "未通过"
        case .cancelled: "检查已取消"
        case .unknown: "未知"
        }
        return (status, text)
    }

    var canStart: Bool {
        canEdit && !showWizard && config.outbound != nil && config.errors.isEmpty
    }

    var needsSetup: Bool {
        config.outbound == nil && (config.endpoints.isEmpty || record.wizard != nil)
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
                if !compact && model.visibleState == .listening, let sample = model.activity.frame.rates.last {
                    ViewThatFits(in: .horizontal) {
                        HStack(spacing: 16) {
                            Label(ActivityFormat.rate(sample.download), systemImage: "arrow.down")
                                .foregroundStyle(Palette.accent)
                                .accessibilityLabel("下载 \(ActivityFormat.rate(sample.download))")
                            Label(ActivityFormat.rate(sample.upload), systemImage: "arrow.up")
                                .foregroundStyle(Palette.positive)
                                .accessibilityLabel("上传 \(ActivityFormat.rate(sample.upload))")
                        }
                        .monospacedDigit()
                        .fixedSize()
                        Color.clear.frame(width: 0, height: 0)
                    }
                }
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
            } else if model.visibleState == .listening, let address = model.entryAddress {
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
                    .disabled(model.address == nil)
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
            if model.visibleState == .listening {
                HStack(spacing: 8) {
                    Text(model.routeLabel).lineLimit(1).truncationMode(.middle).help(model.routeLabel)
                    if let status = model.outboundStatus { OutboundStatusLabel(status: status) }
                }
                .font(.callout)
            }
            if let target = model.serviceConfig.proxy.fixedTarget {
                Text("固定目标  \(target)")
                    .foregroundStyle(Palette.secondary)
                    .lineLimit(1).truncationMode(.middle).help(target)
            }
            if model.usesUU { UUStatusLines(compact: compact) }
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

/// 四件互不代替的事：选了哪台设备、会话此刻是否连通、出口身份与隧道认证最近一次检查的结果。
private struct UUStatusLines: View {
    @Environment(AppModel.self) private var model
    let compact: Bool

    var body: some View {
        Grid(alignment: .leading, horizontalSpacing: 12, verticalSpacing: 4) {
            line("UU 设备", nil, device)
            line("UU 连接", model.uuSummary.status, model.uuSummary.text)
            if let result = model.uuStatus?.mappingHeadline {
                line("TCP 映射", model.uuTargetProblem == nil ? nil : .failed, result)
            }
            if model.visibleState == .listening && (model.selectedHealth == nil || model.latestProbe.request != nil) {
                let tls = model.checkedSummary(.transport)
                line("检查 · 出口 TLS", tls.status, tls.text)
                let auth = model.checkedSummary(.authentication)
                line("检查 · 隧道认证", auth.status, auth.text)
            }
        }
        .font(.callout)
        .padding(.top, 2)
        // 引导进行时，菜单栏面板用「继续配置」回到其中的登录，不在引导后面打开线路编辑。
        if model.uuStatus?.session == .waitingLogin && !model.showWizard {
            Button("登录 UU…") {
                model.openConsole()
                model.guardChanges { model.repairRoute() }
            }
            .controlSize(compact ? .regular : .large)
            .disabled(!model.canEdit)
        }
    }

    private var device: String {
        let label = model.serviceConfig.remoteRoute?.uu?.label ?? "未选择"
        return model.uuStatus?.deviceOnline.map { "\(label) · \($0 ? "在线" : "离线")" } ?? label
    }

    private func line(_ title: String, _ status: ProbeStepStatus?, _ value: String) -> some View {
        // 用于 GridRow 的修饰符会分别作用到每个单元格，因此由值单元格读出整行。
        GridRow {
            Text(title).foregroundStyle(Palette.secondary).fixedSize().accessibilityHidden(true)
            Text(value)
                .foregroundStyle(status == .failed ? Palette.failure : Palette.text)
                .lineLimit(1)
                .truncationMode(.middle)
                .help(value)
                .accessibilityLabel("\(title)，\(value)")
        }
    }
}

/// 诊断页只需要会话本身，身份与认证在下方的检查步骤里。
struct UUStatusLine: View {
    @Environment(AppModel.self) private var model

    var body: some View {
        let summary = model.uuSummary
        HStack(spacing: 10) {
            ProbeStatusIcon(status: summary.status).font(.system(size: 18)).frame(width: 20)
            Text("UU 连接（当前）").fontWeight(.medium)
            Spacer(minLength: 0)
            Text(summary.text)
                .foregroundStyle(summary.status == .failed ? Palette.failure : Palette.secondary)
                .lineLimit(2)
                .multilineTextAlignment(.trailing)
        }
        .padding(.horizontal, 16)
        .accessibilityElement(children: .combine)
    }
}

struct CheckSummary: View {
    @Environment(AppModel.self) private var model
    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    enum Placement { case regular, narrow, menu }
    var placement: Placement = .regular
    private var compact: Bool { placement != .regular }

    private var probe: ProbeController { model.latestProbe }

    var body: some View {
        if let message = model.entryWaitMessage, model.visibleState == .absent || model.visibleState == .listening {
            HStack(spacing: 10) {
                if model.phase == .validating {
                    if !reduceMotion { ProgressView().controlSize(.small) }
                    Text(message)
                } else {
                    Label(message, systemImage: "info.circle").foregroundStyle(Palette.secondary)
                }
            }
            .frame(maxWidth: .infinity, alignment: .leading)
        } else {
            let layout = compact ? AnyLayout(VStackLayout(alignment: .leading, spacing: 12)) :
                AnyLayout(HStackLayout(spacing: 12))
            layout {
                summary.frame(maxWidth: .infinity, alignment: .leading)
                HStack(spacing: 8) { actions }.controlSize(.large)
            }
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
                            Text(model.selectedHealth != nil && probe.idle && model.record.periodicProbeSeconds == nil
                                 ? "尚未主动检查" : model.latestProbeSummary)
                                .fontWeight(.semibold)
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
            Label(model.canStart ? "启动\(model.config.proxy.entryName)后即可检查链路" : "请先选择出口，或使用本机直连", systemImage: "info.circle")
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
        if let route = model.serviceConfig.remoteRoute, route.transport == .tcp,
           let failure = probe.failure, failure.stage == .transport || failure.stage == .uu,
           let finding = probe.finding(for: route) {
            return "\(finding.title)。\(finding.suggestion)"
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
                } label: { actionText(model.needsSetup ? "继续配置" : "管理出口") }
                .disabled(model.needsSetup && !model.canContinueSetup)
            }
        case .starting where placement == .menu && model.canCancelStart:
            Button(action: model.cancelStart) { actionText("取消启动") }
        case .starting where placement == .menu && model.snapshot.restarting:
            Button { model.requestStop() } label: { actionText("停止重试") }
        case .backoff, .unknown:
            Button {
                model.openConsole()
                model.navigate(.logs)
            } label: { actionText("查看日志") }
            if model.visibleState == .unknown {
                Button(action: model.refresh) { actionText("刷新状态") }
            } else if placement == .menu {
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
