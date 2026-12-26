import Foundation
import Network

/// 私有管道允许逐事件迟到和丢失。只按同一会话中的数字请求标识合并，不拼接日志文本。
struct CenterEvent: Decodable {
    let event: String
    let id: Int
    var action, entryID, ruleID, sourceID, reason: String?
    var success: Bool?
    var latencyMs: Double?
    var host, process, bundle, groupID: String?
    var pid: Int?
    var processPath, signingID, appName, parentBundle, originStatus: String?
    var dnsMethod, resolvedIP, sourceIP: String?
    var phase, ip, realIP: String?
    var proxyPort, peerPort, port, sourcePort: Int?
    var openedAtMs, sampledAtMs, upBytes, downBytes: Int?
}

struct CenterSocket: Hashable {
    let run: String
    let listener: Int
    let peer: Int
}

struct CenterFlow {
    var decision: CenterEvent?
    var origin: CenterEvent?
    var sample: CenterEvent?
    var actualEntry: String?
    var rule: String?
    var priority: Int?
    var subscription: String?
    var openMs: Int?
    var socket: CenterSocket?
    var matchedID: String?
    var closed = false
    var seen = Date.now

    mutating func receive(_ event: CenterEvent, rules: [String: (Int, String)]) {
        seen = .now
        switch event.event {
        case "decision":
            guard decision == nil else { return }
            decision = event
            if event.sourceID == "recommended" {
                rule = LocalTunDecisionSummary.recommendedTitle(event.ruleID)
            } else if event.sourceID != nil {
                priority = event.ruleID.flatMap(Int.init)
                rule = priority.map { "订阅规则 · 第 \($0) 行" } ?? "订阅规则"
            } else if let id = event.ruleID {
                rule = rules[id]?.1 ?? id
                priority = rules[id]?.0
            } else if event.reason == "default" {
                rule = "默认动作"
            }
        case "origin":
            origin = event
        case "result":
            // 首个候选可能不可用，只有成功回执才能绑定实际走过的入口。
            if event.success == true {
                actualEntry = event.entryID
                if let ms = event.latencyMs, (0...Double(Int32.max)).contains(ms) { openMs = Int(ms.rounded()) }
            }
        case "flow":
            guard !closed, let port = event.port, (1...65535).contains(port),
                  let opened = event.openedAtMs, opened >= 0, let ip = event.ip,
                  let at = event.sampledAtMs, at >= opened,
                  let up = event.upBytes, let down = event.downBytes, up >= 0, down >= 0,
                  ["open", "sample", "close"].contains(event.phase ?? "") else { return }
            if let sample {
                guard sample.port == port, sample.ip == ip, sample.openedAtMs == opened,
                      sample.proxyPort == event.proxyPort, sample.peerPort == event.peerPort,
                      let previous = sample.sampledAtMs, at >= previous else { return }
            }
            sample = event
            closed = event.phase == "close"
        default: break
        }
    }

    var needsProxy: Bool { sample?.proxyPort != nil && decision?.action == "proxy" }

    func matches(_ row: CenterRow, startMs: Int) -> Bool {
        guard let sample, let opened = sample.openedAtMs, let host = origin?.host,
              row.entryID == actualEntry, row.method == "SOCKS5", row.action == "proxy",
              row.port == sample.port, row.host.lowercased() == host.lowercased() else { return false }
        // 内核在 SOCKS 请求后才开始计时。限制本地握手误差，端口复用时不推测归属。
        return startMs >= opened - 100 && startMs - 1_000 <= opened
    }

    func decorate(_ row: inout CenterRow, groups: [String: String]) {
        row.host = origin?.host ?? row.host
        row.ip = sample?.ip ?? origin?.ip
        row.sourcePort = sample?.sourcePort ?? origin?.sourcePort
        row.sourceIP = origin?.sourceIP
        row.process = origin?.process
        row.bundle = origin?.bundle
        row.signingID = origin?.signingID
        row.pid = origin?.pid
        row.path = origin?.processPath
        row.parentBundle = origin?.parentBundle
        row.displayName = origin?.appName
        row.originStatus = origin?.originStatus
        row.dnsMethod = origin?.dnsMethod
        row.capture = "localTun"
        row.ruleID = decision?.ruleID
        row.rule = rule
        row.sourceID = decision?.sourceID
        row.reason = decision?.reason
        row.priority = priority
        row.openMs = openMs ?? row.openMs
        if decision?.sourceID == "recommended" { row.origin = "内置推荐" }
        else if decision?.sourceID != nil { row.origin = subscription.map { "订阅 · " + $0 } ?? "订阅" }
        else if decision?.ruleID != nil { row.origin = "本地规则" }
        else if decision?.reason == "default" { row.origin = "默认策略" }
        row.groupID = origin?.groupID
        row.group = origin?.groupID.flatMap { groups[$0] }
        if let ip = sample?.realIP ?? origin?.resolvedIP, !CenterRow.isFakeAddress(ip) { row.realIP = ip }
    }
}

final class CenterSession {
    let id: UUID
    let groups: [String: String]
    var rules: [String: (Int, String)] = [:]
    var flows: [Int: CenterFlow] = [:]
    var sockets: [CenterSocket: Set<Int>] = [:]

    init(id: UUID, settings: LocalTunSettings) {
        self.id = id
        groups = Dictionary(settings.groups.map { ($0.target, $0.name) }, uniquingKeysWith: { first, _ in first })
        update(settings.rules)
    }

    func update(_ values: [LocalTunRule]) {
        rules = Dictionary(values.enumerated().map { index, rule in
            (rule.id, (index + 1, "\(rule.type.title) · \(rule.value)"))
        }, uniquingKeysWith: { first, _ in first })
    }

    func discard(_ key: Int) {
        guard let socket = flows.removeValue(forKey: key)?.socket else { return }
        sockets[socket]?.remove(key)
        if sockets[socket]?.isEmpty == true { sockets[socket] = nil }
    }
}
