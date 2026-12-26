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
        if let client = externalClientName {
            return "外部映射：\(address) · 请在 \(client) 中查看会话状态"
        }
        switch transport {
        case .tcp: return "拨号地址：\(address)"
        case .uu: return "内置 UU：\(health?.component ?? "状态未知")"
        case .cloudflare: return "内置 cloudflared：\(health?.component ?? "状态未知") · \(address)"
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

    private var probe: ProbeController { model.probe }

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
                            statusPanel(compact: compact)
                            routeBar(compact: compact)
                            if let route = model.serviceConfig.selectedRoute, model.visibleState == .listening {
                                transportStatus(route)
                            }
                            if model.usesUU && model.visibleState == .listening {
                                UUStatusLine()
                                if let status = model.uuStatus { mappingDetails(status) }
                            }
                            if let route = model.serviceConfig.selectedRoute, route.transport == .cloudflare,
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
            .onChange(of: probe.selectedID) { expandedStage = nil }
        }
    }

    private func statusPanel(compact: Bool) -> some View {
        let finding = probe.rejectedOptions ?? probe.selectedResult?.finding(for: model.serviceConfig.selectedRoute)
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
        let route = model.serviceConfig.selectedRoute
        let symbol = route?.provider == .cloudflare ? "cloud" : route?.provider == .uu ? "link" : "network"
        let target = model.serviceConfig.proxy.fixedTarget ?? probe.selectedItem?.url ?? model.serviceConfig.probes.connect.url
        return HStack(spacing: 12) {
            Image(systemName: symbol).font(.title2).foregroundStyle(Palette.accent)
            Text(model.routeLabel)
                .font(.headline)
                .help(model.routeLabel)
            if let route {
                Text(route.transportTitle).foregroundStyle(Palette.secondary).fixedSize()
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
                FormCaption("检查详情")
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
            ForEach(ProbeStage.steps(fixed: model.serviceConfig.proxy.isFixed, managed: model.usesUU), id: \.self) { stage in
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
            Button("复制诊断报告", systemImage: "doc.on.doc") { model.copy(model.diagnosticReport) }
                .help("复制所有分项的脱敏摘要，不包括地址、设备和文件路径。")
                .disabled(probe.isRunning || (probe.request == nil && model.uuStatus == nil))
        }
        .controlSize(.large)
    }
}
