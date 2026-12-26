import Foundation
import Network

/// 仅用于本次控制台的连接展示，不写入诊断归档或工作区设置。
struct CenterRow: Identifiable, Equatable, Sendable {
    let id: String
    var entryID: String?
    var entryName: String?
    var runID: String?
    var tunnelID: String?
    var host: String
    let port: Int
    var ip: String?
    var realIP: String?
    var sourcePort: Int?
    var sourceIP: String?
    var process: String?
    var bundle: String?
    var signingID: String?
    var pid: Int?
    var path: String?
    var parentBundle: String?
    var originStatus: String?
    var displayName: String?
    var ruleID: String?
    var rule: String?
    var groupID: String?
    var group: String?
    var sourceID: String?
    var origin: String?
    var reason: String?
    var dnsMethod: String?
    var priority: Int?
    var stage: String?
    var routeID: String?
    var endpointID: String?
    var openMs: Int?
    var uuPath: String?
    var endReason: String?
    var endedAt: Date?
    var action: String
    var route: String?
    var carrier: String?
    var endpoint: String?
    var capture: String
    let method: String
    let openedAt: Date
    var sampledAt: Date
    var isActive = true
    var upBytes = 0
    var downBytes = 0
    var upload: Double?
    var download: Double?
    private(set) var previousUp: Int?
    private(set) var previousDown: Int?

    var appID: String {
        if let bundle { return "bundle:" + bundle }
        if let signingID { return "signing:" + signingID }
        if let path { return "path:" + path }
        if let process, let pid { return "process:\(pid):\(process)" }
        return "unknown"
    }

    var appName: String { displayName ?? bundle ?? signingID ?? (appID == "unknown" ? "未知来源" : process) ?? "未知来源" }
    var duration: Int { max(0, Int(((endedAt ?? sampledAt).timeIntervalSince(openedAt) * 1_000).rounded())) }
    var dns: String? {
        if let method = dnsMethod {
            let label = ["ip": "数字地址", "proxy": "出口解析", "local": "本地解析",
                         "custom": "自定义解析", "none": "未解析"][method]
            if let label { return isFakeIP ? "Fake-IP · \(label)" : label }
        }
        if isFakeIP { return action == "proxy" ? "Fake-IP · 出口解析" : "Fake-IP" }
        if host == ip { return "数字地址" }
        if action == "proxy" && !host.isEmpty && port > 0 { return "出口解析" }
        return nil
    }
    var target: String { port > 0 ? authority(host, port) : host }
    var isLocalTun: Bool { capture == "localTun" }

    var isFakeIP: Bool {
        guard isLocalTun, let ip else { return false }
        return Self.isFakeAddress(ip)
    }

    static func isFakeAddress(_ ip: String) -> Bool {
        let v6 = IPv6Address(ip)
        if let address = IPv4Address(ip) ?? (v6?.isIPv4Mapped == true ? v6?.asIPv4 : nil) {
            let bytes = address.rawValue
            return bytes[0] == 198 && (18...19).contains(bytes[1])
        }
        return v6?.rawValue.starts(with: [0xfd, 0x7a, 0x77, 0x61, 0x74, 0x61, 0x72, 0x75]) == true
    }

    mutating func sample(up: Int, down: Int, at: Date, interval: Int?) {
        let sent = up - (previousUp ?? 0)
        let received = down - (previousDown ?? 0)
        if let interval, (1...2_000).contains(interval), previousUp != nil, sent >= 0, received >= 0 {
            upload = Double(sent) * 1_000 / Double(interval)
            download = Double(received) * 1_000 / Double(interval)
        } else {
            upload = nil
            download = nil
        }
        // 计数器回退后仅重建该方向的基线，历史总量不能被重置，也不补算跨越重置的增量。
        upBytes += max(0, sent)
        downBytes += max(0, received)
        previousUp = up
        previousDown = down
        sampledAt = at
    }

    mutating func finish() {
        isActive = false
        upload = nil
        download = nil
    }
}

struct CenterApp: Identifiable, Equatable, Sendable {
    let id: String
    let name: String
    var entryID: String?
    var isLocalTun: Bool
    var isTransparent: Bool
    var process: String?
    let bundle: String?
    let signingID: String?
    var path: String?
    var pid: Int?
    var routes: Set<String> = []
    var count = 0
    var activeCount = 0
    var upBytes = 0
    var downBytes = 0
    var upload: Double?
    var download: Double?

    init(_ row: CenterRow) {
        id = row.appID
        name = row.appName
        entryID = row.entryID
        isLocalTun = row.isLocalTun
        isTransparent = row.capture == "transparent" && row.signingID != nil
        process = row.process
        path = row.path
        pid = row.pid
        bundle = row.bundle
        signingID = row.signingID
    }

    mutating func include(_ row: CenterRow) {
        if entryID != row.entryID { entryID = nil }
        if process != row.process { process = nil }
        if path != row.path { path = nil }
        if pid != row.pid { pid = nil }
        isLocalTun = isLocalTun && row.isLocalTun
        isTransparent = isTransparent && row.capture == "transparent" && row.signingID != nil
        count += 1
        upBytes += row.upBytes
        downBytes += row.downBytes
        guard row.isActive else { return }
        if row.action == "direct" { routes.insert("直连") }
        else if let route = row.route { routes.insert(route) }
        activeCount += 1
        if let rate = row.upload { upload = (upload ?? 0) + rate }
        if let rate = row.download { download = (download ?? 0) + rate }
    }
}
