import Foundation

struct Metrics: Codable, Equatable, Sendable {
    let seq: Int
    let sampleTimeMs: Int
    let upBytes: Int
    let downBytes: Int
    let activeCount: Int
    let tunnels: [TunnelRow]
}

struct TunnelRow: Codable, Equatable, Identifiable, Sendable {
    let tunnelID: String
    let `protocol`: String
    let host: String
    let port: Int
    let openedAt: String
    let elapsedMs: Int
    let openMs: Int
    let phase: String
    let upBytes: Int
    let downBytes: Int

    var id: String { tunnelID }
    var target: String { host.contains(":") ? "[\(host)]:\(port)" : "\(host):\(port)" }
    var phaseLabel: String {
        switch phase {
        case "forwarding": "转发中"
        case "halfClosed": "半关闭"
        case "draining": "排空中"
        default: "未知阶段"
        }
    }
}

struct LogEvent: Codable, Equatable, Identifiable, Sendable {
    let supervisorID: String
    let seq: Int
    let at: String
    let source: String
    let level: String
    let kind: String
    let message: String
    var runID: String?
    var routeID: String?
    var tunnelID: String?
    var probeID: String?
    var caseID: String?
    var `protocol`: String?
    var stage: String?
    var code: String?
    var target: String?
    var resultByte: Int?
    var httpStatus: Int?
    var elapsedMs: Int?
    var count: Int?
    var passedCount: Int?
    var totalCount: Int?

    var id: String { "\(supervisorID):\(seq)" }
    var localTime: String { ActivityFormat.localTime(at) }
    var displayMessage: String {
        if resultByte == 4 { return "目标主机不可达" }
        // 外层会话造成的失败附上原因，与本机连接失败区分。
        guard let problem = code.flatMap(UUProblem.init(rawValue:)), problem.title != message else { return message }
        return "\(message)：\(problem.title)"
    }
    var stageLabel: String {
        if let stage { return stage }
        if let name = self.protocol { return name }
        return source == "daemon" ? "DAEMON" : "—"
    }

    var sourceLabel: String {
        switch source {
        case "daemon": "监管"
        case "probe": "诊断"
        case "client": "客户端"
        case "uu": "UU"
        default: "未知来源"
        }
    }

    var resultCode: String? { resultByte.map { String(format: "0x%02X", $0) } }

    // 仅组合允许导出的结构化字段。原文、目标、文件路径和不透明 ID 都只在本机查看。
    var redactedSummary: String {
        var items: [String] = []
        if let date = ActivityFormat.timestamp(at) {
            items.append(date.ISO8601Format(.init(includingFractionalSeconds: true)))
        }
        if ["INFO", "WARN", "ERROR"].contains(level) { items.append(level) }
        if Self.exportableKinds.contains(kind) { items.append(kind) }
        if let name = self.protocol, ProbeProtocol(rawValue: name) != nil { items.append(name) }
        if let stage, ProbeStage(rawValue: stage) != nil {
            items.append(stage)
        }
        if let code, ActivityFormat.exportableCodes.contains(code) { items.append(code) }
        if let resultCode { items.append("RESULT \(resultCode)") }
        if let httpStatus { items.append("HTTP \(httpStatus)") }
        if let elapsedMs { items.append("\(elapsedMs) ms") }
        if let count { items.append("计数 \(count)") }
        if let passedCount, let totalCount { items.append("通过 \(passedCount)/\(totalCount)") }
        return items.joined(separator: " · ")
    }

    private static let exportableKinds: Set<String> = [
        "service.starting", "service.listening", "service.exited", "service.restarting", "service.stopping",
        "service.stopped", "service.failed", "tunnel.opened", "tunnel.closed", "tunnel.interrupted",
        "tunnel.failed", "http.failed", "client.rejected", "client.dropped", "probe.stage", "probe.succeeded",
        "probe.failed", "probe.cancelled", "probe.summary", "event.gap", "log.gap",
        "uu.connected", "uu.route", "uu.lost", "uu.unavailable", "uu.exited",
    ]
}

enum ActivityFormat {
    static let exportableCodes = Set(UUProblem.allCases.map(\.rawValue)).union([
        "ECONNREFUSED", "ETIMEDOUT", "ECONNRESET", "ENETUNREACH", "EHOSTUNREACH", "EADDRINUSE",
        "ENOTFOUND", "EAI_AGAIN", "EPIPE", "ERR_TLS_CERT_ALTNAME_INVALID", "CERT_HAS_EXPIRED",
        "ERR_TUNNEL_CERTIFICATE", "ERR_TUNNEL_ALPN", "ERR_TUNNEL_TLS_VERSION", "ERR_TUNNEL_AUTH",
        "ERR_SELF", "ERR_TARGET", "ERR_HTTP_STATUS", "ERR_BODY_MISMATCH", "ERR_INCOMPLETE_RESPONSE", "ABORT_ERR",
        "ERR_PROBE_CONFIG", "ERR_PROXY_RESPONSE", "ERR_PROBE", "ERR_PROXY_CONNECT", "HPE_HEADER_OVERFLOW",
        "UNABLE_TO_GET_ISSUER_CERT_LOCALLY", "CERT_NOT_YET_VALID", "SELF_SIGNED_CERT_IN_CHAIN",
        "DEPTH_ZERO_SELF_SIGNED_CERT", "UNABLE_TO_VERIFY_LEAF_SIGNATURE",
        "UNABLE_TO_GET_ISSUER_CERT", "ERR_SSL_TLSV1_ALERT_NO_APPLICATION_PROTOCOL",
    ])

    static func bytes(_ count: Int) -> String {
        size(Double(count))
    }

    static func rate(_ bytesPerSecond: Double?) -> String {
        bytesPerSecond.map { size($0) + "/s" } ?? "—"
    }

    private static func size(_ bytes: Double) -> String {
        let units = ["B", "KB", "MB", "GB", "TB", "PB"]
        var value = bytes
        var unit = 0
        while value >= 1_000 && unit < units.count - 1 {
            unit += 1
            value /= 1_000
        }
        let digits = unit == 0 || value >= 100 ? 0 : (value >= 10 ? 1 : 2)
        let style = FloatingPointFormatStyle<Double>.number
            .locale(Locale(identifier: "zh_CN"))
            .precision(.fractionLength(0...digits))
        return value.formatted(style) + " " + units[unit]
    }

    static func duration(_ milliseconds: Int) -> String {
        let seconds = milliseconds / 1_000
        let clock = String(format: "%02d:%02d", seconds / 60 % 60, seconds % 60)
        return seconds >= 3_600 ? "\(seconds / 3_600):\(clock)" : clock
    }

    static func timestamp(_ iso: String) -> Date? {
        try? Date(iso, strategy: Date.ISO8601FormatStyle(includingFractionalSeconds: true))
    }

    static func localTime(_ iso: String) -> String {
        guard let date = timestamp(iso) else { return "—" }
        return localTime(date)
    }

    static func localTime(_ date: Date) -> String {
        let clock = date.formatted(Date.FormatStyle().hour(.twoDigits(amPM: .omitted)).minute().second()
            .locale(Locale(identifier: "zh_CN")))
        if Calendar.current.isDateInToday(date) { return clock }
        let day = date.formatted(.dateTime.year().month(.twoDigits).day(.twoDigits)
            .locale(Locale(identifier: "zh_CN")))
        return day + " " + clock
    }
}
