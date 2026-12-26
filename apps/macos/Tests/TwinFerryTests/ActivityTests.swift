import Foundation
import SwiftUI
import Testing
@testable import TwinFerry

struct ActivityTests {
    private let time = "2026-03-01T04:05:06.789Z"

    private func sample(_ seq: Int, at: Int, up: Int = 0, down: Int = 0, rows: [TunnelRow] = []) -> Metrics {
        Metrics(seq: seq, sampleTimeMs: at, upBytes: up, downBytes: down, activeCount: rows.count, tunnels: rows)
    }

    private func event(_ seq: Int, supervisor: String = "s", source: String = "client",
                       probe: String? = nil, item: String? = nil) -> LogEvent {
        LogEvent(supervisorID: supervisor, seq: seq, at: time, source: source, level: "ERROR",
                 kind: "probe.failed", message: "private-message", probeID: probe, caseID: item,
                 protocol: "HTTP", stage: "OPEN/RESULT", code: "ERR_TARGET", target: "test.invalid:80",
                 resultByte: 4, elapsedMs: 456)
    }

    @Test func observedCarrierUsesActualEndpointAndRunInsteadOfPreferredRoute() throws {
        let endpoint = Endpoint(name: "实际出口")
        let preferred = Route(name: "首选", endpointID: endpoint.id, transport: .cloudflare)
        let actual = Route(name: "实际线路", endpointID: endpoint.id, dialPort: "21432")
        let config = Configuration(endpoints: [endpoint], routes: [preferred, actual], selectedRouteID: preferred.id)
        var row = TunnelRow(tunnelID: "test", protocol: "HTTP", host: "test.invalid", port: 80, openedAt: time,
                            elapsedMs: 20, openMs: 10, phase: "forwarding", upBytes: 3, downBytes: 7,
                            action: "proxy", endpointID: endpoint.id, routeID: actual.id)
        #expect(row.pathLabel(config) == "代理 · 实际出口 · 实际线路")
        #expect(row.carrierLabel(config) == "通用 TCP")
        var entry = event(1)
        entry.action = row.action
        entry.runID = "live"
        entry.endpointID = row.endpointID
        entry.routeID = row.routeID
        let observed = try #require(entry.observedPath(config: config, currentRun: "live"))
        #expect(observed == "出口：实际出口 · 线路：实际线路 · 通用 TCP")
        #expect(entry.observedPath(config: config, currentRun: "new") == "出口：\(endpoint.id) · 线路：\(actual.id)")
        #expect(!entry.redactedSummary.contains("实际线路"))
        row.routeID = preferred.id
        #expect(row.carrierLabel(config) == "Cloudflare")
        row.endpointID = "different"
        #expect(row.carrierLabel(config) == nil)
        row.endpointID = endpoint.id
        row.action = "direct"
        #expect(row.carrierLabel(config) == nil)
    }

    @Test func ratesUseElapsedTimeAndNeverBridgeGapsOrRestarts() {
        var frame = ActivityFrame()
        frame.record(runID: "a", sample: sample(1, at: 100, up: 42, down: 23))
        #expect(frame.rates.last?.upload == nil)
        frame.record(runID: "a", sample: sample(2, at: 1_350, up: 1_292, down: 23))
        #expect(frame.rates.last?.upload == 1_000)
        #expect(frame.rates.last?.download == 0)
        frame.record(runID: "a", sample: sample(2, at: 1_350, up: 1_292, down: 23))
        #expect(frame.rates.count == 2)
        frame.record(runID: "a", sample: sample(4, at: 2_350, up: 1_500, down: 50))
        #expect(frame.rates.last?.download == nil)
        frame.record(runID: "a", sample: sample(5, at: 6_350, up: 4_000, down: 100))
        #expect(frame.rates.last?.download == nil)
        frame.record(runID: "b", sample: sample(1, at: 10, up: 5_000))
        #expect(frame.rates.count == 1)
        #expect(frame.rates.last?.upload == nil)
        frame.record(runID: "b", sample: nil)
        #expect(frame.metrics == nil)
        #expect(frame.rates.isEmpty)
    }

    @Test @MainActor func pauseRetainsSnapshotAndResumeRequiresTwoNewSamples() {
        let store = ActivityStore()
        for i in 0...68 {
            store.ingest(runID: "a", metrics: sample(i, at: i * 1_000, up: i), events: [], gap: false)
        }
        let paused = store.frame
        store.ingest(runID: "a", metrics: sample(69, at: 69_000, up: 70), events: [], gap: false)
        #expect(paused.rates.first?.timeMs == 8_000)
        #expect(paused.metrics?.upBytes == 68)
        #expect(paused.rates.last?.upload == 1)
        store.resetRates()
        store.ingest(runID: "a", metrics: sample(70, at: 70_000, up: 99), events: [], gap: false)
        #expect(store.frame.rates.last?.upload == nil)
        store.ingest(runID: "a", metrics: sample(71, at: 71_000, up: 104), events: [], gap: false)
        #expect(store.frame.rates.last?.upload == 5)
    }

    @Test func tunnelDetailsDoNotAttachToAnotherRunOrClaimAnUnsupportedReason() {
        let row = TunnelRow(tunnelID: "id", protocol: "CONNECT", host: "::1", port: 443, openedAt: time,
                            elapsedMs: 1_000, openMs: 12, phase: "halfClosed", upBytes: 11, downBytes: 21)
        let selected = SelectedTunnel(runID: "a", row: row)
        #expect(row.target == "[::1]:443")
        #expect(ConnectionFilter(method: "HTTP", search: "::1").apply([row]).isEmpty)
        #expect(ConnectionFilter(method: "CONNECT", search: "]:443").apply([row]) == [row])
        var frame = ActivityFrame()
        frame.record(runID: "a", sample: sample(1, at: 1_000, rows: [row]))
        #expect(selected.status(in: frame, events: []) == "半关闭")
        frame.record(runID: "b", sample: sample(1, at: 1_000, rows: [row]))
        #expect(selected.liveRow(in: frame) == nil)
        var closed = LogEvent(supervisorID: "s", seq: 1, at: time, source: "client", level: "ERROR",
                              kind: "tunnel.interrupted", message: "隧道中断", runID: "b", tunnelID: row.id)
        #expect(selected.status(in: frame, events: [closed]) == "已不在列表")
        closed.runID = "a"
        #expect(selected.status(in: frame, events: [closed]).contains("隧道中断"))
    }

    @Test @MainActor func filteringRequiresBothProbeAndCaseAndClearsUnrelatedFilters() {
        let store = ActivityStore()
        let rows = [
            event(1, probe: "A", item: "http"), event(2, probe: "B", item: "http"),
            event(3, probe: "A", item: "socks5"), event(4, probe: "A"), event(5),
        ]
        store.ingest(runID: nil, metrics: nil, events: rows, gap: false)
        store.logFilter = LogFilter(level: "WARN", source: "daemon", search: "other")
        #expect(store.logRows.isEmpty)
        store.pauseLogs()
        store.filterLogs(probeID: "A", caseID: "http")
        #expect(store.pausedAt == nil)
        #expect(store.logRows == [rows[0]])
        store.filterLogs(probeID: "A", caseID: nil)
        #expect(store.logRows.map(\.seq) == [4, 3, 1])
        #expect(LogFilter(caseID: "http").apply(rows).isEmpty)
        store.showLog(rows[2])
        #expect(store.selectedLogID == rows[2].id)
        #expect(store.logRows.count == rows.count)
    }

    @Test @MainActor func journalSurvivesPauseSupervisorChangeAndOverlap() {
        let store = ActivityStore()
        let old = event(1)
        let fresh = event(1, supervisor: "other", source: "probe")
        store.ingest(runID: nil, metrics: nil, events: [old], gap: false)
        store.pauseLogs()
        store.ingest(runID: nil, metrics: nil, events: [old, fresh], gap: true, gapCount: 123)
        #expect(store.logRows == [old])
        #expect(store.displayedGap == nil)
        store.resumeLogs()
        #expect(store.displayedGap?.contains("123") == true)
        #expect(store.logRows == [fresh, old])
        store.logFilter = LogFilter(level: "ERROR", source: "probe", search: "TEST.invalid")
        #expect(store.logRows == [fresh])
        store.logFilter.search = "DNS"
        #expect(store.logRows.isEmpty)
    }

    @Test @MainActor func recoveringAnOlderDiskWindowDoesNotPromoteEvictedEvents() {
        let store = ActivityStore()
        store.ingest(runID: "r", metrics: nil, events: (2...1_025).map { event($0) }, gap: false)
        // 监管者退出前已向控制台发送 1025，但只来得及把 1…1024 刷入磁盘。
        store.ingest(runID: nil, metrics: nil, events: (1...1_024).map { event($0) }, gap: true)
        #expect(store.recent.first?.seq == 1_025)
        #expect(store.recent.last?.seq == 2)
        #expect(store.displayedGap != nil)
    }

    @Test @MainActor func journalRecoveryKeepsNewSupervisorsAndOnlyTheirFreshSuffix() {
        let store = ActivityStore()
        store.ingest(runID: "r", metrics: nil, events: (2...1_025).map { event($0) }, gap: false)
        let oldDisk = [event(8, supervisor: "earlier")] + (1...1_021).map { event($0) }
        let fresh = [event(1, supervisor: "new"), event(2, supervisor: "new")]
        store.ingest(runID: "r2", metrics: nil, events: oldDisk + fresh, gap: true)
        #expect(store.recent.prefix(3).map(\.id) == ["new:2", "new:1", "s:1025"])
        #expect(store.recent.count == 1_024)

        let replay = [event(1), event(1_021)] + fresh + [event(3, supervisor: "new"), event(1, supervisor: "next")]
        store.ingest(runID: "r3", metrics: nil, events: replay, gap: false)
        #expect(store.recent.prefix(5).map(\.id) == ["next:1", "new:3", "new:2", "new:1", "s:1025"])
        #expect(store.recent.last?.seq == 6)
    }

    @Test @MainActor func aDiskOnlySupervisorCannotReplaceTheEntireLiveWindowOrItsCursor() throws {
        let directory = FileManager.default.temporaryDirectory.appending(path: UUID().uuidString)
        defer { try? FileManager.default.removeItem(at: directory) }
        let model = AppModel(store: ConfigStore(directory: directory))
        let disk = (1...1_024).map { event($0, supervisor: "A") }
        let live = (1...1_024).map { event($0, supervisor: "B") }
        let cursor = try JSONDecoder().decode(EventCursor.self, from: Data(
            #"{"supervisorID":"B","seq":1024,"previousSupervisorID":"A"}"#.utf8
        ))
        model.ingest(ServiceSnapshot(state: .listening, runID: "r", events: live, cursor: cursor))
        model.ingest(ServiceSnapshot(state: .absent, events: disk, cursor: .init(supervisorID: "A", seq: 1_024), gap: true))
        #expect(model.cursor == cursor)
        #expect(model.activity.recent.first?.id == "B:1024")
        #expect(model.activity.recent.last?.id == "B:1")

        // 启动回执带完整历史，不经过增量查询；C 的第一条不能被 A 的旧序号拦住。
        let next = EventCursor(supervisorID: "C", seq: 1, previousSupervisorID: "A")
        let mixed = Array(disk.dropFirst()) + [event(1, supervisor: "C")]
        model.ingest(ServiceSnapshot(state: .listening, runID: "new", events: mixed, cursor: next))
        #expect(model.cursor == next)
        #expect(model.activity.recent.prefix(2).map(\.id) == ["C:1", "B:1024"])
        #expect(model.activity.recent.last?.id == "B:2")
    }

    @Test @MainActor func pausedJournalCountsOnlyEntriesThatActuallyFellOutOfTheWindow() {
        let store = ActivityStore()
        store.ingest(runID: nil, metrics: nil, events: [event(1)], gap: false)
        store.pauseLogs()
        store.ingest(runID: nil, metrics: nil, events: (2...1_025).map { event($0) }, gap: false)
        store.resumeLogs()
        #expect(store.displayedGap == nil)
        store.pauseLogs()
        store.ingest(runID: nil, metrics: nil, events: (1_026...2_050).map { event($0) }, gap: false)
        store.resumeLogs()
        #expect(store.displayedGap?.contains("1 条") == true)
        #expect(store.logRows.first?.seq == 2_050)
    }

    @Test @MainActor func pausingAnEmptyJournalCountsUnseenRowsAcrossOverlappingBatches() {
        let store = ActivityStore()
        store.pauseLogs()
        store.ingest(runID: nil, metrics: nil, events: (1...600).map { event($0) }, gap: false)
        store.ingest(runID: nil, metrics: nil, events: (600...1_025).map { event($0) }, gap: false)
        #expect(store.logRows.isEmpty)
        #expect(store.displayedGap == nil)
        store.resumeLogs()
        #expect(store.logRows.last?.seq == 2)
        #expect(store.displayedGap?.contains("1 条") == true)
    }

    @Test @MainActor func pausedJournalAccountsForSourceGapsWhenTheSupervisorChanges() {
        let store = ActivityStore()
        store.pauseLogs()
        store.ingest(runID: nil, metrics: nil, events: [event(1)], gap: false)
        let batch = (5...1_028).map { event($0) }
        store.ingest(runID: nil, metrics: nil, events: batch, gap: true, gapCount: 3)
        store.resumeLogs()
        #expect(store.displayedGap?.contains("4 条") == true)

        store.pauseLogs()
        store.ingest(runID: nil, metrics: nil, events: [event(1, supervisor: "new")], gap: true)
        store.ingest(runID: nil, metrics: nil, events: [event(3, supervisor: "new")], gap: true, gapCount: 1)
        store.resumeLogs()
        #expect(store.displayedGap?.contains("部分记录缺失") == true)
        #expect(store.displayedGap?.contains("1 条") == false)
    }

    @Test func displaysDecimalBytesHoursAndUnavailableRates() {
        #expect(ActivityFormat.bytes(1_240_000_000) == "1.24 GB")
        #expect(ActivityFormat.duration(3_661_250) == "1:01:01")
        #expect(ActivityFormat.rate(nil) == "—")
        #expect(ActivityFormat.rate(0) == "0 B/s")
    }

    @MainActor private func first<T: NSView>(_ type: T.Type, in view: NSView) -> T? {
        if let result = view as? T { return result }
        for child in view.subviews {
            if let result = first(type, in: child) { return result }
        }
        return nil
    }

    @Test @MainActor func findShortcutFollowsTheVisibleActivityPage() async throws {
        await EditorFocus.acquire()
        defer { EditorFocus.release() }
        _ = NSApplication.shared
        let directory = FileManager.default.temporaryDirectory.appending(path: UUID().uuidString)
        defer { try? FileManager.default.removeItem(at: directory) }
        let model = AppModel(store: ConfigStore(directory: directory))
        model.showWizard = false
        let view = NSHostingView(rootView: ConsoleRoot().environment(model))
        let window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 960, height: 640),
                              styleMask: .titled, backing: .buffered, defer: false)
        window.isReleasedWhenClosed = false
        window.contentView = view
        defer { window.contentView = nil; window.close() }

        for page in [Page.overview, .connections, .logs, .settings, .connections] {
            model.navigate(page)
            view.layoutSubtreeIfNeeded()
            window.makeFirstResponder(nil)
            let before = model.searchRequest
            let find = try #require(NSEvent.keyEvent(with: .keyDown, location: .zero, modifierFlags: .command,
                                                     timestamp: ProcessInfo.processInfo.systemUptime,
                                                     windowNumber: window.windowNumber, context: nil,
                                                     characters: "f", charactersIgnoringModifiers: "f",
                                                     isARepeat: false, keyCode: 3))
            // 不先展开「编辑」菜单，直接让当前窗口匹配快捷键。
            let handled = window.performKeyEquivalent(with: find)
            let searchable = page == .connections || page == .logs
            #expect(handled == searchable)
            if searchable {
                let field = try #require(first(NSTextField.self, in: view))
                let deadline = ContinuousClock.now + .seconds(1)
                while field.currentEditor() == nil && ContinuousClock.now < deadline {
                    view.layoutSubtreeIfNeeded()
                    await Task.yield()
                }
                #expect(field.currentEditor() != nil)
                #expect(field.currentEditor() === window.firstResponder)
            } else {
                // 上次展开菜单时缓存的可用操作也不能在新页面上生效。
                model.findActivity()
            }
            #expect(model.searchRequest == before + (searchable ? 1 : 0))
        }
        let before = model.searchRequest
        model.confirm(Confirmation(symbol: "stop", title: "停止？", detail: "", action: "停止", perform: {}))
        model.findActivity()
        #expect(!model.canFindActivity)
        #expect(model.searchRequest == before)
    }

    @Test @MainActor func rawLogSheetPreventsFindFromReachingTheEventList() throws {
        _ = NSApplication.shared
        let directory = FileManager.default.temporaryDirectory.appending(path: UUID().uuidString)
        defer { try? FileManager.default.removeItem(at: directory) }
        let model = AppModel(store: ConfigStore(directory: directory))
        model.navigate(.logs)
        let view = NSHostingView(rootView: LogsView().environment(model).environment(\.accessibilityEnabled, true))
        let window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 760, height: 640),
                              styleMask: .titled, backing: .buffered, defer: false)
        window.isReleasedWhenClosed = false
        window.contentView = view
        defer { window.contentView = nil; window.close() }
        view.layoutSubtreeIfNeeded()
        @MainActor func button(_ item: AnyObject) -> AnyObject? {
            if item.accessibilityRole?() == .button, item.accessibilityLabel?() == "原始日志" { return item }
            for child in item.accessibilityChildren?() ?? [] {
                if let found = button(child as AnyObject) { return found }
            }
            return nil
        }
        try #require(model.canFindActivity)
        let open = try #require(button(view))
        try #require(open.accessibilityPerformPress?() == true)
        view.layoutSubtreeIfNeeded()
        #expect(!model.canFindActivity)
        model.findActivity()
        #expect(model.searchRequest == 0)
        model.activity.showRawLog = false
        view.layoutSubtreeIfNeeded()
        #expect(model.canFindActivity)
        model.findActivity()
        #expect(model.searchRequest == 1)
    }

    @Test(arguments: [Page.logs, .connections])
    @MainActor func changingFilterShowsTheStartOfTheNewResultSet(_ page: Page) throws {
        _ = NSApplication.shared
        let directory = FileManager.default.temporaryDirectory.appending(path: UUID().uuidString)
        defer { try? FileManager.default.removeItem(at: directory) }
        let model = AppModel(store: ConfigStore(directory: directory))
        model.showWizard = false
        model.page = page
        let rows = (1...135).map { i in
            TunnelRow(tunnelID: String(i), protocol: "HTTP", host: i.isMultiple(of: 2) ? "match.test" : "other.test",
                      port: 80, openedAt: time, elapsedMs: 1_000, openMs: 10, phase: "forwarding", upBytes: 10, downBytes: 50)
        }
        let events = (1...135).map { event($0, source: $0.isMultiple(of: 2) ? "probe" : "client") }
        model.activity.ingest(runID: "r", metrics: sample(1, at: 1_000, rows: rows), events: events, gap: false)
        let view = NSHostingView(rootView: ConsoleRoot().environment(model))
        let window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 960, height: 680),
                              styleMask: .borderless, backing: .buffered, defer: false)
        window.contentView = view
        defer { window.contentView = nil }
        view.layoutSubtreeIfNeeded()
        let search = try #require(first(NSTextField.self, in: view))
        @MainActor func filter(_ text: String) {
            if page == .logs {
                model.activity.logFilter.source = text
            } else {
                search.stringValue = text
                NotificationCenter.default.post(name: NSControl.textDidChangeNotification, object: search)
            }
            view.layoutSubtreeIfNeeded()
        }
        filter(page == .logs ? "probe" : "match")
        let filtered = try #require(first(NSTableView.self, in: view))
        try #require(filtered.numberOfRows == 67)
        filtered.scrollRowToVisible(65)
        try #require(filtered.rows(in: filtered.visibleRect).location > 0)
        filter("")
        let all = try #require(first(NSTableView.self, in: view))
        #expect(all.numberOfRows == 135)
        #expect(all.rows(in: all.visibleRect).location == 0)
    }

    @Test @MainActor func narrowConnectionTableKeepsBothTrafficColumnsVisible() throws {
        _ = NSApplication.shared
        let directory = FileManager.default.temporaryDirectory.appending(path: UUID().uuidString)
        defer { try? FileManager.default.removeItem(at: directory) }
        let model = AppModel(store: ConfigStore(directory: directory))
        let row = TunnelRow(tunnelID: "test", protocol: "CONNECT", host: "2001:db8::1", port: 443, openedAt: time,
                            elapsedMs: 108_000, openMs: 8, phase: "forwarding", upBytes: 41_173, downBytes: 912_155)
        model.activity.ingest(runID: "r", metrics: sample(1, at: 1_000, rows: [row]), events: [], gap: false)
        // 760 pt 最小窗口中手动展开侧栏，按表格的实际可见区检查，不绑定各列的具体设计值。
        let frame = NSRect(x: 0, y: 0, width: 555, height: 520)
        let view = NSHostingView(rootView: ConnectionsView().environment(model).font(.system(size: 17))
            .frame(width: frame.width, height: frame.height))
        let window = NSWindow(contentRect: frame, styleMask: .borderless, backing: .buffered, defer: false)
        window.contentView = view
        defer { window.contentView = nil }
        view.layoutSubtreeIfNeeded()
        let list = try #require(first(NSTableView.self, in: view))
        try #require(list.numberOfColumns == 5)
        let visible = try #require(list.enclosingScrollView?.contentView.bounds)
        #expect(list.rect(ofColumn: 0).minX >= visible.minX)
        #expect(list.rect(ofColumn: 4).maxX <= visible.maxX)
    }

    @Test func redactionNeverCopiesFreeTextOrTargetAndDoesNotGuessDNS() throws {
        var entry = event(1, supervisor: "secret", probe: "secret", item: "secret")
        let safe = entry.redactedSummary
        #expect(safe.contains("RESULT 0x04"))
        #expect(safe.contains("456 ms"))
        #expect(safe.contains("ERR_TARGET"))
        #expect(safe.contains(time))
        #expect(!safe.contains("private-message"))
        #expect(!safe.contains("test.invalid"))
        #expect(!safe.contains("secret"))
        #expect(entry.displayMessage == "目标主机不可达")
        entry.stage = "private-stage"
        entry.protocol = "private-protocol"
        entry.code = "private-code"
        #expect(!entry.redactedSummary.contains("private"))
        let data = try JSONEncoder().encode(entry)
        #expect(try JSONDecoder().decode(LogEvent.self, from: data).caseID == "secret")
    }

    @Test func outerSessionEventsNameTheCauseAndExportOnlyKnownCodes() {
        var entry = LogEvent(supervisorID: "s", seq: 1, at: time, source: "uu", level: "WARN", kind: "uu.unavailable",
                             message: "尚未建立 UU 会话", code: "ERR_UU_DEVICE_OFFLINE")
        #expect(entry.sourceLabel == "UU")
        #expect(entry.displayMessage == "尚未建立 UU 会话：UU 设备离线")
        #expect(entry.redactedSummary.hasSuffix("WARN · uu.unavailable · ERR_UU_DEVICE_OFFLINE"))
        entry.code = "ERR_UU_PRIVATE"
        #expect(entry.displayMessage == "尚未建立 UU 会话")
        #expect(!entry.redactedSummary.contains("PRIVATE"))
    }

    @Test func missingLogIsEmptyButOtherReadErrorsAreReported() throws {
        let directory = FileManager.default.temporaryDirectory.appending(path: UUID().uuidString)
        let file = directory.appending(path: "client.log")
        defer { try? FileManager.default.removeItem(at: directory) }
        #expect(try RawLog.read(file).lines.isEmpty)
        try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: false)
        #expect(try RawLog.read(file).lines.isEmpty)
        try "第一条记录\n".write(to: file, atomically: true, encoding: .utf8)
        #expect(try RawLog.read(file).lines == ["第一条记录"])
        #expect(throws: (any Error).self) { try RawLog.read(directory) }
    }

    @Test func rawLogIsTailOnlyWithoutReinterpretingText() throws {
        let file = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        defer { try? FileManager.default.removeItem(at: file) }
        let line = "\(time) 保留原文 [AUTH]"
        try line.write(to: file, atomically: true, encoding: .utf8)
        let short = try RawLog.read(file)
        #expect(!short.clipped)
        #expect(short.lines == [line])
        let content = "outside\n" + String(repeating: "line\n", count: 60_000) + line + "\n"
        try content.write(to: file, atomically: true, encoding: .utf8)
        let tail = try RawLog.read(file)
        #expect(tail.clipped)
        #expect(!tail.lines.contains("outside"))
        #expect(tail.lines.last == line)
    }
}
