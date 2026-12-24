import AppKit
import SwiftUI

struct LogsView: View {
    @Environment(AppModel.self) private var model
    @State private var folderError: String?

    private var store: ActivityStore { model.activity }

    var body: some View {
        @Bindable var activity = store
        ConsolePage("日志") {
            ActivityTools(placeholder: "搜索日志", search: $activity.logFilter.search, paused: store.pausedAt != nil) {
                if store.pausedAt == nil {
                    store.pauseLogs()
                } else {
                    store.resumeLogs()
                    model.refresh()
                }
            }
        } content: {
            let rows = store.logRows
            let selected = rows.first { $0.id == store.selectedLogID }
            VStack(spacing: 12) {
                controls
                if let error = folderError ?? model.snapshot.journalError {
                    HStack {
                        Label(error, systemImage: "exclamationmark.triangle")
                            .foregroundStyle(Palette.failure)
                        Spacer()
                        Button("刷新") {
                            folderError = nil
                            model.refresh()
                        }
                    }
                }
                if let gap = store.displayedGap {
                    Label(gap, systemImage: "exclamationmark.triangle")
                        .foregroundStyle(Palette.warning)
                        .frame(maxWidth: .infinity, alignment: .leading)
                }
                if rows.isEmpty {
                    emptyState
                } else {
                    VSplitView {
                        // 筛选变化产生新的结果集。复用已滚动表格会沿用旧行偏移，并在大量插行时重入委托。
                        // 同一筛选下的实时更新仍保留滚动位置，事件选择由稳定 ID 关联。
                        eventTable(rows, selection: $activity.selectedLogID)
                            .id(store.logFilter)
                            .frame(minHeight: 86)
                        if let selected {
                            EventDetail(event: selected)
                                .frame(minHeight: 88, idealHeight: 144, maxHeight: 260)
                        }
                    }
                }
                ActivityFooter(pausedAt: store.pausedAt,
                               available: model.snapshot.journalError == nil && model.snapshot.state != .unknown
                                   && model.snapshot.state != .absent && model.snapshot.state != .loading,
                               detail: "本地时间 · \(TimeZone.current.identifier) · \(rows.count) 条")
            }
            .sheet(isPresented: $activity.showRawLog) {
                RawLogView(file: model.stateDir.appendingPathComponent("client.log"))
            }
        }
        .onDisappear { store.showRawLog = false }
    }

    private var controls: some View {
        @Bindable var activity = store
        return VStack(alignment: .leading, spacing: 10) {
            HStack(spacing: 12) {
                Picker("级别", selection: $activity.logFilter.level) {
                    Text("全部级别").tag("")
                    ForEach(["INFO", "WARN", "ERROR"], id: \.self) { Text($0).tag($0) }
                }
                .labelsHidden()
                .frame(width: 114)
                Picker("来源", selection: $activity.logFilter.source) {
                    Text("全部来源").tag("")
                    Text("客户端").tag("client")
                    Text("监管").tag("daemon")
                    Text("诊断").tag("probe")
                    Text("UU").tag("uu")
                    Text("Cloudflare").tag("cloudflare")
                    Text("通用 TCP").tag("tcp")
                }
                .labelsHidden()
                .frame(width: 114)
                Spacer(minLength: 0)
                ViewThatFits(in: .horizontal) {
                    logButtons.fixedSize()
                    logButtons.labelStyle(.iconOnly)
                }
            }
            if store.logFilter != LogFilter() {
                HStack {
                    if store.logFilter.probeID != nil {
                        Label(store.logFilter.caseID == nil ? "本次检查" : "本次检查 · 所选分项",
                              systemImage: "link")
                    }
                    Spacer()
                    Button("清除筛选") { store.logFilter = LogFilter() }
                }
                .foregroundStyle(Palette.accent)
            }
        }
    }

    private var logButtons: some View {
        HStack(spacing: 10) {
            Button("原始日志", systemImage: "doc.plaintext") { store.showRawLog = true }
                .disabled(store.logFilter.probeID != nil)
                .help(store.logFilter.probeID == nil ? "原始日志" : "原始日志没有检查标识，查看关联事件时不可用")
            Button("打开日志目录", systemImage: "folder", action: openFolder)
                .help("打开日志目录")
        }
    }

    private func openFolder() {
        var directory = ObjCBool(false)
        guard FileManager.default.fileExists(atPath: model.stateDir.path, isDirectory: &directory),
              directory.boolValue, NSWorkspace.shared.open(model.stateDir) else {
            folderError = "无法打开日志目录，请检查路径和访问权限。"
            return
        }
        folderError = nil
    }

    private var emptyState: some View {
        let title: String = {
            if model.snapshot.journalError != nil { return "无法读取日志" }
            if store.logFilter.probeID != nil { return "没有关联日志" }
            if store.logFilter != LogFilter() { return "没有匹配项" }
            return "暂无记录"
        }()
        return VStack(spacing: 8) {
            Label(title, systemImage: "doc.text.magnifyingglass")
            if model.snapshot.journalError == nil && store.pausedAt == nil {
                Button("刷新") { model.refresh() }
            }
        }
        .foregroundStyle(Palette.secondary)
        .frame(maxWidth: .infinity, maxHeight: .infinity)
        .activityTable()
    }

    private func eventTable(_ events: [LogEvent], selection: Binding<String?>) -> some View {
        Table(events, selection: selection) {
            TableColumn("时间") { event in
                Text(event.localTime.replacingOccurrences(of: " ", with: "\n"))
                    .monospacedDigit()
                    .frame(minHeight: 24)
                    .lineLimit(2)
                    .help(event.localTime)
            }
            .width(min: 92, ideal: 112)
            TableColumn("级别") { event in
                HStack(spacing: 8) {
                    Circle().fill(event.levelColor).frame(width: 9, height: 9)
                    Text(event.level)
                }
            }.width(min: 76, ideal: 90)
            TableColumn("阶段") { event in
                Text(event.stageLabel)
            }.width(min: 100, ideal: 124)
            TableColumn("事件") { event in
                Text(event.count.map { "\(event.displayMessage) · \($0)" } ?? event.displayMessage)
                    .lineLimit(1)
                    .help(event.displayMessage)
            }.width(min: 144, ideal: 256)
        }
        .tableStyle(.inset(alternatesRowBackgrounds: true))
        .activityTable()
        .onCopyCommand {
            guard let event = events.first(where: { $0.id == selection.wrappedValue }) else { return [] }
            return [NSItemProvider(object: event.redactedSummary as NSString)]
        }
    }
}

private extension LogEvent {
    var levelColor: Color {
        switch level {
        case "WARN": Palette.warning
        case "ERROR": Palette.failure
        default: Palette.accent
        }
    }

    var levelSymbol: String {
        switch level {
        case "WARN": "exclamationmark.triangle"
        case "ERROR": "xmark.circle"
        default: "info.circle"
        }
    }
}

private struct EventDetail: View {
    @Environment(AppModel.self) private var model
    let event: LogEvent

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            HStack {
                Text("事件详情").font(.headline)
                Spacer()
                if event.targetRule != nil {
                    Button("按目标建规则") {
                        guard let rule = event.targetRule else { return }
                        model.navigate(.policy) { model.policySeed = rule }
                    }
                    .disabled(!model.canEdit || !model.canNavigate || model.config.proxy.isFixed)
                }
                Button("复制脱敏摘要", systemImage: "doc.on.doc") { model.copy(event.redactedSummary) }
            }
            ScrollView {
                VStack(alignment: .leading, spacing: 6) {
                    Label {
                        Text(event.displayMessage)
                    } icon: {
                        Image(systemName: event.levelSymbol).foregroundStyle(event.levelColor)
                    }
                    Text(details).font(.system(.body, design: .monospaced))
                        .fixedSize(horizontal: false, vertical: true)
                    if let action = event.action.flatMap(RuleAction.init(rawValue:)) {
                        Text("\(action.title) · \(event.reason ?? "命中原因未知")")
                        if action == .proxy, let endpoint = event.endpointID {
                            let name = model.config.endpoints.first(where: { $0.id == endpoint })?.name
                            let route = model.config.routes.first(where: { $0.id == event.routeID })?.name
                            Text("出口：\(name ?? endpoint) · 线路：\(route ?? event.routeID ?? "未知")")
                        }
                        let source = event.capture.flatMap(CaptureMode.init(rawValue:))?.title ?? "未知"
                        Text("接管：\(source) · 来源应用：\(event.app ?? "未知")")
                    }
                    Text("\(event.sourceLabel) · \(event.localTime)")
                        .foregroundStyle(Palette.secondary)
                        .font(.callout)
                }
                .frame(maxWidth: .infinity, alignment: .leading)
            }
        }
        .padding(.top, 10)
    }

    private var details: String {
        let items: [String?] = [
            event.target, event.protocol, event.stage, event.code, event.resultCode,
            event.httpStatus.map { "HTTP \($0)" },
            event.elapsedMs.map { "\($0) ms" },
            event.count.map { "计数 \($0)" },
        ]
        return items.compactMap { $0 }.joined(separator: "  ·  ")
    }
}
