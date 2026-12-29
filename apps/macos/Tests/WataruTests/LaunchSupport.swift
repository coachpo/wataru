@testable import Wataru

/// 按默认出口取出交给内核的内容，断言不必自己在列表里查找。
extension LaunchConfig {
    var inbound: KernelConfiguration.Inbound { configuration.inbound }
    var selection: KernelConfiguration.Selection { configuration.selection }
    var route: KernelConfiguration.Route? { route(selection.routeID) }
    var endpoint: KernelConfiguration.Endpoint? { configuration.endpoints.first { $0.id == route?.endpointID } }

    func route(_ id: String?) -> KernelConfiguration.Route? { configuration.routes.first { $0.id == id } }
}

extension RunPlan {
    /// 测试替身使用的计划：默认出口的线路，加上启用的代理规则点名的线路。产品只使用内核给出的计划。
    init(for configuration: KernelConfiguration) {
        let selection = configuration.selection
        let selected = configuration.routes.first { $0.id == selection.routeID }
        let rules = configuration.policy.rules.filter { $0.enabled && $0.action == .proxy }
        let used = configuration.routes.filter { route in
            if !selection.direct, let selected, route.endpointID == selected.endpointID,
               selection.policy != .locked || route.id == selected.id { return true }
            return rules.contains { $0.routeID == route.id || ($0.routeID == nil && $0.endpointID == route.endpointID) }
        }
        let routes = used.filter { $0.id == selected?.id } + used.filter { $0.id != selected?.id }
        self.init(routeID: selection.direct ? "" : selected?.id ?? "", direct: selection.direct,
                  routes: routes.map(\.id), endpoints: Array(Set(routes.map(\.endpointID))),
                  needsRoutes: !routes.isEmpty, fixedTarget: configuration.inbound.fixedTarget)
    }
}

extension Participant {
    /// 相当于预检已经通过。
    init(planned configuration: Configuration) {
        let plan = configuration.launchConfig.map { RunPlan(for: $0.configuration) }
        self.init(configuration, using: plan?.routes)
    }
}

extension EntryCollection {
    func reserve(_ configuration: Configuration, for model: AppModel) throws {
        try reserve(Participant(planned: configuration), for: model, changing: false)
    }
}

extension AppModel {
    func captureReview(for configuration: Configuration) -> TCPUpstreamReview {
        captureReview(for: configuration, routes: Participant(planned: configuration).routes)
    }

    var reservedConfiguration: Configuration? {
        get { reservation?.configuration }
        set { reservation = newValue.map(Participant.init(planned:)) }
    }
}
