import Foundation
import Observation

typealias ProbeProgressHandler = @MainActor @Sendable (ProbeProgress) -> Void
typealias ProbeRunner = @MainActor (ProbeRequest, @escaping ProbeProgressHandler) async throws -> ProbeResponse

enum ProbeStepStatus {
    case pending, checking, passed, failed, cancelled, unknown
}

@Observable @MainActor
final class ProbeController {
    private enum State {
        case idle, checking, passed, failed, cancelled, stale, unavailable, rejected
    }

    private var state: State = .idle
    private(set) var request: ProbeRequest?
    private(set) var results: [String: ProbeProgress] = [:]
    private(set) var retryAttempt: Int?
    private(set) var remainingSeconds = 0
    private var pinnedID: String?

    @ObservationIgnored private var task: Task<Void, Never>?
    @ObservationIgnored private var pendingCalls = 0
    private let tick: @Sendable () async throws -> Void
    private var usedOptions: ProbeOptions?

    init(tick: @escaping @Sendable () async throws -> Void = { try await Task.sleep(for: .seconds(1)) }) {
        self.tick = tick
    }

    var idle: Bool { state == .idle }
    var isRunning: Bool { state == .checking }
    // 点击取消会立即结束前台进度，但后台派单要等控制通道完成撤销。
    var awaitingCompletion: Bool { isRunning || pendingCalls > 0 }
    var resultUnavailable: Bool { state == .unavailable }
    var isRetrying: Bool { isRunning && retryAttempt != nil }
    var cancelled: Bool { state == .cancelled }
    var passed: Bool? {
        switch state {
        case .failed, .unavailable, .rejected: false
        case .passed: true
        default: nil
        }
    }

    var failure: ProbeProgress? {
        guard state == .failed else { return nil }
        return ordered.first { $0.outcome == .failed }
    }

    var canReview: Bool {
        usedOptions != nil && request?.mode == .quick && retryAttempt == nil && canRetry
    }

    /// 只有到达出口之前的临时故障会自行恢复，之后的失败重试也不会改变结果。
    var canRetry: Bool {
        failure?.retryable == true && (failure?.stage == .uu || failure?.stage == .transport)
    }

    var failureStage: String? { failure?.stage.rawValue }
    var rejectedOptions: ProbeFinding? {
        state == .rejected ? .invalidOptions(fixed: request?.mode == .fixed) : nil
    }
    func finding(for route: Route?) -> ProbeFinding? { rejectedOptions ?? failure?.finding(for: route) }
    var repair: ProbeRepair? { finding(for: nil)?.repair }
    var currentStage: String? { current?.stage.rawValue }
    var timeText: String? { ordered.last?.timeText }
    var durationText: String? {
        let durations = ordered.compactMap(\.elapsedMs)
        return durations.isEmpty || isRunning ? nil : "\(durations.reduce(0, +)) ms"
    }

    private var ordered: [ProbeProgress] {
        request?.cases.compactMap { results[$0.caseID] } ?? []
    }

    private var current: ProbeProgress? {
        isRunning ? ordered.first { $0.outcome == nil } : nil
    }

    var summary: String {
        switch state {
        case .idle: "未检查"
        case .checking: isRetrying ? "正在自动复检" : "正在检查链路"
        case .passed: request?.mode == .fixed ? "TCP 建链成功" : "最近检查通过"
        case .failed: "线路检查失败"
        case .cancelled: "已取消检查"
        case .stale: "需重新检查"
        case .unavailable: "检查结果不可用"
        case .rejected: "检查参数无效"
        }
    }

    var detail: String? {
        switch state {
        case .checking:
            let stage = remainingSeconds > 0 ? "\(remainingSeconds) 秒后检查" : current?.stage.title ?? "正在准备"
            if let retryAttempt { return "第 \(retryAttempt) 次 · \(stage)" }
            if let current { return "\(current.protocol.title) · \(stage)" }
            return stage
        case .failed:
            return failure?.finding?.title
        case .rejected:
            return rejectedOptions?.suggestion
        case .unavailable:
            return "无法确认完整结果，请刷新本地状态。"
        default:
            return nil
        }
    }

    // 跟随正在检查的分项；用户手动选择后，后续分项回执不再改变选择。
    var selectedID: String? {
        get { pinnedID ?? failure?.caseID ?? current?.caseID ?? request?.cases.first?.id }
        set { pinnedID = newValue }
    }

    var selectedItem: ProbeRequest.Item? {
        request?.cases.first { $0.caseID == selectedID }
    }

    var selectedResult: ProbeProgress? { selectedItem.flatMap { results[$0.caseID] } }

    func status(at stage: ProbeStage) -> ProbeStepStatus {
        status(at: stage, result: selectedResult)
    }

    // 路线摘要描述整轮检查，切换诊断分项不能改变它。
    func fullSummary(at stage: ProbeStage) -> (status: ProbeStepStatus, text: String)? {
        guard let request, request.mode == .full, rejectedOptions == nil else { return nil }
        if resultUnavailable { return (.unknown, "状态未知") }
        let statuses = ordered.map { self.status(at: stage, result: $0) }
        let count = statuses.filter { $0 == .passed }.count
        let status: ProbeStepStatus
        if cancelled { status = .cancelled }
        else if isRunning { status = .checking }
        else if statuses.contains(.failed) { status = .failed }
        else { status = count == request.cases.count ? .passed : .pending }
        let time = timeText.map { " · 检查于 \($0)" } ?? ""
        return (status, "检查 \(count)/\(request.cases.count) 项通过" + (isRunning ? "" : time))
    }

    private func status(at stage: ProbeStage, result: ProbeProgress?) -> ProbeStepStatus {
        guard let result else {
            return state == .unavailable ? .unknown : .pending
        }
        if result.stage != stage {
            return ProbeStage.allCases.prefix(while: { $0 != result.stage }).contains(stage) ? .passed : .pending
        }
        switch result.outcome {
        case .succeeded: return .passed
        case .failed: return .failed
        case .cancelled: return .cancelled
        case nil: return cancelled ? .cancelled : isRunning ? .checking : .unknown
        }
    }

    var passedCount: Int { ordered.filter { $0.outcome == .succeeded }.count }

    func caseLabel(_ item: ProbeRequest.Item) -> String {
        switch results[item.id]?.outcome {
        case .succeeded: "通过"
        case .failed: "失败"
        case .cancelled: "取消"
        case nil:
            if resultUnavailable { "未知" }
            else if results[item.id] == nil { "未执行" }
            else { isRunning ? "检查中" : "未知" }
        }
    }

    var report: String {
        let missing = state == .unavailable ? "状态未知" : "未执行"
        let rows = request?.cases.map { results[$0.caseID]?.reportLine ?? "\($0.protocol.title) · \(missing)" } ?? []
        return ([summary] + rows).joined(separator: "\n")
    }

    func start(options: ProbeOptions, run: @escaping ProbeRunner) {
        guard !isRunning, let request = ProbeRequest(options) else { return }
        usedOptions = options
        begin(request, retry: nil, run: run)
    }

    func startFixed(run: @escaping ProbeRunner) {
        guard !isRunning else { return }
        usedOptions = nil
        begin(.fixed, retry: nil, run: run)
    }

    func startAutomaticReview(run: @escaping ProbeRunner) {
        guard canReview, let options = usedOptions, let request = ProbeRequest(options) else { return }
        begin(request, retry: 1, run: run)
    }

    func cancel() {
        guard isRunning else { return }
        task?.cancel()
        task = nil
        if let current { results[current.caseID]?.outcome = .cancelled }
        state = .cancelled
        remainingSeconds = 0
    }

    /// 配置、运行实例或网络环境变化时，由共享状态源使所有旧回执失效。
    func reset() {
        cancel()
        state = .idle
        request = nil
        usedOptions = nil
        results.removeAll()
        selectedID = nil
        retryAttempt = nil
    }

    func invalidate() {
        guard request != nil else { return }
        reset()
        state = .stale
    }

    static let retryDelays = [2, 5, 10]

    /// 后台只发布已结束的一轮，不改变手动检查的进度、分项选择或复检次数。
    static func measure(_ request: ProbeRequest, run: ProbeRunner) async -> ProbeController {
        let check = ProbeController()
        check.prepare(request, retry: nil)
        await check.execute(request, run: run)
        return check
    }

    private func prepare(_ request: ProbeRequest, retry: Int?) {
        self.request = request
        state = .checking
        selectedID = nil
        results.removeAll()
        retryAttempt = retry
        remainingSeconds = retry.map { Self.retryDelays[$0 - 1] } ?? 0
    }

    private func begin(_ request: ProbeRequest, retry: Int?, run: @escaping ProbeRunner) {
        prepare(request, retry: retry)
        task = Task {
            await execute(request, run: run)
            guard !Task.isCancelled else { return }
            if let retry, retry < Self.retryDelays.count, canRetry, let usedOptions, let next = ProbeRequest(usedOptions) {
                begin(next, retry: retry + 1, run: run)
            } else {
                task = nil
            }
        }
    }

    private func execute(_ request: ProbeRequest, run: ProbeRunner) async {
        do {
            while remainingSeconds > 0 {
                try await tick()
                try Task.checkCancellation()
                remainingSeconds -= 1
            }
            try Task.checkCancellation()
            pendingCalls += 1
            defer { pendingCalls -= 1 }
            let response = try await run(request) { [weak self] update in
                self?.receive(update)
            }
            try Task.checkCancellation()
            finish(response, for: request)
        } catch {
            guard !Task.isCancelled else { return }
            if error is CancellationError {
                state = .cancelled
            } else if (error as? DesktopError)?.code == "ERR_PROBE_CONFIG" {
                // 整轮请求在本地校验时已被拒绝，既没有丢回执，也没有执行任何分项。
                results.removeAll()
                state = .rejected
            } else {
                unavailable()
            }
        }
    }

    private func receive(_ update: ProbeProgress) {
        guard isRunning, let request, update.probeID == request.probeID,
              request.cases.contains(where: { $0.id == update.caseID && $0.protocol == update.protocol }),
              results[update.caseID]?.outcome == nil else { return }
        results[update.caseID] = update
    }

    private func unavailable() {
        // 只有完整检查中已结束的独立分项仍有参考价值。不能靠遗留进度推断出口 TLS 已通过。
        results = request?.mode == .full ? results.filter { $0.value.outcome != nil } : [:]
        state = .unavailable
    }

    private func finish(_ response: ProbeResponse, for request: ProbeRequest) {
        // 分项进度不是最终结果。完整检查缺项或串单时不能以唯一通过的末项代替全量成功。
        guard response.probeID == request.probeID else { unavailable(); return }
        for item in response.results { receive(item) }
        if response.results.contains(where: { $0.outcome == .cancelled }) {
            state = .cancelled
        } else if response.results.count != request.cases.count ||
            !zip(response.results, request.cases).allSatisfy({ result, item in
                guard result.probeID == request.probeID, result.caseID == item.caseID,
                      result.protocol == item.protocol, let outcome = result.outcome else { return false }
                guard outcome == .succeeded else { return true }
                if request.mode == .fixed { return result.stage == .target }
                return result.stage == .response && result.httpStatus == item.expectedStatus
            }) {
            unavailable()
        } else {
            results = Dictionary(uniqueKeysWithValues: response.results.map { ($0.caseID, $0) })
            state = passedCount == request.cases.count ? .passed : .failed
        }
    }
}
