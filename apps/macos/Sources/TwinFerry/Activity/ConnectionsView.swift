import SwiftUI

struct ConnectionsView: View {
    @Environment(AppModel.self) private var model
    @State private var filter = ConnectionFilter()
    @State private var frozen: (frame: ActivityFrame, events: [LogEvent], label: String)?
    @State private var selected: SelectedTunnel?

    private var frame: ActivityFrame { frozen?.frame ?? model.activity.frame }

    var body: some View {
        ConsolePage("连接") {
            ActivityTools(placeholder: "搜索目标", search: $filter.search, paused: frozen != nil) {
                if frozen == nil {
                    frozen = (frame, model.activity.recent, model.routeLabel)
                } else {
                    frozen = nil
                    model.resumeConnectionSampling()
                }
            }
        } content: {
            let rows = filter.apply(frame.metrics?.tunnels ?? [])
            VStack(spacing: 16) {
                HStack(spacing: 14) {
                    RateGraph(samples: frame.rates, upload: false)
                    Divider()
                    RateGraph(samples: frame.rates, upload: true)
                }
                .fixedSize(horizontal: false, vertical: true)

                HStack {
                    Picker("协议", selection: $filter.method) {
                        Text("全部 \(frame.metrics?.activeCount.description ?? "—")").tag("")
                        ForEach(["SOCKS5", "HTTP", "CONNECT", "TCP"], id: \.self) { Text($0).tag($0) }
                    }
                    .labelsHidden()
                    .pickerStyle(.segmented)
                    .frame(maxWidth: 470, alignment: .leading)
                    Spacer(minLength: 0)
                    if filter.isFiltering {
                        Button("清除筛选") { filter = ConnectionFilter() }
                    }
                }
                VSplitView {
                    list(rows)
                        .id(filter)
                        .frame(minHeight: 84)
                    if let selected {
                        TunnelDetails(
                            selection: selected, frame: frame, events: frozen?.events ?? model.activity.recent
                        ) { self.selected = nil }
                        .frame(minHeight: 86, idealHeight: 124, maxHeight: 220)
                    }
                }

                ActivityFooter(pausedAt: frozen?.frame.sampledAt, available: frame.metrics != nil,
                               detail: footerDetail(matches: rows.count))
            }
            .onChange(of: filter) { selected = nil }
        }
    }

    private func footerDetail(matches: Int) -> String {
        let label = frozen?.label ?? model.routeLabel
        if !filter.isFiltering { return label }
        return "匹配 \(matches) 条 · \(label)"
    }

    @ViewBuilder private func list(_ rows: [TunnelRow]) -> some View {
        if let runID = frame.runID, frame.metrics != nil, !rows.isEmpty {
            Table(rows, selection: selection(in: rows, runID: runID)) {
                TableColumn("目标") { row in
                    HStack {
                        Image(systemName: "globe").foregroundStyle(.secondary).accessibilityHidden(true)
                        Text(row.target).lineLimit(1).truncationMode(.middle)
                    }
                    .help(row.target)
                    .frame(minHeight: 24)
                }
                .width(min: 96, ideal: 100)
                TableColumn("协议") { Text($0.protocol).lineLimit(1).minimumScaleFactor(0.8) }
                    .width(min: 64, ideal: 68, max: 90)
                TableColumn("持续时间") { row in
                    Text(ActivityFormat.duration(row.elapsedMs)).monospacedDigit().lineLimit(1).minimumScaleFactor(0.75)
                }
                .width(min: 76, ideal: 81, max: 92)
                TableColumn("下载") { row in byteCell(row.downBytes) }.width(min: 60, ideal: 65, max: 98)
                TableColumn("上传") { row in byteCell(row.upBytes) }.width(min: 60, ideal: 65, max: 98)
            }
            .tableStyle(.inset(alternatesRowBackgrounds: true))
            .activityTable()
        } else {
            VStack(spacing: 8) {
                if frame.metrics == nil {
                    Label("指标不可用", systemImage: "chart.xyaxis.line")
                    Button("刷新") { model.refresh() }.disabled(frozen != nil)
                } else if filter.isFiltering {
                    Label("没有匹配项", systemImage: "magnifyingglass")
                } else {
                    Label("暂无活动连接", systemImage: "arrow.left.arrow.right")
                }
            }
            .foregroundStyle(Palette.secondary)
            .frame(maxWidth: .infinity, maxHeight: .infinity)
            .activityTable()
        }
    }

    private func selection(in rows: [TunnelRow], runID: String) -> Binding<String?> {
        Binding {
            guard let selected, selected.runID == runID,
                  rows.contains(where: { $0.id == selected.row.id }) else { return nil }
            return selected.row.id
        } set: { id in
            if let row = rows.first(where: { $0.id == id }) {
                selected = SelectedTunnel(runID: runID, row: row)
            }
        }
    }

    private func byteCell(_ count: Int) -> some View {
        Text(ActivityFormat.bytes(count)).monospacedDigit().lineLimit(1).minimumScaleFactor(0.75)
            .frame(maxWidth: .infinity, alignment: .trailing)
    }
}

struct SelectedTunnel {
    let runID: String
    let row: TunnelRow

    func liveRow(in frame: ActivityFrame) -> TunnelRow? {
        guard runID == frame.runID else { return nil }
        return frame.metrics?.tunnels.first { $0.tunnelID == row.tunnelID }
    }

    func status(in frame: ActivityFrame, events: [LogEvent]) -> String {
        if let live = liveRow(in: frame) { return live.phaseLabel }
        let terminal = events.first {
            $0.runID == runID && $0.tunnelID == row.id &&
                ($0.kind == "tunnel.interrupted" || $0.kind == "tunnel.closed")
        }
        if let terminal {
            let reason = terminal.code.map { " · \($0)" } ?? ""
            return "已结束 · \(terminal.displayMessage)\(reason)"
        }
        return frame.metrics == nil ? "指标不可用" : "已不在列表"
    }
}

private struct TunnelDetails: View {
    let selection: SelectedTunnel
    let frame: ActivityFrame
    let events: [LogEvent]
    let close: () -> Void

    var body: some View {
        let row = selection.liveRow(in: frame)
        VStack(alignment: .leading, spacing: 6) {
            HStack {
                Text(selection.row.target).font(.headline).lineLimit(1).truncationMode(.middle)
                    .help(selection.row.target)
                Spacer()
                Button("收起详情", systemImage: "xmark.circle", action: close)
                    .buttonStyle(.plain)
                    .labelStyle(.iconOnly)
            }
            ScrollView {
                VStack(alignment: .leading, spacing: 6) {
                    Text("\(selection.row.protocol) · \(selection.status(in: frame, events: events))")
                    Text("开始 \(ActivityFormat.localTime(selection.row.openedAt))   建链 \(selection.row.openMs) ms")
                    if let row {
                        Text("持续 \(ActivityFormat.duration(row.elapsedMs))   下载 \(ActivityFormat.bytes(row.downBytes))   上传 \(ActivityFormat.bytes(row.upBytes))")
                    }
                }
                .foregroundStyle(Palette.secondary)
                .monospacedDigit()
                .frame(maxWidth: .infinity, alignment: .leading)
            }
        }
        .padding(.top, 8)
    }
}

private struct RateGraph: View {
    let samples: [RateSample]
    let upload: Bool

    private var color: Color { upload ? Palette.positive : Palette.accent }
    private var values: [Double?] { samples.map { upload ? $0.upload : $0.download } }

    var body: some View {
        let title = upload ? "上传" : "下载"
        let current = ActivityFormat.rate(values.last ?? nil)
        VStack(alignment: .leading, spacing: 4) {
            HStack {
                Image(systemName: upload ? "arrow.up" : "arrow.down").foregroundStyle(color)
                Text(title)
            }
            .font(.headline)
            Text(current).font(.system(size: 26, weight: .semibold)).monospacedDigit()
                .minimumScaleFactor(0.7).lineLimit(1)
            graph.frame(height: 72)
        }
        .accessibilityElement(children: .ignore)
        .accessibilityLabel("最近 60 秒\(title)速率")
        .accessibilityValue(current == "—" ? "暂无可比较样本" : current)
        .help("最近 60 秒 · \(title) · \(current)")
    }

    private var graph: some View {
        let samples = samples
        let color = color
        let values = values
        let maximum = max(values.compactMap { $0 }.max() ?? 0, 1)
        return Canvas { context, size in
            guard let end = samples.last?.timeMs else { return }
            let floor = size.height - 2
            let gradient = Gradient(colors: [color.opacity(0.25), color.opacity(0)])
            var previous: CGPoint?
            for (sample, value) in zip(samples, values) {
                guard let value else {
                    previous = nil
                    continue
                }
                let x = size.width * (1 - Double(end - sample.timeMs) / 60_000)
                let y = floor - (floor - 4) * value / maximum
                let point = CGPoint(x: x, y: y)
                if let previous {
                    var path = Path()
                    path.move(to: previous)
                    path.addLine(to: point)
                    context.stroke(path, with: .color(color), style: StrokeStyle(lineWidth: 2, lineCap: .round))
                    path.addLine(to: CGPoint(x: x, y: floor))
                    path.addLine(to: CGPoint(x: previous.x, y: floor))
                    path.closeSubpath()
                    context.fill(path, with: .linearGradient(gradient, startPoint: .zero, endPoint: CGPoint(x: 0, y: floor)))
                } else {
                    context.fill(Path(ellipseIn: CGRect(x: x - 1.5, y: y - 1.5, width: 3, height: 3)),
                                 with: .color(color))
                }
                previous = point
            }
        }
    }
}
