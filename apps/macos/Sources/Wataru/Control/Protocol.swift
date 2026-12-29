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
    var routeID: String
    var configRevision: String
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

    var state: ServiceState
    var seq = 0
    var restartCount = 0
    var childPID: Int32?
    // Not part of diagnostics, backup or the event journal.
    var outside: [String]?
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
    var port: Int?
    var networkID: String?
    var cloudflare: LaunchConfig.Cloudflare?
}

/// 内置组件的一次性操作。
struct UUCommand: Encodable, Equatable, Sendable {
    enum Name: String, Encodable { case login, devices, logout, status }

    var command: Name
    var helper: String?
    var stateDir: String?
}

struct RuntimeInfo: Decodable, Sendable { let version: String }
struct Validated: Decodable, Sendable {
    var fixedTarget: String?
    var uu: LaunchConfig.UU?
    var cloudflare: LaunchConfig.Cloudflare?
    var selectedRouteID: String?
}

struct EmptyResponse: Decodable, Sendable {}

/// 最终应答之前的消息：链路检查的阶段，或扫码登录的进展。
enum ControlProgress: Decodable, Sendable {
    case probe(ProbeProgress)
    case login(UULoginEvent)

    private enum Key: CodingKey { case event }

    init(from decoder: Decoder) throws {
        let isLogin = try decoder.container(keyedBy: Key.self).contains(.event)
        self = isLogin ? .login(try UULoginEvent(from: decoder)) : .probe(try ProbeProgress(from: decoder))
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
