import Foundation

/// 交给出口适配器的设置。
struct ExitLaunch: Encodable, Equatable, Sendable {
    struct Connector: Encodable, Equatable, Sendable {
        /// 发送时才补入，随应用位置变化。
        var helper: String?
        var stateDir: String
        var tokenFile: String
    }

    var serverName: String
    var listenHost: String
    var listenPort: Int
    var identityDir: String
    var udp: Bool
    var connector: Connector?
}

/// 可以交给客户端的身份内容。不含服务器私钥及其位置。
struct ExitIdentity: Decodable, Equatable, Sendable {
    let expires: String
    let fingerprint: String
    let tokenFile: String
    var caFile: String?

    var expiry: Date? { ActivityFormat.timestamp(expires) }
}

/// 以客户端身份核对正在运行的出口得到的结果。
struct ExitVerification: Decodable, Equatable, Sendable {
    struct Capabilities: Decodable, Equatable, Sendable {
        var udp: Bool
        var ip: Bool
    }

    let capabilities: Capabilities
    let peer: String
}

struct ExitMetrics: Decodable, Equatable, Sendable {
    struct Totals: Decodable, Equatable, Sendable {
        var connections = 0
        var upBytes = 0
        var downBytes = 0
    }

    struct Connection: Decodable, Equatable, Identifiable, Sendable {
        let id: Int
        let kind: String
        let peer: String
        var target: String?
        let openedAt: String
        let elapsedMs: Int
        let upBytes: Int
        let downBytes: Int
    }

    var udp = false
    var totals = Totals()
    var active: [Connection] = []
}

/// 出口后台的快照。它的连接由出口一侧计量，和本地入口的采样不是同一回事。
struct ExitSnapshot: Decodable, Equatable, Sendable {
    struct Connector: Decodable, Equatable, Sendable {
        var state: String
        var code: String?
        var retryAt: String?

        var status: OutboundStatus {
            switch state {
            case "ready": .init(level: .good, text: "已连接 Cloudflare")
            case "starting": .init(level: .progress, text: "正在连接 Cloudflare")
            case "failed": .init(level: .bad, text: problem ?? "连接器已停止")
            case "backoff": .init(level: .bad, text: [problem ?? "连接中断", "等待重试"].joined(separator: "，"))
            default: .init(level: .unknown, text: "未启动")
            }
        }

        private var problem: String? {
            switch code {
            case "ERR_CLOUDFLARE_TOKEN": "连接器令牌无效，请重新选择令牌文件"
            case "ERR_CLOUDFLARE_EDGE": "无法连接 Cloudflare 边缘"
            case "ERR_CLOUDFLARE_REFUSED": "Cloudflare 拒绝了此连接器"
            case let code?: CloudflareIssue.message(for: code) ?? code
            case nil: nil
            }
        }
    }

    var state: ServiceState
    var supervisorID: String?
    var runID: String?
    var requestID: String?
    var routeID: String?
    var configRevision: String?
    var restartCount = 0
    var retryAt: String?
    var boundAddress: String?
    var boundPort: Int?
    var listeningSince: String?
    var metrics: ExitMetrics?
    var connector: Connector?
    var events: [LogEvent] = []
    var cursor: EventCursor?
    var gap = false
    var gapCount: Int?

    var instance: Instance? {
        guard let supervisorID, let routeID, let configRevision else { return nil }
        return Instance(supervisorID: supervisorID, runID: runID, state: state,
                        routeID: routeID, configRevision: configRevision)
    }
}
