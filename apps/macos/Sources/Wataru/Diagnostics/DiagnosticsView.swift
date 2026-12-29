import SwiftUI

extension RouteHealth {
    // UDP/IP 来自协议能力协商；普通 TCP 目标的检查结果不能证明它们可用。
    var capabilitySummary: String {
        let datagram = udp.map { $0 ? "支持 UDP" : "不支持 UDP" } ?? "UDP 未确认"
        let packet = ip.map { $0 ? "支持 IP 隧道" : "不支持 IP 隧道" } ?? "IP 隧道未确认"
        return "\(datagram) · \(packet)"
    }
}

extension Route {
    func diagnosticCarrier(_ health: RouteHealth?) -> String {
        switch transport {
        case .tcp: return "拨号地址：\(address)"
        case .uu: return "UU 组件：\(health?.component ?? "状态未知")"
        case .cloudflare: return "cloudflared：\(health?.component ?? "状态未知") · \(address)"
        }
    }
}

extension AppModel {
    var newCheckHint: String {
        if let entryWaitMessage { return entryWaitMessage }
        if visibleState == .absent {
            return serviceConfig.proxy.isFixed ? "请先启动本地 TCP 映射。" : "请先确认本地代理已启动并正在监听。"
        }
        if serviceConfig.proxy.isFixed { return "只检查隧道认证和固定目标的 TCP 连接，不发送业务数据。" }
        return serviceConfig.probes.error == nil ? "检查只验证所选线路；实际业务路径请看「连接」。" : "请先在检查选项中指定目标网址。"
    }
}

struct DiagnosticsView: View {
    @Environment(AppModel.self) private var model
    @State private var expandedStage: ProbeStage?
    @State private var showingManual = false

    private var probe: ProbeController {
        if model.probe.isRunning || (showingManual && model.probe.request != nil) { return model.probe }
        return model.periodicProbe.result ?? model.probe
    }

    var body: some View {
        ConsolePage("诊断") {
            if probe.isRunning {
                Button(probe.isRetrying ? "停止重试" : "取消检查") { probe.cancel() }
                    .controlSize(.large)
            } else {
                Button(probe.request == nil ? "检查链路" : "重新检查") { model.runCheck() }
                    .buttonStyle(.borderedProminent)
                    .controlSize(.large)
                    .disabled(!model.canProbe)
            }
            Button("刷新状态", systemImage: "arrow.clockwise") { model.refresh() }
                .labelStyle(.iconOnly)
                .buttonBorderShape(.circle)
                .controlSize(.large)
                .help("仅刷新本地状态")
                .disabled(model.busy || model.isRefreshing)
            if !model.serviceConfig.proxy.isFixed {
                Button("检查选项", systemImage: "ellipsis") { model.showProbeOptions = true }
                    .labelStyle(.iconOnly)
                    .buttonBorderShape(.circle)
                    .controlSize(.large)
                    .disabled(model.busy || probe.isRunning)
                    .help("检查选项")
            }
        } content: {
            GeometryReader { bounds in
                let compact = bounds.size.height < 500
                VStack(spacing: 12) {
                    ScrollView {
                        VStack(alignment: .leading, spacing: compact ? 8 : 16) {
                            if model.periodicProbe.result != nil && model.probe.request != nil && !model.probe.isRunning {
                                Picker("检查记录", selection: $showingManual) {
                                    Text("最近定时检查").tag(false)
                                    Text("最近手动检查").tag(true)
                                }
                                .pickerStyle(.segmented)
                                .labelsHidden()
                            }
                            statusPanel(compact: compact)
                            routeBar(compact: compact)
                            periodicControls
                            if let route = model.serviceConfig.remoteRoute, model.visibleState == .listening {
                                transportStatus(route)
                            }
                            if model.usesUU && model.visibleState == .listening {
                                UUStatusLine()
                                if let status = model.uuStatus { mappingDetails(status) }
                            }
                            if let route = model.serviceConfig.remoteRoute, route.transport == .cloudflare,
                               model.visibleState == .listening {
                                CloudflareStatus(route: route)
                            }
                            if let request = probe.request, request.mode == .full {
                                caseSelector(request)
                            }
                            steps(compact: compact)
                        }
                        .padding(2)
                    }
                    .scrollBounceBehavior(.basedOnSize)
                    actions
                }
            }
            .onChange(of: model.probe.request?.probeID, initial: true) { _, id in
                // 开始手动诊断后保持用户正在阅读的结果，不让后台回执切走分项。
                showingManual = id != nil && model.latestProbe === model.probe
            }
            .onChange(of: probe.selectedID) { expandedStage = nil }
        }
    }

    private var periodicControls: some View {
        let config = model.serviceConfig
        let enabled = model.record.periodicProbeSeconds != nil
        return HStack(spacing: 12) {
            Toggle("定时检查链路", isOn: Binding(
                get: { model.record.periodicProbeSeconds != nil },
                set: { model.setPeriodicProbe(seconds: $0 ? PeriodicProbe.defaultSeconds : nil) }
            ))
            .toggleStyle(.switch)
            .disabled(!enabled && !config.hasPeriodicTarget)
            if enabled {
                Picker("检查间隔", selection: Binding(
                    get: { model.record.periodicProbeSeconds ?? PeriodicProbe.defaultSeconds },
                    set: { model.setPeriodicProbe(seconds: $0) }
                )) {
                    ForEach(PeriodicProbe.intervals, id: \.self) { seconds in
                        Text("\(seconds) 秒").tag(seconds)
                    }
                }
                .fixedSize()
            }
            Spacer(minLength: 0)
            Group {
                if config.proxy.isFixed {
                    Text("只连接固定 TCP 目标")
                } else if !config.hasPeriodicTarget {
                    Text("先在检查选项中设置 HTTPS 目标")
                } else if probe.request?.mode == .full && probe.selectedItem?.protocol != .connect {
                    Text("CONNECT · \(config.probeAddress)").lineLimit(1).truncationMode(.middle)
                        .help(config.probeAddress)
                } else {
                    Text("仅通过 CONNECT 检查 HTTPS 目标")
                }
            }
            .font(.callout)
            .foregroundStyle(Palette.secondary)
        }
        .padding(.horizontal, 16)
        .disabled(!model.canEdit || model.record.pending != nil)
    }

    private func statusPanel(compact: Bool) -> some View {
        let finding = probe.rejectedOptions ?? probe.selectedResult?.finding(for: model.serviceConfig.remoteRoute)
        let caution = !probe.isRunning && (finding != nil || probe.passed == false)
        let symbol = caution ? "exclamationmark.triangle" : probe.passed == true ? "checkmark.circle" : "info.circle"
        let tint = caution ? Palette.warning : probe.passed == true ? Palette.positive : Palette.accent
        return HStack(spacing: 14) {
            if probe.isRunning {
                ProbeStatusIcon(status: .checking).font(.title2)
            } else {
                Image(systemName: symbol).font(.system(size: 26, weight: .medium))
                    .foregroundStyle(tint)
                    .accessibilityHidden(true)
            }
            VStack(alignment: .leading, spacing: 3) {
                Text(probe.isRunning ? probe.summary : finding?.title ?? probe.summary)
                    .font(.title3.bold())
                Text(suggestion(for: finding))
                    .foregroundStyle(Palette.secondary)
                    .fixedSize(horizontal: false, vertical: true)
            }
            .accessibilityElement(children: .combine)
            Spacer(minLength: 0)
            if !probe.isRunning && !model.busy && model.recovery == nil {
                VStack {
                    if let action = finding?.repair {
                        Button(action.title) { repair(action) }
                    } else if model.serviceConfig.proxy.isFixed {
                        Button("修改入口设置") { model.repairProxy() }
                    } else if probe.request == nil {
                        Button("检查选项") { model.showProbeOptions = true }
                    }
                    if probe.canReview {
                        Button("自动复检…") { model.showProbeOptions = true }.disabled(!model.canProbe)
                    }
                }
            }
        }
        .padding(.horizontal, 16)
        .padding(.vertical, compact ? 8 : 12)
        .frame(minHeight: compact ? 58 : 72)
        .background(caution ? Palette.caution : Palette.group, in: .rect(cornerRadius: 12))
        .overlay {
            RoundedRectangle(cornerRadius: 12).strokeBorder(caution ? tint.opacity(0.55) : Palette.stroke)
                .allowsHitTesting(false)
        }
    }

    private func suggestion(for finding: ProbeFinding?) -> String {
        if probe.isRunning { return probe.detail ?? "正在等待本地入口。" }
        if let finding { return finding.suggestion }
        if probe.failure != nil && probe.selectedResult?.outcome == .succeeded {
            return "当前分项已通过，另有分项未通过。"
        }
        if let detail = probe.detail { return detail }
        if probe.cancelled { return "检查已结束，未停止本地服务。" }
        if probe.passed == true {
            return model.serviceConfig.proxy.isFixed ? "出口已接通固定目标。未发送业务数据，未验证应用响应。" : "本次请求收到预期响应。"
        }
        return model.newCheckHint
    }

    private func routeBar(compact: Bool) -> some View {
        let route = model.serviceConfig.remoteRoute
        let target = model.serviceConfig.proxy.fixedTarget ?? probe.selectedItem?.url ?? model.serviceConfig.probes.connect.url
        return HStack(spacing: 12) {
            Image(systemName: route?.transport.symbol ?? "network").font(.title2).foregroundStyle(Palette.accent)
            Text(model.routeLabel)
                .font(.headline)
                .help(model.routeLabel)
            if let route {
                Text(route.transport.title).foregroundStyle(Palette.secondary).fixedSize()
                    .textSelection(.enabled)
            }
            Spacer(minLength: 0)
            Text(target.isEmpty ? "未设置检查目标" : target)
                .foregroundStyle(Palette.secondary)
                .help(target)
                .textSelection(.enabled)
        }
        .lineLimit(1)
        .truncationMode(.middle)
        .frame(minHeight: compact ? 40 : 46)
        .padding(.horizontal, 16)
        .background(Palette.hint, in: .rect(cornerRadius: 12))
        .overlay {
            RoundedRectangle(cornerRadius: 12).strokeBorder(Palette.stroke).allowsHitTesting(false)
        }
    }

    private func transportStatus(_ route: Route) -> some View {
        let health = model.selectedHealth
        return VStack(alignment: .leading, spacing: 4) {
            Text(route.diagnosticCarrier(health))
            if route.transport == .uu, model.uuStatus?.problem == UUProblem.negotiationFailed.rawValue,
               probe.selectedResult?.code != UUProblem.negotiationFailed.rawValue {
                Text(UUProblem.negotiationFailed.suggestion)
            }
            if let health {
                Text("出口能力：\(health.capabilitySummary)")
            }
        }
        .frame(maxWidth: .infinity, alignment: .leading)
        .font(.callout)
        .foregroundStyle(Palette.secondary)
        .fixedSize(horizontal: false, vertical: true)
        .textSelection(.enabled)
    }

    @ViewBuilder private func mappingDetails(_ status: UUStatus) -> some View {
        let lines = status.mappingLines
        VStack(alignment: .leading, spacing: 6) {
            if let headline = status.mappingHeadline {
                Text("TCP 映射：\(headline)")
                    .foregroundStyle(model.uuTargetProblem == nil ? Palette.text : Palette.failure)
                    .textSelection(.enabled)
                if let advice = status.mappingAdvice {
                    Text(advice).foregroundStyle(Palette.secondary).textSelection(.enabled)
                }
            }
            if !lines.isEmpty {
                DisclosureGroup("通道与映射统计") {
                    VStack(alignment: .leading, spacing: 4) {
                        ForEach(lines, id: \.self) { line in Text(line) }
                    }
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .foregroundStyle(Palette.secondary)
                    .textSelection(.enabled)
                    .monospacedDigit()
                }
            }
        }
        .font(.callout)
        .padding(.horizontal, 16)
    }

    private func caseSelector(_ request: ProbeRequest) -> some View {
        let selection = Binding(get: { probe.selectedItem?.id ?? "" }, set: { probe.selectedID = $0 })
        return HStack(spacing: 10) {
            Picker("检查方式", selection: selection) {
                ForEach(request.cases) { item in
                    Text("\(item.protocol.title) · \(probe.caseLabel(item))").tag(item.id)
                }
            }
            .labelsHidden()
            .pickerStyle(.segmented)
            Text("\(probe.passedCount) / \(request.cases.count) 通过").monospacedDigit()
                .foregroundStyle(Palette.secondary)
        }
    }

    private func steps(compact: Bool) -> some View {
        VStack(spacing: 0) {
            HStack {
                FormCaption(probe === model.probe ? "检查详情" : "定时检查详情")
                Spacer()
                let result = probe.selectedResult
                let method = probe.selectedItem?.protocol.title
                Text([method, result?.timeText, result?.durationText].compactMap { $0 }.joined(separator: " · "))
                    .foregroundStyle(Palette.secondary)
                    .monospacedDigit()
                    .lineLimit(1)
            }
            .padding(.bottom, 10)
            Divider()
            ForEach(ProbeStage.steps(fixed: model.serviceConfig.proxy.isFixed, usesUU: model.usesUU,
                                     direct: model.serviceConfig.usesLocal), id: \.self) { stage in
                ProbeStepRow(stage: stage, compact: compact, status: probe.status(at: stage), result: probe.selectedResult,
                             item: probe.selectedItem, expanded: $expandedStage, repair: repair)
            }
        }
    }

    private func repair(_ kind: ProbeRepair) {
        switch kind {
        case .route, .account: model.repairRoute()
        case .identity: model.repairIdentity()
        case .proxy: model.repairProxy()
        case .target: model.showProbeOptions = true
        }
    }

    private var actions: some View {
        HStack(spacing: 12) {
            Spacer()
            Button("查看相关日志", systemImage: "doc.text") {
                model.showLogs(probeID: probe.request?.probeID, caseID: probe.selectedID)
            }
            .disabled(!model.canNavigate || probe.selectedResult == nil)
            Button("复制诊断报告", systemImage: "doc.on.doc") { model.copy(model.diagnosticReport(for: probe)) }
                .help("复制所有分项的脱敏摘要，不包括地址、设备和文件路径。")
                .disabled(probe.isRunning || (probe.request == nil && model.uuStatus == nil))
        }
        .controlSize(.large)
    }
}
