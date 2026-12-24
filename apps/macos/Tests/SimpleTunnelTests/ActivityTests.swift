import Foundation
import Testing
@testable import SimpleTunnel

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

    @Test func displaysDecimalBytesHoursAndUnavailableRates() {
        #expect(ActivityFormat.bytes(1_240_000_000) == "1.24 GB")
        #expect(ActivityFormat.duration(3_661_250) == "1:01:01")
        #expect(ActivityFormat.rate(nil) == "—")
        #expect(ActivityFormat.rate(0) == "0 B/s")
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
