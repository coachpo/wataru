import AppKit
import SwiftUI
import Testing
@testable import TwinFerry

@MainActor
struct CenterViewTests {
    private func flow(_ id: String, entry: String? = "A") -> CenterRow {
        CenterRow(id: id, entryID: entry, entryName: "测试入口", host: "docs.example", port: 443,
                  ip: "198.18.0.4", process: "Browser", bundle: "test.browser", ruleID: "8",
                  rule: "后缀 · docs.example", group: "测试组", sourceID: "recommended",
                  action: "proxy", route: "备用线路", capture: "localTun", method: "TCP",
                  openedAt: .distantPast, sampledAt: .now)
    }

    @Test func searchAndFilterUseActualIdentityAndObservedPath() {
        let first = flow("one")
        var second = flow("two", entry: "B")
        second.finish()
        second.realIP = "192.0.2.9"
        second.route = "主线路"
        second.bundle = "test.another"
        let rows = [first, second]
        #expect(CenterQuery(search: "备用").connections(rows) == [first])
        #expect(CenterQuery(search: "192.0.2.9", status: .closed).connections(rows) == [second])
        #expect(CenterQuery(search: "测试组", entryID: "A").connections(rows) == [first])
        #expect(CenterQuery(search: "DOCS", status: .active, method: "TCP").connections(rows) == [first])
        #expect(CenterQuery(appID: first.appID).connections(rows) == [first])
        #expect(CenterQuery(action: "direct").connections(rows).isEmpty)
        #expect(first.isFakeIP && first.realIP == nil)
    }

    @Test func speedAndCumulativeSortDoNotTreatMissingRateAsZero() {
        var unknown = flow("closed")
        unknown.downBytes = 1_000
        unknown.finish()
        var idle = flow("quiet")
        idle.download = 0
        var downloading = flow("active")
        downloading.download = 12
        downloading.downBytes = 180
        let rows = [unknown, idle, downloading]
        #expect(CenterQuery(order: .download).connections(rows).map(\.id) == ["active", "quiet", "closed"])
        #expect(CenterQuery(order: .downBytes).connections(rows).map(\.id) == ["closed", "active", "quiet"])
    }

    @Test func applicationSearchAndSortIncludePreviouslyClosedTraffic() {
        var first = flow("one")
        first.upBytes = 100
        first.finish()
        var second = flow("two")
        second.bundle = "test.editor"
        second.upload = 10
        second.upBytes = 20
        let apps = [first, second].map { row in
            var app = CenterApp(row)
            app.include(row)
            return app
        }
        #expect(CenterQuery(search: "EDITOR").applications(apps).first?.id == second.appID)
        #expect(CenterQuery(status: .closed).applications(apps).map(\.id) == [first.appID])
        #expect(CenterQuery(order: .upload).applications(apps).map(\.id) == [second.appID, first.appID])
        #expect(CenterQuery(order: .upBytes).applications(apps).map(\.id) == [first.appID, second.appID])
        var editor = apps[1]
        var third = flow("three")
        third.bundle = second.bundle
        editor.include(third)
        #expect(CenterQuery(order: .connections).applications([apps[0], editor]).first?.id == second.appID)
    }

    @Test func missingRouteDoesNotAssumeThePreferredLine() {
        var row = flow("one")
        row.route = nil
        #expect(row.pathSummary == "代理 · 线路未知")
        row.action = "direct"
        #expect(row.pathSummary == "直连")
    }

    @Test func summariesGroupByActualRouteAndEntryRatherThanLabels() throws {
        var first = flow("one")
        first.routeID = "line"
        first.downBytes = 120
        first.download = 35
        var second = flow("two", entry: "B")
        second.routeID = first.routeID
        second.bundle = "test.another"
        second.downBytes = 50
        var direct = flow("three", entry: nil)
        direct.action = "direct"
        direct.downBytes = 70
        direct.finish()
        var rejected = flow("four", entry: nil)
        rejected.action = "reject"
        rejected.finish()
        let rows = [first, second, direct, rejected]
        var summary = CenterSummary()
        for item in rows { summary.include(item) }
        #expect(summary.total.count == 4 && summary.total.activeCount == 2)
        #expect(summary.total.downBytes == 240 && summary.download == 35 && summary.total.partial)
        #expect(summary.upload == nil)
        #expect(summary.groups.first { $0.id == .entry("B") }?.traffic.downBytes == 50)
        #expect(summary.groups.first { $0.id == .action("proxy") }?.traffic.downBytes == 170)
        let line = try #require(CenterRouteKey(first))
        #expect(summary.groups.first { $0.id == .route(line) }?.traffic.downBytes == 120)
        #expect(CenterQuery(localTunOnly: true, action: "reject").connections(rows) == [rejected])
        let selected = CenterQuery(route: line)
        #expect(selected.connections(rows) == [first])
        let apps = [CenterApp(first), CenterApp(second)]
        #expect(selected.applications(apps, rows: rows).map(\.id) == [first.appID])
        first.finish()
        #expect(selected.applications(apps, rows: [first, second]).isEmpty)
    }

    @Test(arguments: [ColorScheme.light, .dark])
    func mountedCenterShowsCurrentAndRecentlyClosedConnectionsWithTrafficInNarrowWindow(_ scheme: ColorScheme) throws {
        _ = NSApplication.shared
        let directory = FileManager.default.temporaryDirectory.appending(path: UUID().uuidString)
        defer { try? FileManager.default.removeItem(at: directory) }
        let store = ConfigStore(directory: directory)
        let collection = EntryCollection(store: store) { AppModel(store: $0, control: SimulatedControl()) }
        let model = collection.primary
        let row = TunnelRow(tunnelID: "one", protocol: "HTTP", host: "docs.example", port: 80,
                            openedAt: "2026-01-01T10:00:00.000Z", elapsedMs: 200, openMs: 2,
                            phase: "forwarding", upBytes: 120, downBytes: 810)
        let closed = TunnelRow(tunnelID: "two", protocol: "CONNECT", host: "closed.example", port: 443,
                               openedAt: row.openedAt, elapsedMs: 120, openMs: 20, phase: "closed",
                               upBytes: 160, downBytes: 390)
        let sample = Metrics(seq: 1, sampleTimeMs: 1000, upBytes: 280, downBytes: 1200, activeCount: 1,
                             tunnels: [row], recentClosed: [closed])
        model.ingest(ServiceSnapshot(state: .listening, runID: "sample", metrics: sample))
        collection.center.update(collection.entries)
        let frame = NSRect(x: 0, y: 0, width: 555, height: 520)
        let window = NSWindow(contentRect: frame, styleMask: .borderless, backing: .buffered, defer: false)
        defer { window.contentView = nil }
        func table(in parent: NSView) -> NSTableView? {
            if let table = parent as? NSTableView { return table }
            for child in parent.subviews {
                if let result = table(in: child) { return result }
            }
            return nil
        }
        func mounted(_ content: some View) throws -> NSTableView {
            let view = NSHostingView(rootView: content.environment(model)
                .environment(\.colorScheme, scheme).environment(\.accessibilityEnabled, true)
                .font(.system(size: 17)).frame(width: frame.width, height: frame.height))
            window.contentView = view
            view.layoutSubtreeIfNeeded()
            let list = try #require(table(in: view))
            let visible = try #require(list.enclosingScrollView?.contentView.bounds)
            #expect(list.rect(ofColumn: 0).minX >= visible.minX)
            #expect(list.rect(ofColumn: list.numberOfColumns - 1).maxX <= visible.maxX)
            return list
        }
        let list = try mounted(ConnectionsView())
        try #require(list.numberOfRows == 2)
        try #require(window.makeFirstResponder(list))
        list.selectRowIndexes([0], byExtendingSelection: false)
        // SwiftUI 的原生表格处理方向键，但不实现 NSResponder.moveDown:。
        // 仅将按键交给这个离屏控件，不发送到系统队列或当前活动窗口。
        let arrow = "\u{f701}"
        let event = try #require(NSEvent.keyEvent(with: .keyDown, location: .zero,
            modifierFlags: [.numericPad, .function], timestamp: 0, windowNumber: window.windowNumber,
            context: nil, characters: arrow, charactersIgnoringModifiers: arrow, isARepeat: false, keyCode: 125))
        list.keyDown(with: event)
        #expect(list.selectedRow == 1)
        for scope in [CenterScope.apps, .traffic] {
            let table = try mounted(CenterView(collection: collection, scope: .constant(scope)))
            #expect(table.numberOfRows == 1)
        }
    }

    @Test(arguments: [ColorScheme.light, .dark])
    func pauseFreezesOnlyTheViewAndReopeningUsesTheLatestSample(_ scheme: ColorScheme) async throws {
        let directory = FileManager.default.temporaryDirectory.appending(path: UUID().uuidString)
        defer { try? FileManager.default.removeItem(at: directory) }
        let collection = EntryCollection(store: ConfigStore(directory: directory)) {
            AppModel(store: $0, control: SimulatedControl())
        }
        let model = collection.primary
        let ui = MountedConsole(model, content: ConnectionsView().environment(\.colorScheme, scheme))
        defer { ui.unmount() }
        try await ui.waitUntil { ui.enabled("暂停视图更新") }
        try #require(ui.button("暂停视图更新")?.accessibilityPerformPress?() == true)
        try await ui.waitUntil { ui.enabled("恢复视图更新") }
        let row = TunnelRow(tunnelID: "one", protocol: "HTTP", host: "docs.example", port: 80,
                            openedAt: "2026-01-01T10:00:00.000Z", elapsedMs: 200, openMs: 2,
                            phase: "forwarding", upBytes: 120, downBytes: 810)
        let sample = Metrics(seq: 1, sampleTimeMs: 1000, upBytes: 120, downBytes: 810, activeCount: 1, tunnels: [row])
        model.ingest(ServiceSnapshot(state: .listening, runID: "sample", metrics: sample))
        collection.center.update(collection.entries)
        #expect(collection.center.rows.count == 1)
        #expect(ui.labels.contains("0 条连接"))
        try #require(ui.button("恢复视图更新")?.accessibilityPerformPress?() == true)
        try await ui.waitUntil { ui.labels.contains("1 条连接") }
        let another = MountedConsole(model, content: ConnectionsView().environment(\.colorScheme, scheme))
        defer { another.unmount() }
        #expect(another.labels.contains("1 条连接"))
    }
}
