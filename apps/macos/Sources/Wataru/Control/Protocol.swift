import Foundation

enum ServiceState: String, Codable, Sendable {
    case absent, starting, listening, backoff, stopping, unknown, loading
}

struct EventCursor: Codable, Equatable, Sendable {
    var supervisorID: String
    var seq: Int
    var previousSupervisorID: String?
}

struct Instance: Codable, Equatable, Sendable {
    var supervisorID: String
    var runID: String?
    var state: ServiceState
    /// 默认出口所选的线路，本机直连时为空串。
    var routeID: String
    var configRevision: String

    /// 是否仍是同一次监听。切换出口只更换线路和配置版本，入口进程、端口和已有连接都不变。
    func sharesListener(with other: Instance) -> Bool {
        supervisorID == other.supervisorID && runID == other.runID && state == other.state
    }
}

/// 从运行中的配置换到候选配置的代价，由内核判断。
struct ChangeCost: Decodable, Equatable, Sendable {
    enum Change: String, Decodable, Sendable { case none, live, restart }

    var change: Change
    /// 必须重新监听时，是哪些设置引起的。
    var reasons: [String] = []
}

/// 状态值用于展示。组件或项目升级后可能出现新的取值，不能让整份快照因此无法读取。
protocol LenientValue: RawRepresentable, Decodable, Equatable, Sendable where RawValue == String {
    static var unknown: Self { get }
}

extension LenientValue {
    init(from decoder: Decoder) throws {
        self = Self(rawValue: try decoder.singleValueContainer().decode(String.self)) ?? .unknown
    }
}

/// 内置 UU 的实时状态，全部来自运行中的组件。只在使用 UU 线路时存在。
struct UUStatus: Decodable, Equatable, Sendable {
    enum Session: String, LenientValue {
        case waitingLogin = "waiting_login", connecting, connected, reconnecting, unknown
    }

    enum Identity: String, LenientValue {
        case authorized, loginRequired = "login_required", expired, unknown
    }

    enum Path: String, LenientValue {
        case p2p, relay, unknown
    }

    enum Target: String, LenientValue {
        case accepted, refused, timeout, busy, failed, unknown
    }

    enum Failure: String, LenientValue {
        case waitingTimeout = "waiting_timeout", ackTimeout = "ack_timeout", remoteTimeout = "remote_timeout"
        case remoteRejected = "remote_rejected", malformed, unexpectedReply = "unexpected_reply"
        case cancelled, localBusy = "local_busy", streamFailure = "stream_failure", unknown
    }

    /// 通道统计只属于这次会话；未报告的计数不能当作零。
    struct Channels: Decodable, Equatable, Sendable {
        enum Stage: String, LenientValue {
            case joining, room, toolGranted = "tool_granted", offer, answer, ice, dtls, sctp
            case openingChannels = "opening_channels", ready, unknown
        }
        var stage: Stage?
        var controlAck, fileAck, controlReceived, toolStatus: Bool?
        var synWritten, ackReceived, ignored, invalid: Int?
    }

    /// 组件运行期累计量，可能跨越重连，不能据此推断当前目标已开通。
    struct Mapping: Decodable, Equatable, Sendable {
        var synQueued, ackMatched, ackRejected, remoteTimeouts, ackUnmatched, malformed: Int?
        var waitingTimeouts, ackTimeouts, cancelled, active, opened, failed: Int?
        var bytesSent, bytesReceived: Int?
        var firstFailure, lastFailure: Failure?
    }

    var session: Session
    var identity: Identity
    var generation: Int
    var route: Path
    var deviceOnline: Bool?
    var problem: String?
    var retryAt: String?
    var version: String?
    var targetState: Target?
    var targetFailure: Failure?
    var channels: Channels?
    var mapping: Mapping?
    var componentGeneration: Int?
}

struct ServiceSnapshot: Decodable, Equatable, Sendable {
    struct Exit: Decodable, Equatable {
        var code: Int?
        var signal: String?
        var at: String
    }

    /// 入口正在准备的候选配置。
    struct Switching: Decodable, Equatable {
        var requestID: String
        var routeID: String
    }

    var state: ServiceState
    var seq = 0
    var restartCount = 0
    var childPID: Int32?
    // Not part of diagnostics, backup or the event journal.
    var outside: [String]?
    /// 生效的配置会用到的线路，由内核的计划得出。1.x 的后台不报告。
    var routeIDs: [String]?
    /// 这一代入口换过几次配置。
    var generation: Int?
    var switching: Switching?
    var supervisorID: String?
    var runID: String?
    var requestID: String?
    var routeID: String?
    var configRevision: String?
    var boundAddress: String?
    var boundFamily: String?
    var boundPort: Int?
    var listeningSince: String?
    var retryAt: String?
    var lastExit: Exit?
    var metrics: Metrics?
    var transport: UUStatus?
    var bridge: CaptureBridge?
    var events: [LogEvent] = []
    var cursor: EventCursor?
    var gap = false
    var gapCount: Int?
    var journalError: String?

    var restarting: Bool {
        state == .backoff || (state == .starting && restartCount > 0)
    }

    var instance: Instance? {
        guard let supervisorID, let routeID, let configRevision else { return nil }
        return Instance(supervisorID: supervisorID, runID: runID, state: state,
                        routeID: routeID, configRevision: configRevision)
    }
}

struct DesktopError: LocalizedError, Decodable, Equatable, Sendable {
    var code: String
    var message: String
    var field: String?
    var capability: String?
    var routeID: String?
    var errorDescription: String? { message }

    static let offline = DesktopError(code: "ERR_OFFLINE", message: "无法确认本地服务状态，请检查运行环境并刷新。")
    static let conflict = DesktopError(code: "ERR_CONFLICT", message: "本地服务状态已变化，请刷新后再试。")
}

struct ControlRequest: Encodable, Sendable {
    enum Action: String, Encodable {
        case runtime, identity, preflight, start, snapshot, stop, probe, cancel, uu
        case policyPreview, updateRules, clearLearning, networkChanged, cloudflareLogin
        case apply, checkRoute
        // 以下由网络出口的适配器处理。
        case issue, verify
    }

    var requestID = UUID().uuidString
    var action: Action
    var config: LaunchConfig?
    var identity: Endpoint?
    var routeID: String?
    var configRevision: String?
    var expected: Instance?
    var cursor: EventCursor?
    var probe: ProbeRequest?
    var uu: UUCommand?
    var policy: PolicyProfile?
    var host: String?
    var app: String?
    var networkID: String?
    var cloudflare: AccessCommand?
    /// 只判断切换的代价，不做任何改变。
    var compare: Bool?
    /// 配置相同也重新读取身份文件和规则。
    var reload: Bool?
    /// 等候新线路可用的期限。
    var limitMs: Int?
    var exit: ExitLaunch?
    var serverName: String?
    var directory: String?
}

/// 内置组件的一次性操作。
struct UUCommand: Encodable, Equatable, Sendable {
    enum Name: String, Encodable { case login, devices, logout, status }

    var command: Name
    var helper: String?
    var stateDir: String?
}

/// 在浏览器中登录一个 Access 主机名。
struct AccessCommand: Encodable, Equatable, Sendable {
    var hostname: String
    var helper: String?
    var stateDir: String?
}

struct RuntimeInfo: Decodable, Sendable { let version: String }

struct EmptyResponse: Decodable, Sendable {}

/// 最终应答之前的消息：链路检查的阶段、扫码登录的进展，或者线路仍在准备。
enum ControlProgress: Decodable, Sendable {
    case probe(ProbeProgress)
    case login(UULoginEvent)
    case waiting

    private enum Key: CodingKey { case event, probeID }

    init(from decoder: Decoder) throws {
        let keys = try decoder.container(keyedBy: Key.self)
        if keys.contains(.event) {
            self = .login(try UULoginEvent(from: decoder))
        } else if keys.contains(.probeID) {
            self = .probe(try ProbeProgress(from: decoder))
        } else {
            self = .waiting
        }
    }
}

typealias ProgressHandler = @MainActor @Sendable (ControlProgress) -> Void

/// 仅本机的控制请求。检查与刷新可并行，进程操作由 AppModel 串行化。
@MainActor
protocol DesktopControlling: AnyObject {
    func call<T: Decodable & Sendable>(
        _ request: ControlRequest, using runtime: RuntimeConfig,
        progress: ProgressHandler?
    ) async throws -> T
}

extension DesktopControlling {
    func send<T: Decodable & Sendable>(
        _ request: ControlRequest, using runtime: RuntimeConfig
    ) async throws -> T {
        try await call(request, using: runtime, progress: nil)
    }
}
