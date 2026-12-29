import Foundation

extension Configuration {
    /// 自动选路、按规则指定出口时，实际路径可以与选中的检查线路不同。
    func observedRoute(endpointID: String?, routeID: String?) -> Route? {
        routes.first { $0.id == routeID && $0.endpointID == endpointID }
    }
}

struct Metrics: Codable, Equatable, Sendable {
    let seq: Int
    let sampleTimeMs: Int
    let upBytes: Int
    let downBytes: Int
    let activeCount: Int
    let tunnels: [TunnelRow]
    var routes: [RouteHealth]?
    var learned: [LearnedPath]?
    var databaseVersion: String?
    var networkID: String?
    var activeRouteID: String?
    var routePolicy: String?
    var directUpBytes: Int?
    var directDownBytes: Int?
    var proxyUpBytes: Int?
    var proxyDownBytes: Int?
    var recentClosed: [TunnelRow]?

    var networkTitle: String? {
        guard let name = networkID?.split(separator: "/").first else { return nil }
        return NetworkCategory(rawValue: String(name))?.title
    }

    var routingTitle: String? {
        guard let policy = routePolicy.flatMap(RoutePolicy.init(rawValue:)) else { return nil }
        return [networkTitle, policy.title].compactMap { $0 }.joined(separator: " · ")
    }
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
    var app: String?
    var capture: String?
    var action: String?
    var reason: String?
    var ruleID: String?
    var endpointID: String?
    var routeID: String?
    var peerHost: String?
    var peerPort: Int?
    var localHost: String?
    var localPort: Int?
    var realIP: String?

    var id: String { tunnelID }
    var target: String {
        if self.protocol == "IP" { return "IP 隧道 · \(host)" }
        return port > 0 ? authority(host, port) : host
    }
    var actionLabel: String { action.flatMap(RuleAction.init(rawValue:))?.title ?? "未知" }
    var captureLabel: String { capture.flatMap(CaptureMode.init(rawValue:))?.title ?? "未知" }
    var transportLabel: String {
        switch self.protocol {
        case "SOCKS5", "HTTP", "CONNECT": "TCP · \(self.protocol)"
        default: self.protocol
        }
    }

    func pathLabel(_ config: Configuration) -> String {
        guard action == "proxy" else { return actionLabel }
        let endpoint = config.endpoints.first { $0.id == endpointID }?.name ?? endpointID ?? "出口未知"
        let route = config.observedRoute(endpointID: endpointID, routeID: routeID)?.name ?? routeID ?? "线路未知"
        return "代理 · \(endpoint) · \(route)"
    }

    func carrierLabel(_ config: Configuration) -> String? {
        guard action == "proxy" else { return nil }
        return config.observedRoute(endpointID: endpointID, routeID: routeID)?.transport.title
    }

    func ruleLabel(_ config: Configuration) -> String {
        if let reason { return reason }
        guard let ruleID else { return "未知" }
        guard let rule = config.policy.rules.first(where: { $0.id == ruleID }) else { return ruleID }
        return "\(rule.type.title) · \(rule.value)"
    }

    var phaseLabel: String {
        switch phase {
        case "forwarding": "转发中"
        case "halfClosed": "半关闭"
        case "draining": "排空中"
        case "closed": "已关闭"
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
    var app: String?
    var capture: String?
    var action: String?
    var reason: String?
    var ruleID: String?
    var endpointID: String?

    var id: String { "\(supervisorID):\(seq)" }
    var localTime: String { ActivityFormat.localTime(at) }
    var displayMessage: String {
        if resultByte == 4 { return "目标主机不可达" }
        switch code {
        case "ERR_TUNNEL_CAPABILITY": return "出口未启用所需能力，请检查 UDP 或 IP 隧道配置"
        case "ERR_TUN_DEVICE": return "出口虚拟接口未就绪，请检查占用、权限和转发设置"
        case "ERR_PACKET_CANCELLED": return "对端已取消数据报会话"
        case "ERR_TARGET_DNS": return "出口解析 UDP 目标失败"
        case "ERR_POLICY_REJECT": return "已按分流规则拒绝"
        case "ERR_ROUTE_RULE": return "规则指定的出口或线路不可用"
        case "ERR_ROUTE_UNAVAILABLE": return "没有符合策略的可用线路"
        default: break
        }
        if let message = CloudflareIssue.message(for: code) { return message }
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
        case "cloudflare": "Cloudflare"
        case "tcp": "TCP"
        default: "未知来源"
        }
    }

    /// 历史事件没有保存传输类型，不能用改过的线路为旧进程补写路径。
    func observedPath(config: Configuration, currentRun: String?) -> String? {
        guard action == "proxy", let endpointID else { return nil }
        let active = runID != nil && runID == currentRun
        let route = active ? config.observedRoute(endpointID: endpointID, routeID: routeID) : nil
        let name = active ? config.endpoints.first(where: { $0.id == endpointID })?.name : nil
        let origin = "出口：\(name ?? endpointID) · 线路：\(route?.name ?? routeID ?? "未知")"
        if let route { return "\(origin) · \(route.transport.title)" }
        return origin
    }

    /// 短连接可能在两次采样之间结束，保留当时的决策，不按当前规则重新判断。
    var targetRule: PolicyRule? {
        guard source == "client", tunnelID != nil, let target,
              let action = action.flatMap(RuleAction.init(rawValue:)),
              self.protocol != "IP", self.protocol != "TCP" || capture == "transparent",
              let colon = target.lastIndex(of: ":"), let port = Int(target[target.index(after: colon)...]),
              (1...65535).contains(port) else { return nil }
        var host = target[..<colon]
        if host.hasPrefix("[") && host.hasSuffix("]") { host = host.dropFirst().dropLast() }
        guard !host.isEmpty else { return nil }
        return .target(String(host), action: action)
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
        if let name = self.protocol, ProbeProtocol(rawValue: name) != nil || ["UDP", "IP"].contains(name) {
            items.append(name)
        }
        if let stage, ProbeStage(rawValue: stage) != nil || ["DNS", "DIRECT", "TRANSPORT"].contains(stage) {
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
        "tunnel.failed", "tunnel.rejected", "http.failed", "client.rejected", "client.dropped", "probe.stage", "probe.succeeded",
        "probe.failed", "probe.cancelled", "probe.summary", "event.gap", "log.gap",
        "uu.connected", "uu.route", "uu.lost", "uu.unavailable", "uu.exited", "route.state",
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
        "ERR_TUNNEL_CAPABILITY", "ERR_TUN_DEVICE", "ERR_PACKET_PROTOCOL", "ERR_PACKET_CANCELLED", "ERR_TARGET_DNS",
        "ERR_ROUTE_RULE", "ERR_ROUTE_UNAVAILABLE", "ERR_POLICY_REJECT",
        "ERR_CLOUDFLARE_LOGIN_REQUIRED", "ERR_CLOUDFLARE_DENIED", "ERR_CLOUDFLARE_BROWSER",
        "ERR_CLOUDFLARE_CONNECT", "ERR_CLOUDFLARE_HELPER", "ERR_CLOUDFLARE_LISTENER",
        "ERR_CLOUDFLARE_LOGIN_FAILED", "ERR_CLOUDFLARE_LOGIN_TIMEOUT",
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
