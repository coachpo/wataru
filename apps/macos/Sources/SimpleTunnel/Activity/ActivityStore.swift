import Foundation
import Observation

struct RateSample: Equatable {
    let timeMs: Int
    let upload: Double?
    let download: Double?
}

struct ConnectionFilter: Equatable {
    var method = ""
    var search = ""

    var isFiltering: Bool { !method.isEmpty || !search.isEmpty }

    func apply(_ rows: [TunnelRow]) -> [TunnelRow] {
        guard isFiltering else { return rows }
        return rows.filter {
            (method.isEmpty || $0.protocol == method) &&
                (search.isEmpty || $0.target.localizedStandardContains(search))
        }
    }
}

struct LogFilter: Equatable {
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
            return [item.displayMessage, item.stageLabel, item.code, item.target, item.protocol, item.resultCode]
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

    var logFilter = LogFilter()
    var selectedLogID: String?
    private(set) var pausedAt: Date?
    private var frozenLog: [LogEvent]?
    private var frozenGap: String?

    var logRows: [LogEvent] { logFilter.apply(frozenLog ?? recent) }
    var displayedGap: String? { pausedAt == nil ? gapMessage : frozenGap }

    func ingest(runID: String?, metrics: Metrics?, events: [LogEvent], gap: Bool, gapCount: Int? = nil) {
        frame.record(runID: runID, sample: metrics)
        if gap {
            gapMessage = gapCount.map { "部分记录缺失 · 跳过 \($0) 条" } ?? "部分记录缺失"
        }
        guard !events.isEmpty else { return }
        // 控制台恢复订阅时可能再次收到同一段历史。按监管实例与序号去重，不按秒合并。
        var seen = Set(recent.map(\.id))
        let newRows = events.reversed().filter { seen.insert($0.id).inserted }
        guard !newRows.isEmpty else { return }
        recent = Array((newRows + recent).prefix(1_024))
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
    }

    func resumeLogs() {
        if let latest = frozenLog?.first, let oldest = recent.last,
           !recent.contains(where: { $0.id == latest.id }) {
            if latest.supervisorID != oldest.supervisorID {
                gapMessage = "暂停期间监管者已更换，部分记录可能超出显示范围"
            } else if oldest.seq > latest.seq + 1 {
                gapMessage = "部分记录缺失 · 暂停期间跳过 \(oldest.seq - latest.seq - 1) 条"
            }
        }
        pausedAt = nil
        frozenLog = nil
        frozenGap = nil
    }
}
