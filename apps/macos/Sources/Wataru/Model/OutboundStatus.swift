import Foundation

/// 对一条线路的单独检查，只说明当时使用的那份线路和身份。
struct RouteCheck: Equatable {
    enum Outcome: Equatable {
        case running
        case finished(RouteHealth)
        case failed(String)
    }

    let route: Route
    let endpoint: Endpoint
    var outcome: Outcome
}

/// 一条线路或默认出口此刻能说明的情况。没有取样就是未知，不用本地监听或其他线路的结果代替。
struct OutboundStatus: Equatable {
    enum Level { case unknown, progress, good, attention, bad }

    let level: Level
    let text: String
    var latencyMs: Int?

    static let unknown = Self(level: .unknown, text: "未知")

    var symbol: String {
        switch level {
        case .unknown: "minus.circle"
        case .progress: "arrow.triangle.2.circlepath"
        case .good: "checkmark.circle.fill"
        case .attention: "person.crop.circle.badge.exclamationmark"
        case .bad: "xmark.circle.fill"
        }
    }

    init(level: Level, text: String, latencyMs: Int? = nil) {
        self.level = level
        self.text = text
        self.latencyMs = latencyMs
    }

    /// 组件就绪只表示可以拨号，只有完成过身份核对和认证才算可用。
    init(_ health: RouteHealth) {
        let loginCodes = ["ERR_CLOUDFLARE_LOGIN_REQUIRED", UUProblem.loginRequired.rawValue,
                          UUProblem.loginExpired.rawValue]
        if health.code.map(loginCodes.contains) == true || health.access == "loginRequired" {
            self.init(level: .attention, text: "需要登录")
            return
        }
        switch (health.state, health.healthy) {
        case ("failed", _): self.init(level: .bad, text: "组件启动失败")
        case ("backoff", _): self.init(level: .bad, text: "组件等待重启")
        case ("starting", _): self.init(level: .progress, text: "正在连接")
        case (_, true): self.init(level: .good, text: "可用", latencyMs: health.latencyMs)
        case (_, false): self.init(level: .bad, text: "不可用")
        default: self = .unknown
        }
    }
}

extension AppModel {
    /// 运行中的线路由入口持续取样，其余线路只有用户检查过才有结果。
    func status(of route: Route) -> OutboundStatus {
        let sample = visibleState == .listening ? snapshot.metrics?.routes?.first { $0.id == route.id } : nil
        guard let check = routeChecks[route.id], check.route == route,
              check.endpoint == config.endpoints.first(where: { $0.id == route.endpointID }) else {
            return sample.map(OutboundStatus.init) ?? .unknown
        }
        switch check.outcome {
        case .running: return OutboundStatus(level: .progress, text: "正在检查")
        case .failed(let message): return OutboundStatus(level: .bad, text: message)
        case .finished(let report):
            // 时间都是同一写法的 UTC，可以直接比较先后。
            if let sample, (sample.checkedAt ?? "") > (report.checkedAt ?? "") { return OutboundStatus(sample) }
            return OutboundStatus(report)
        }
    }

    /// 自动选路实际优先使用的线路。锁定时就是所选线路。
    var preferredRoute: Route? {
        guard visibleState == .listening, let selected = serviceConfig.remoteRoute else { return nil }
        if serviceConfig.routePolicy == .locked { return selected }
        let active = serviceConfig.routes.first { $0.id == snapshot.metrics?.activeRouteID }
        return active?.endpointID == selected.endpointID ? active : nil
    }

    /// 默认出口的情况，与本地监听是否正常分开说明。
    var outboundStatus: OutboundStatus? {
        guard visibleState == .listening else { return nil }
        if let switchTarget { return OutboundStatus(level: .progress, text: "正在切换到 \(config.title(of: switchTarget))") }
        if recovery != nil { return OutboundStatus(level: .attention, text: "待确认上次变更") }
        guard let outbound = serviceConfig.outbound else { return nil }
        if outbound == .local { return OutboundStatus(level: .good, text: "由这台 Mac 直接连接") }
        if usesUU, uuStatus?.session == .waitingLogin { return OutboundStatus(level: .attention, text: "UU 需要登录") }
        let routes: [Route] = switch outbound {
        case .local: []
        case .route: serviceConfig.remoteRoute.map { [$0] } ?? []
        case .automatic(let endpointID): serviceConfig.routes(of: endpointID)
        }
        let states = routes.map { ($0, status(of: $0)) }
        if let preferred = preferredRoute, let live = states.first(where: { $0.0.id == preferred.id && $0.1.level == .good }) {
            return connected(live)
        }
        if let live = states.first(where: { $0.1.level == .good }) { return connected(live) }
        if let waiting = states.first(where: { $0.1.level == .attention }) { return waiting.1 }
        if !states.isEmpty, states.allSatisfy({ $0.1.level == .bad }) {
            return OutboundStatus(level: .bad, text: states.count == 1 ? "出口不可用 · \(states[0].1.text)" : "出口不可用 · 全部线路未连通")
        }
        // 纯直连的分流平时不连接出口，没有取样不是故障。
        if serviceConfig.policy.mode == .direct { return OutboundStatus(level: .unknown, text: "出口尚未使用") }
        return OutboundStatus(level: .progress, text: "正在连接出口")
    }

    private func connected(_ live: (Route, OutboundStatus)) -> OutboundStatus {
        OutboundStatus(level: .good, text: "已连接 · \(live.0.name)", latencyMs: live.1.latencyMs)
    }

    var canCheckRoutes: Bool { canEdit && snapshot.state == .listening }

    /// 核对一条线路的出口身份并完成客户端认证。不访问任何目标，也不更换正在使用的线路。
    func checkRoute(_ route: Route) {
        guard canCheckRoutes, let owner = snapshot.instance, routeChecks[route.id]?.outcome != .running,
              let endpoint = config.endpoints.first(where: { $0.id == route.endpointID }) else { return }
        let errors = config.errors(for: route).merging(endpoint.errors) { first, _ in first }
        var check = RouteCheck(route: route, endpoint: endpoint, outcome: .running)
        guard errors.isEmpty, let args = config.launchConfig else {
            check.outcome = .failed(errors.sorted { $0.key < $1.key }.first?.value ?? "请先完成当前配置")
            routeChecks[route.id] = check
            return
        }
        routeChecks[route.id] = check
        let runtime = config.runtime
        Task {
            var request = ControlRequest(action: .checkRoute, config: args, routeID: route.id, expected: owner)
            request.limitMs = 20_000
            do {
                let report: RouteHealth = try await control.send(request, using: runtime)
                check.outcome = .finished(report)
            } catch {
                check.outcome = .failed(UUProblem.describe(error))
            }
            // 检查期间改过或删除的线路不再沿用这次结果。
            if routeChecks[route.id]?.route == route { routeChecks[route.id] = check }
        }
    }
}
