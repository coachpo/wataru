import Foundation
import Observation

struct RateSample: Equatable {
    let timeMs: Int
    let upload: Double?
    let download: Double?
}

struct ConnectionFilter: Hashable {
    var method = ""
    var search = ""
    var action = ""

    var isFiltering: Bool { !method.isEmpty || !search.isEmpty || !action.isEmpty }

    func apply(_ rows: [TunnelRow]) -> [TunnelRow] {
        guard isFiltering else { return rows }
        return rows.filter { row in
            guard method.isEmpty || row.protocol == method,
                  action.isEmpty || row.action == action else { return false }
            return search.isEmpty || [row.target, row.app, row.reason].contains {
                $0?.localizedStandardContains(search) == true
            }
        }
    }
}

struct LogFilter: Hashable {
    var level = ""
    var source = ""
    var search = ""
    var probeID: String?
    var caseID: String?

    func apply(_ events: [LogEvent]) -> [LogEvent] {
        guard self != LogFilter() else { return events }
        return events.filter { item in
            if !level.isEmpty && level != item.level { return false }
            if !source.isEmpty && source != item.source { return false }
            if let probeID, item.probeID != probeID { return false }
            if let caseID, probeID == nil || item.caseID != caseID { return false }
            guard !search.isEmpty else { return true }
            return [item.displayMessage, item.stageLabel, item.code, item.target, item.protocol, item.resultCode, item.app, item.reason]
                .contains { $0?.localizedStandardContains(search) == true }
        }
    }
}

struct ActivityFrame {
    private(set) var runID: String?
    private(set) var metrics: Metrics?
    private(set) var rates: [RateSample] = []
    private(set) var sampledAt = Date.now

    mutating func record(runID: String?, sample: Metrics?) {
        guard let runID, let sample else {
            self = ActivityFrame()
            return
        }
        if self.runID != runID {
            self = ActivityFrame()
            self.runID = runID
        }
        if let metrics, metrics.seq >= sample.seq { return }

        let now = sample.sampleTimeMs
        var upload: Double?
        var download: Double?
        if let previous = metrics, previous.seq + 1 == sample.seq,
           !rates.isEmpty, sample.upBytes >= previous.upBytes, sample.downBytes >= previous.downBytes {
            let interval = now - previous.sampleTimeMs
            // 一秒采样；超过两个周期视作断档，不能用跨段平均值填平休眠或丢样。
            if interval > 0 && interval <= 2_000 {
                upload = Double(sample.upBytes - previous.upBytes) * 1_000 / Double(interval)
                download = Double(sample.downBytes - previous.downBytes) * 1_000 / Double(interval)
            }
        }
        rates.removeAll { $0.timeMs < now - 60_000 }
        rates.append(RateSample(timeMs: now, upload: upload, download: download))
        metrics = sample
        sampledAt = .now
    }

    mutating func clearRates() {
        rates.removeAll()
    }
}

@MainActor
@Observable
final class ActivityStore {
    private(set) var frame = ActivityFrame()
    private(set) var recent: [LogEvent] = []
    private(set) var gapMessage: String?
    @ObservationIgnored private(set) var cursor: EventCursor?

    var logFilter = LogFilter()
    var showRawLog = false
    var selectedLogID: String?
    private(set) var pausedAt: Date?
    private var frozenLog: [LogEvent]?
    private var frozenGap: String?
    @ObservationIgnored private var receivedWhilePaused = 0
    @ObservationIgnored private var missedWhilePaused: Int? = 0

    var logRows: [LogEvent] { logFilter.apply(frozenLog ?? recent) }
    var displayedGap: String? { pausedAt == nil ? gapMessage : frozenGap }

    func ingest(runID: String?, metrics: Metrics?, events: [LogEvent], gap: Bool,
                gapCount: Int? = nil, cursor: EventCursor? = nil) {
        frame.record(runID: runID, sample: metrics)
        if gap {
            gapMessage = gapCount.map { "部分记录缺失 · 跳过 \($0) 条" } ?? "部分记录缺失"
            if pausedAt != nil, let missed = missedWhilePaused {
                missedWhilePaused = gapCount.map { missed + $0 }
            }
        }
        guard !events.isEmpty else { return }
        var seen = Set<String>()
        let newRows = freshEvents(in: events).reversed().filter { seen.insert($0.id).inserted }
        guard !newRows.isEmpty else { return }
        if pausedAt != nil { receivedWhilePaused += newRows.count }
        recent = Array((newRows + recent).prefix(1_024))
        if let cursor { self.cursor = cursor }
    }

    // 启动回执带完整历史。游标记下的磁盘边界可能已完全移出实时窗口，仍属旧记录。
    // 按日志顺序找到最后一段已知监管者，只比较同代序号；新监管者从 1 重新计数。
    private func freshEvents(in events: [LogEvent]) -> ArraySlice<LogEvent> {
        var known = Set(recent.map(\.supervisorID))
        if let previous = cursor?.previousSupervisorID { known.insert(previous) }
        guard let latest = recent.first,
              let overlap = events.lastIndex(where: { known.contains($0.supervisorID) }),
              let replay = events[...overlap].lastIndex(where: {
                  $0.supervisorID != latest.supervisorID || $0.seq <= latest.seq
              }) else { return events[...] }
        return events[(replay + 1)...]
    }

    func resetRates() {
        frame.clearRates()
    }

    func filterLogs(probeID: String?, caseID: String?) {
        resumeLogs()
        selectedLogID = nil
        logFilter = LogFilter(probeID: probeID, caseID: caseID)
    }

    func showLog(_ event: LogEvent) {
        filterLogs(probeID: nil, caseID: nil)
        selectedLogID = event.id
    }

    func pauseLogs() {
        pausedAt = .now
        frozenLog = recent
        frozenGap = gapMessage
        receivedWhilePaused = 0
        missedWhilePaused = 0
    }

    func resumeLogs() {
        guard pausedAt != nil else { return }
        // 暂停时可能还没有首条记录，监管者也可能更换，不能靠序号相减推断未显示的条数。
        if let missedWhilePaused {
            let skipped = missedWhilePaused + max(0, receivedWhilePaused - recent.count)
            if skipped > 0 { gapMessage = "部分记录缺失 · 暂停期间跳过 \(skipped) 条" }
        } else {
            gapMessage = "暂停期间部分记录缺失"
        }
        pausedAt = nil
        frozenLog = nil
        frozenGap = nil
    }
}
