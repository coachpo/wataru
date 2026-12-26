import SwiftUI

struct OverviewView: View {
    @Environment(AppModel.self) private var model
    @State private var showAllEntries = true

    var body: some View {
        ConsolePage("概览") {
            Button("刷新状态", systemImage: "arrow.clockwise") { model.refresh() }
                .labelStyle(.iconOnly)
                .buttonBorderShape(.circle)
                .help("刷新本地状态，不检查线路")
                .disabled(model.busy || model.isRefreshing)
            Menu {
                Button("管理线路…") { model.navigate(.routes) }
                if !model.serviceConfig.proxy.isFixed {
                    Button("检查选项…") { model.showProbeOptions = true }
                        .disabled(model.busy || model.probe.isRunning)
                }
                Button("打开日志") { model.navigate(.logs) }
            } label: {
                Image(systemName: "ellipsis")
            }
            .menuIndicator(.hidden)
            .buttonBorderShape(.circle)
            .controlSize(.large)
            .help("更多操作")
            .accessibilityLabel("更多操作")
            .disabled(!model.canNavigate)
        } content: {
            GeometryReader { geo in
                ScrollView {
                    VStack(alignment: .leading, spacing: 20) {
                        ServiceHeader()
                        if model.record.wizard != nil && model.config.selectedRoute != nil {
                            Button("继续配置…", action: model.continueSetup)
                                .disabled(!model.canContinueSetup)
                            PendingEditNote()
                        }
                        if model.serviceConfig.selectedRoute == nil {
                            ContentUnavailableView("尚未选择线路", systemImage: "arrow.triangle.branch",
                                                   description: Text("配置出口和线路后，即可启动本地入口。"))
                            CheckSummary()
                        } else {
                            NetworkSummary()
                            path(narrow: geo.size.width < 540)
                        }
                        statistics(narrow: geo.size.width < 420)
                        Divider()
                        recentEvents
                    }
                    .padding(2)
                }
                .scrollBounceBehavior(.basedOnSize)
            }
        }
    }

    private func path(narrow: Bool) -> some View {
        let warning = model.latestProbe.passed == false || model.visibleState == .backoff ||
            model.uuNeedsAttention || model.selectedHealth?.healthy == false
        return VStack(spacing: 0) {
            HStack(spacing: 12) {
                VStack(alignment: .leading, spacing: 5) {
                    Text("检查线路 · \(model.routeLabel)")
                        .font(.headline)
                        .lineLimit(1).truncationMode(.middle)
                        .help(model.routeLabel)
                    if let route = model.serviceConfig.selectedRoute {
                        RouteHealthView(route: route)
                        if route.transport == .cloudflare {
                            CloudflareStatus(route: route)
                        }
                    }
                }
                Spacer()
                Menu("切换线路") {
                    ForEach(model.serviceConfig.endpoints) { endpoint in
                        Section(endpoint.name) {
                            ForEach(model.serviceConfig.routes.filter { $0.endpointID == endpoint.id }) { route in
                                Button("\(route.name) · \(route.transport.title)") { model.selectRoute(route) }
                                    .disabled(model.serviceConfig.selectedRouteID == route.id)
                            }
                        }
                    }
                    Divider()
                    Button("管理线路…") { model.navigate(.routes) }
                }
                .disabled(!model.canEdit)
                .fixedSize()
            }
            .padding(.horizontal, 12).padding(.top, 12)
            TunnelPath(vertical: narrow)
                .padding(.horizontal, 12)
                .padding(.vertical, 16)
            Divider()
            CheckSummary(placement: narrow ? .narrow : .regular)
                .padding(12)
                .background(warning ? Palette.caution : .clear)
        }
        .background(Palette.hint, in: .rect(cornerRadius: 12))
        .clipShape(.rect(cornerRadius: 12))
        .overlay {
            RoundedRectangle(cornerRadius: 12).strokeBorder(Palette.stroke).allowsHitTesting(false)
        }
    }

    private func statistics(narrow: Bool) -> some View {
        let metrics = model.snapshot.metrics
        let collection = model.entries
        let multiple = (collection?.entries.count ?? 0) > 1 || collection?.localTun.ownsCapture == true
        let global = multiple && showAllEntries
        let summary = global ? collection?.center.summary : nil
        let samples = global ? collection?.center.rates ?? [] : model.activity.frame.rates
        let layout = narrow ? AnyLayout(VStackLayout(alignment: .leading)) : AnyLayout(HStackLayout(spacing: 20))
        return VStack(alignment: .leading, spacing: 12) {
            HStack {
                Text("运行概况").font(.title3.bold())
                if !global && model.visibleState == .listening && metrics == nil {
                    Text("指标不可用").foregroundStyle(Palette.secondary)
                }
                if multiple {
                    Spacer()
                    Picker("统计范围", selection: $showAllEntries) {
                        Text("全部入口").tag(true)
                        Text("当前入口").tag(false)
                    }
                    .labelsHidden()
                    .pickerStyle(.segmented)
                    .fixedSize()
                }
            }
            if let collection {
                let active = collection.entries.count { $0.model.snapshot.state == .listening }
                HStack {
                    if multiple {
                        Text("监听中 \(active) / \(collection.entries.count)").monospacedDigit().fixedSize()
                        Spacer()
                    }
                    Text(collection.localTun.status).lineLimit(2).help(collection.localTun.status)
                }
                .foregroundStyle(Palette.secondary)
            }
            layout {
                stat("活跃连接", "link", (summary?.total.activeCount ?? metrics?.activeCount).map(String.init))
                Divider()
                stat(global ? "累计上传" : "本次上传", "square.and.arrow.up",
                     (summary?.total.upBytes ?? metrics?.upBytes).map(ActivityFormat.bytes))
                Divider()
                stat(global ? "累计下载" : "本次下载", "square.and.arrow.down",
                     (summary?.total.downBytes ?? metrics?.downBytes).map(ActivityFormat.bytes))
            }
            if global || model.visibleState == .listening {
                HStack(spacing: 18) {
                    RateGraph(samples: samples, upload: false, compact: true)
                    RateGraph(samples: samples, upload: true, compact: true)
                }
                GroupCard {
                    let direct = summary?.traffic(for: "direct")
                    let proxy = summary?.traffic(for: "proxy")
                    totals("直连", up: direct?.upBytes ?? metrics?.directUpBytes,
                           down: direct?.downBytes ?? metrics?.directDownBytes)
                    Divider().padding(.horizontal, 12)
                    totals("代理", up: proxy?.upBytes ?? metrics?.proxyUpBytes,
                           down: proxy?.downBytes ?? metrics?.proxyDownBytes)
                }
                if let summary {
                    Text(summary.total.partial ? "本次工作区采样累计 · 速率仅含可比较的样本" : "本次工作区采样累计")
                        .font(.callout).foregroundStyle(Palette.secondary)
                }
            }
        }
    }

    private func totals(_ label: String, up: Int?, down: Int?) -> some View {
        HStack(spacing: 14) {
            Text(label).fontWeight(.medium)
            Spacer()
            Label(up.map(ActivityFormat.bytes) ?? "—", systemImage: "arrow.up")
                .accessibilityLabel("上传 \(up.map(ActivityFormat.bytes) ?? "未知")")
            Label(down.map(ActivityFormat.bytes) ?? "—", systemImage: "arrow.down")
                .accessibilityLabel("下载 \(down.map(ActivityFormat.bytes) ?? "未知")")
        }
        .monospacedDigit()
        .padding(.horizontal, 14)
        .frame(minHeight: 36)
        .accessibilityElement(children: .combine)
    }

    private func stat(_ label: String, _ symbol: String, _ value: String?) -> some View {
        VStack(alignment: .leading, spacing: 6) {
            Label { Text(label).foregroundStyle(Palette.secondary) }
                icon: { Image(systemName: symbol).foregroundStyle(Palette.accent) }
            Text(value ?? "—")
                .font(.system(size: 26, weight: .semibold)).monospacedDigit()
                .lineLimit(1).minimumScaleFactor(0.7)
        }
        .frame(maxWidth: .infinity, alignment: .leading)
        .accessibilityElement(children: .combine)
    }

    private var recentEvents: some View {
        VStack(alignment: .leading, spacing: 4) {
            Text("最近事件").font(.title3.bold()).padding(.bottom, 6)
            if model.activity.recent.isEmpty {
                Text("暂无记录").foregroundStyle(Palette.secondary)
            }
            ForEach(model.activity.recent.prefix(2)) { event in
                Button {
                    model.navigate(.logs) { model.activity.showLog(event) }
                } label: {
                    HStack(spacing: 12) {
                        Text(event.localTime).monospacedDigit().foregroundStyle(Palette.secondary)
                        let success = event.kind == "service.listening" || event.kind == "probe.succeeded"
                        Image(systemName: event.level == "ERROR" ? "xmark.circle" :
                              event.level == "WARN" ? "exclamationmark.triangle" : success ? "checkmark.circle" : "info.circle")
                            .foregroundStyle(event.level == "ERROR" ? Palette.failure :
                                             event.level == "WARN" ? Palette.warning : success ? Palette.positive : Palette.accent)
                        Text(event.displayMessage).lineLimit(1)
                        Spacer()
                    }
                    .frame(minHeight: 28)
                    .contentShape(Rectangle())
                }
                .buttonStyle(.plain)
                .disabled(!model.canNavigate)
                Divider()
            }
        }
    }
}

private struct TunnelPath: View {
    @Environment(AppModel.self) private var model
    let vertical: Bool

    private var stageIndex: Int {
        guard model.visibleState == .listening else { return -1 }
        // 外层会话断开或连不上隧道服务后，此前的检查结果不能继续点亮整条路径。
        if model.usesUU && model.uuStatus?.session != .connected { return 0 }
        if model.selectedHealth?.healthy == false { return model.usesUU ? 1 : 0 }
        if model.uuTargetProblem != nil { return 1 }
        if model.latestProbe.passed == true { return 3 }
        switch model.latestProbe.currentStage ?? model.latestProbe.failureStage {
        case "RESPONSE": return 3
        case "OPEN/RESULT", "AUTH": return 2
        default: return model.usesUU ? 1 : 0
        }
    }

    var body: some View {
        let config = model.serviceConfig
        let route = config.selectedRoute
        let layout = vertical ? AnyLayout(VStackLayout(alignment: .leading, spacing: 0)) :
            AnyLayout(HStackLayout(spacing: 0))
        layout {
            node(.laptop, "本机\(config.proxy.entryName)", 112, 0)
            connector(1)
            node(route?.transport.artwork ?? .ethernet, route?.transport.title ?? "未选择线路", 100, 1)
            connector(2)
            node(.mini, config.selectedEndpoint?.name ?? "出口", 106, 2)
            connector(3)
            node(.globe, config.proxy.isFixed ? "目标服务" : "目标网站", 70, 3)
        }
        .frame(maxWidth: .infinity)
    }

    private func node(_ art: Artwork, _ title: String, _ width: CGFloat, _ index: Int) -> some View {
        let layout = vertical ? AnyLayout(HStackLayout(spacing: 16)) : AnyLayout(VStackLayout(spacing: 6))
        return layout {
            TunnelArt(art, width: vertical ? 56 : width, height: vertical ? 34 : 72)
                .saturation(index <= stageIndex || (index == 0 && model.visibleState == .starting) ? 1 : 0)
                .opacity(index <= stageIndex ? 1 : 0.6)
                .frame(width: vertical ? 64 : nil, height: vertical ? 40 : 80)
            Text(title)
                .fontWeight(.semibold)
                .lineLimit(1).truncationMode(.middle).help(title)
        }
        .frame(width: vertical ? nil : 112, alignment: vertical ? .leading : .center)
    }

    private func connector(_ number: Int) -> some View {
        let failed = switch number {
        case 1 where model.usesUU: model.uuSummary.status == .failed
        case 1: model.selectedHealth?.healthy == false ||
            (model.latestProbe.failureStage == "TCP/TLS" && model.latestProbe.failure?.code == "ECONNREFUSED")
        case 2: model.uuTargetProblem != nil || (model.usesUU && model.selectedHealth?.healthy == false)
        default: model.latestProbe.failureStage == "OPEN/RESULT"
        }
        let passed = number <= stageIndex
        return ZStack {
            GeometryReader { geo in
                Path { path in
                    path.move(to: vertical ? CGPoint(x: geo.size.width / 2, y: 0) : CGPoint(x: 0, y: geo.size.height / 2))
                    path.addLine(to: vertical ? CGPoint(x: geo.size.width / 2, y: geo.size.height) :
                                    CGPoint(x: geo.size.width, y: geo.size.height / 2))
                }
                .stroke(style: StrokeStyle(lineWidth: 1.25, dash: [4, 4]))
            }
            if failed || passed || (number == 1 && (model.probe.isRetrying || model.uuSummary.status == .checking)) {
                Image(systemName: failed ? "xmark.circle" : passed ? "chevron.right" : "arrow.triangle.2.circlepath")
                    .rotationEffect(.degrees(vertical && passed ? 90 : 0))
                    .padding(3).background(Palette.hint)
            }
        }
        .foregroundStyle(failed ? Palette.failure : passed ? Palette.accent : Palette.secondary)
        .frame(width: vertical ? 64 : nil, height: vertical ? 20 : 24)
        .padding(.bottom, vertical ? 0 : 24)
        .accessibilityHidden(true)
    }
}
