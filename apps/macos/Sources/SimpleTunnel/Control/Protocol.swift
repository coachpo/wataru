import Foundation

enum ServiceState: String, Codable, Sendable {
    case absent, starting, listening, backoff, stopping, unknown, loading
}

struct EventCursor: Codable, Equatable, Sendable {
    var supervisorID: String
    var seq: Int
}

struct Instance: Codable, Equatable, Sendable {
    var supervisorID: String
    var runID: String?
    var state: ServiceState
    var routeID: String
    var configRevision: String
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
    var errorDescription: String? { message }

    static let offline = DesktopError(code: "ERR_OFFLINE", message: "无法确认本地服务状态，请检查运行环境并刷新。")
    static let conflict = DesktopError(code: "ERR_CONFLICT", message: "本地服务状态已变化，请刷新后再试。")
}

struct ControlRequest: Encodable, Sendable {
    enum Action: String, Encodable { case runtime, identity, preflight, start, snapshot, stop, probe, cancel }

    var requestID = UUID().uuidString
    var action: Action
    var config: LaunchConfig?
    var identity: Endpoint?
    var routeID: String?
    var configRevision: String?
    var expected: Instance?
    var cursor: EventCursor?
    var probe: ProbeRequest?
}

struct RuntimeInfo: Decodable, Sendable { let version: String }
struct Validated: Decodable, Sendable {
    var fixedTarget: String?
}

typealias ProgressHandler = @MainActor @Sendable (ProbeProgress) -> Void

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
