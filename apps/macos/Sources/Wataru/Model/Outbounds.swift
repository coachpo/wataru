import Foundation

extension Configuration {
    func routes(of endpointID: String) -> [Route] { routes.filter { $0.endpointID == endpointID } }

    func title(of outbound: Outbound) -> String {
        func name(_ id: String) -> String { endpoints.first { $0.id == id }?.name ?? "未知出口" }
        switch outbound {
        case .local: return "Local（本机直连）"
        case .automatic(let endpointID): return "\(name(endpointID)) · 自动"
        case .route(let id):
            guard let route = routes.first(where: { $0.id == id }) else { return "未知线路" }
            return "\(name(route.endpointID)) · \(route.name)"
        }
    }
}

extension AppModel {
    /// 用户最后要求的去向，包括还没有换成的。
    var requestedOutbound: Outbound? { queuedOutbound ?? switchTarget ?? serviceConfig.outbound }

    /// 上一次切换还没有结束时也可以改选。
    var canChoose: Bool { (canEdit || switchTarget != nil) && !showWizard && !editingPolicyRule }

    /// 更换默认出口。监听不重新建立，已有连接留在原来的路径上直到结束。
    func choose(_ outbound: Outbound) {
        if let switchTarget {
            // 还没有生效的一次就此撤销，已经生效的照常确认，之后再按最后一次选择切换。
            guard outbound != queuedOutbound ?? switchTarget else { return }
            queuedOutbound = outbound
            operation?.cancel()
            return
        }
        guard canChoose, outbound != config.outbound else { return }
        // 菜单可在另一张表单上切线。未改动的编辑器不能接收或遮住候选线路的预检错误。
        if !dirty { editor = nil }
        var candidate = config
        candidate.choose(outbound)
        guard candidate.outbound == outbound else { return }
        // 监听设置可能在此线路未被选中时改变。先拒绝已知冲突，避免停机时保存无法启动的首选。
        if let route = candidate.remoteRoute {
            let errors = candidate.errors(for: route)
            if let field = errors.keys.sorted().first, let message = errors[field] {
                if dirty { issue = message }
                else {
                    showError(DesktopError(code: "ERR_CONFIG", message: message, field: field), candidate: candidate)
                }
                return
            }
        }
        guardChanges {
            var next = self.config
            next.choose(outbound)
            self.submit(next) {
                if let id = next.remoteRoute?.endpointID { self.browsedEndpointID = id }
            }
        }
    }

    /// 放弃正在进行的切换。已经生效的不能撤销，仍会照常确认。
    func cancelSwitch() {
        guard switchTarget != nil else { return }
        queuedOutbound = nil
        operation?.cancel()
    }

    /// 正在使用的唯一去向不能删除，否则默认业务无处可去。
    func removalBlocker(for route: Route) -> String? {
        if config.policy.references(route: route) { return "请先修改使用「\(route.name)」的分流规则。" }
        var next = config
        next.removeRoute(id: route.id)
        return removalBlocker(leaving: next)
    }

    func removalBlocker(for endpoint: Endpoint) -> String? {
        if config.policy.references(endpoint: endpoint) ||
            config.routes(of: endpoint.id).contains(where: config.policy.references(route:)) {
            return "请先修改使用「\(endpoint.name)」的分流规则。"
        }
        var next = config
        next.removeEndpoint(id: endpoint.id)
        return removalBlocker(leaving: next)
    }

    private func removalBlocker(leaving next: Configuration) -> String? {
        guard snapshot.state != .absent, config.outbound != nil, next.outbound == nil else { return nil }
        return "默认出口正在使用它。请先改用其他线路或本机直连。"
    }

    func deleteRoute(_ route: Route) {
        guard canEdit else { return }
        if let message = removalBlocker(for: route) {
            issue = message
            return
        }
        confirm(Confirmation(symbol: "trash", title: "删除「\(route.name)」线路？",
                             detail: "\(config.routeSummary(route))\n仅删除本地线路，保留出口身份和凭据文件。",
                             action: "删除线路", destructive: true) {
            guard self.canEdit, self.config.routes.contains(route), self.removalBlocker(for: route) == nil else { return }
            var next = self.config
            next.removeRoute(id: route.id)
            self.apply(next)
        })
    }

    func deleteEndpoint(_ endpoint: Endpoint) {
        guard canEdit else { return }
        if let message = removalBlocker(for: endpoint) {
            issue = message
            return
        }
        let count = config.routes(of: endpoint.id).count
        let routes = count == 0 ? "" : "它的 \(count) 条线路会一并删除。"
        confirm(Confirmation(symbol: "trash", title: "删除出口「\(endpoint.name)」？",
                             detail: "\(endpoint.serverName)\n\(routes)仅删除本地出口配置，保留证书和凭据文件。",
                             action: "删除出口", destructive: true) {
            guard self.canEdit, self.config.endpoints.contains(endpoint),
                  self.config.routes(of: endpoint.id).count == count,
                  self.removalBlocker(for: endpoint) == nil else { return }
            var candidate = self.config
            candidate.removeEndpoint(id: endpoint.id)
            self.apply(candidate) { self.browsedEndpointID = nil }
        })
    }
}
