import Foundation

extension Configuration {
    func routeSummary(_ route: Route) -> String {
        let endpoint = endpoints.first { $0.id == route.endpointID }?.name ?? "出口"
        return "\(endpoint) · \(route.name) · \(route.transport.title) · \(route.address)"
    }

    /// 恢复最近一次监听所需的参数，不用历史列表覆盖其后保存的其他线路、名称和偏好。
    func restoring(_ previous: Configuration?) -> Configuration? {
        guard let previous, var route = previous.selectedRoute, var endpoint = previous.selectedEndpoint,
              let currentRoute = routes.first(where: { $0.id == route.id }),
              let currentEndpoint = endpoints.first(where: { $0.id == endpoint.id }) else { return nil }
        var merged = self
        route.name = currentRoute.name
        if let device = currentRoute.uu, device.deviceID == route.uu?.deviceID { route.uu?.deviceName = device.deviceName }
        endpoint.name = currentEndpoint.name
        merged.upsert(route)
        merged.upsert(endpoint)
        merged.selectedRouteID = route.id
        merged.proxy = previous.proxy
        merged.limits = previous.limits
        merged.policy = previous.policy
        merged.capture = previous.capture
        merged.routePolicy = previous.routePolicy
        merged.routePolicies = previous.routePolicies
        merged.dnsServers = previous.dnsServers
        merged.bypass = previous.bypass
        guard merged.policy.referenceError(in: merged) == nil else { return nil }
        return merged
    }

    func changeSummary(from old: Configuration, reload: Bool) -> String {
        var lines: [String] = []
        func change(_ title: String, _ before: String?, _ after: String?) {
            if let before, let after, before != after { lines.append("\(title)：\(before) → \(after)") }
        }
        let (before, after) = (old.selectedRoute, selectedRoute)
        change("线路类型", before?.transport.title, after?.transport.title)
        if before?.transport == .uu && after?.transport == .uu {
            if before?.uu?.deviceID != after?.uu?.deviceID {
                lines.append("UU 设备：\(before?.uu?.label ?? "未选择") → \(after?.uu?.label ?? "未选择")")
            }
            change("出口端点", before?.uu?.address, after?.uu?.address)
        } else if before?.transport != .tcp || after?.transport != .tcp {
            change("连接到", before?.address, after?.address)
        } else {
            change("拨号地址", before?.dialHost, after?.dialHost)
            change("拨号端口", before?.dialPort, after?.dialPort)
        }
        change("证书名称", old.selectedEndpoint?.serverName, selectedEndpoint?.serverName)
        if reload || old.selectedEndpoint?.tokenFile != selectedEndpoint?.tokenFile ||
            old.selectedEndpoint?.caFile != selectedEndpoint?.caFile {
            lines.append("重新读取身份文件（此出口关联 \(routes.filter { $0.endpointID == selectedEndpoint?.id }.count) 条线路）")
        }
        change("监听地址", old.proxy.listenHost, proxy.listenHost)
        change("监听端口", old.proxy.listenPort, proxy.listenPort)
        change("入口模式与目标", old.proxy.fixedTarget ?? "SOCKS5 / HTTP", proxy.fixedTarget ?? "SOCKS5 / HTTP")
        change("建链超时（秒）", old.limits.connectSeconds, limits.connectSeconds)
        change("心跳超时（秒）", old.limits.heartbeatSeconds, limits.heartbeatSeconds)
        change("无进展超时（秒）", old.limits.stallSeconds, limits.stallSeconds)
        change("连接上限", old.limits.maxConnections, limits.maxConnections)
        change("线路策略", old.routePolicy.title, routePolicy.title)
        if old.routePolicies != routePolicies { lines.append("更新按网络选择的线路策略") }
        change("接管方式", old.capture.mode.title, capture.mode.title)
        if old.capture.serviceIDs != capture.serviceIDs { lines.append("更新系统代理网络服务") }
        if old.capture.dnsProxy != capture.dnsProxy { lines.append(capture.dnsProxy ? "启用 DNS 代理" : "停用 DNS 代理") }
        if old.capture.mtu != capture.mtu { lines.append("虚拟接口 MTU：\(old.capture.mtu) → \(capture.mtu)") }
        if old.bypass != bypass { lines.append("更新隧道排除路由") }
        if old.dnsServers != dnsServers { lines.append("更新出口 DNS") }
        change("分流策略", old.policy.mode.title, policy.mode.title)
        change("未知目标", old.policy.unknownAction.title, policy.unknownAction.title)
        change("默认动作", old.policy.defaultAction.title, policy.defaultAction.title)
        if old.policy.rules != policy.rules { lines.append("更新分流规则（\(policy.rules.count) 条）") }
        if before?.id == after?.id && old.launchConfig?.routes != launchConfig?.routes {
            lines.append("更新可用线路及其身份")
        }
        lines.append("重启会中断当前连接。")
        if old.proxy != proxy || Int(proxy.listenPort) == 0 { lines.append("请在启动后核对\(proxy.addressLabel)。") }
        return lines.joined(separator: "\n")
    }
}

extension PendingChange {
    func listener(in value: ServiceSnapshot) -> Instance? {
        guard value.state == .listening, value.requestID == requestID,
              value.routeID == config.selectedRouteID, value.configRevision == configRevision else { return nil }
        return value.instance
    }
}

extension AppModel {
    func selectRoute(_ route: Route) {
        guard canEdit, route.id != config.selectedRouteID, config.routes.contains(route) else { return }
        // 菜单可在另一张表单上切线。未改动的编辑器不能接收或遮住候选线路的预检错误。
        if !dirty { editor = nil }
        // 监听设置可能在此线路未被选中时改变。先拒绝已知冲突，避免停机时保存无法启动的首选。
        let errors = config.errors(for: route)
        if let field = errors.keys.sorted().first, let message = errors[field] {
            if dirty { issue = message }
            else {
                var rejected = config
                rejected.selectedRouteID = route.id
                showError(DesktopError(code: "ERR_CONFIG", message: message, field: field), candidate: rejected)
            }
            return
        }
        guardChanges {
            var next = self.config
            next.selectedRouteID = route.id
            self.submit(next) { self.browsedEndpointID = route.endpointID }
        }
    }

    func deleteRoute(_ route: Route) {
        guard canEdit, snapshot.routeID != route.id else { return }
        guard !config.policy.references(route: route) else {
            issue = "请先修改使用「\(route.name)」的分流规则。"
            return
        }
        confirm(Confirmation(symbol: "trash", title: "删除「\(route.name)」线路？",
                             detail: "\(config.routeSummary(route))\n仅删除本地线路，保留出口身份和凭据文件。",
                             action: "删除线路", destructive: true) {
            guard self.canEdit, self.snapshot.routeID != route.id, self.config.routes.contains(route) else { return }
            var next = self.config
            next.removeRoute(id: route.id)
            self.apply(next)
        })
    }

    func deleteEndpoint(_ endpoint: Endpoint) {
        guard canEdit, !config.routes.contains(where: { $0.endpointID == endpoint.id }) else { return }
        guard !config.policy.references(endpoint: endpoint) else {
            issue = "请先修改使用「\(endpoint.name)」的分流规则。"
            return
        }
        confirm(Confirmation(symbol: "trash", title: "删除出口「\(endpoint.name)」？",
                             detail: "\(endpoint.serverName)\n仅删除本地出口配置，保留证书和凭据文件。",
                             action: "删除出口", destructive: true) {
            var candidate = self.config
            guard candidate.removeEndpoint(id: endpoint.id) else { return }
            self.apply(candidate) { self.browsedEndpointID = nil }
        })
    }

    func apply(_ candidate: Configuration, reloadIdentity: Bool = false, onSaved: @escaping () -> Void = {}) {
        submit(candidate, reloadIdentity: reloadIdentity, onSaved: onSaved)
    }

    /// 保存草稿、进程切换与在线检查是三个动作。只有要求启动或运行参数变化时才打断服务。
    func submit(_ candidate: Configuration, launch: Bool = false, reloadIdentity: Bool = false,
                onSaved: @escaping () -> Void) {
        guard canEdit else { return }
        if let message = entries?.conflict(candidate.proxy, excluding: self, routes: candidate.routes) {
            showError(DesktopError(code: "ERR_CONFIG", message: message, field: "listenPort"), candidate: candidate)
            return
        }
        if let message = candidate.tunnelDNSRequirement {
            showError(DesktopError(code: "ERR_CONFIG", message: message + " 请在「设置 → 入口」调整。", field: "capture"),
                      candidate: candidate)
            return
        }
        let current = config
        let live = snapshot.state == .listening
        let switching = current.selectedRouteID != candidate.selectedRouteID
        let restart = live && (switching || reloadIdentity || current.runtime != candidate.runtime ||
                               current.launchConfig != candidate.launchConfig)
        let complete = {
            // 菜单启动的是已保存配置，不能把窗口里尚未提交的编辑标成已保存。
            if !launch || self.showWizard {
                self.formErrors = [:]
                self.dirty = false
            }
            self.issue = nil
            onSaved()
        }
        if !restart && (!launch || live) {
            if current != candidate {
                var next = record
                next.current = candidate
                if !live { next.configRevision = nil }
                next.previous = candidate.restoring(next.previous)
                guard persist(next, from: dirty ? .editor : .record) else { return }
                if current.probes != candidate.probes || current.proxy != candidate.proxy || switching { probe.reset() }
                notify("已保存")
            }
            complete()
            return
        }

        guard let args = candidate.launchConfig else {
            if let key = candidate.errors.keys.sorted().first, let message = candidate.errors[key] {
                showError(DesktopError(code: "ERR_CONFIG", message: message, field: key), candidate: candidate)
            }
            return
        }
        let expected = snapshot.instance
        let originalVersion = record.version
        let preserveEdit = launch && !showWizard && (dirty || editor != nil)
        serial(.launch(candidate, args, preserveEdit ? .saved : .form)) {
            let proceed = {
                guard self.canEdit, self.snapshot.instance == expected, self.record.version == originalVersion else {
                    self.issue = DesktopError.conflict.message
                    return
                }
                self.activate(candidate, args: args, replacing: expected, onSuccess: complete)
            }
            if restart {
                let target = candidate.selectedRoute.map(candidate.routeSummary) ?? ""
                let origin = current.selectedRoute.map(current.routeSummary) ?? ""
                let address = args.listenPort != 0 ? "监听地址不变。" : "请核对新的\(candidate.proxy.addressLabel)。"
                let fixed = candidate.proxy.fixedTarget.map { "切换后，出口将连接 \($0)。\n" } ?? ""
                let prefix = switching ? "从：\(origin)\n到：\(target)\n" : ""
                let change = switching && candidate.proxy == current.proxy
                    ? "\(fixed)切换会中断现有连接。\(address)"
                    : candidate.changeSummary(from: current, reload: reloadIdentity)
                self.confirm(Confirmation(
                    symbol: switching ? "arrow.left.arrow.right" : "arrow.clockwise",
                    title: switching ? "切换线路？" : "保存并重启\(candidate.proxy.entryName)？",
                    detail: prefix + change,
                    action: switching ? "切换线路" : "保存并重启", perform: proceed
                ))
            } else {
                try await self.runCandidate(candidate, args: args, replacing: nil)
            }
        } success: {
            if !restart { complete() }
        }
    }

    private func activate(_ candidate: Configuration, args: LaunchConfig, replacing owner: Instance?,
                          onSuccess: @escaping () -> Void) {
        // 确认弹窗可能停留很久；再次预检通过后才能停旧。
        serial(.launch(candidate, args, .form), {
            try await self.runCandidate(candidate, args: args, replacing: owner)
        }, success: onSuccess)
    }

    private func runCandidate(_ candidate: Configuration, args: LaunchConfig, replacing owner: Instance?,
                              retryCheck: Bool? = nil) async throws {
        guard let routeID = candidate.selectedRouteID, owner == snapshot.instance else { throw DesktopError.conflict }
        if owner == nil { try await capture.prepareToLaunch() }
        try captureReview(for: candidate).validate()
        var next = record
        let change = PendingChange(supervisorID: owner?.supervisorID,
                                   phase: owner == nil ? .starting : .stopping, config: candidate,
                                   wizardCheck: retryCheck ?? (showWizard && (candidate.proxy.isFixed ||
                                       candidate.probes.connect.error(for: .connect) == nil)))
        next.pending = change
        let editing = dirty && candidate != record.current && record.pending == nil
        guard persist(next, from: editing ? .editor : .record) else { throw ConfigStoreError.write }
        if let owner {
            try await stop(owner)
            try await capture.prepareToLaunch()
            try captureReview(for: candidate).validate()
            next = record
            next.pending?.phase = .starting
            guard persist(next) else { throw ConfigStoreError.write }
        }
        phase = .starting
        var request = ControlRequest(requestID: change.requestID, action: .start, config: args,
                                     routeID: routeID, configRevision: change.configRevision)
        request.config?.networkID = networkID
        let result: ServiceSnapshot = try await control.send(request, using: candidate.runtime)
        guard let started = change.listener(in: result) else { throw DesktopError.conflict }
        try await checkUnclaimedLaunch(result, owner: started, change: change)
        ingest(result)
        guard commitCandidate() else { throw ConfigStoreError.write }
        if networkID == request.config?.networkID { pendingNetworkID = nil }
        // 本地监听、系统接管是分开的状态。接管失败时保留可停止、可诊断的本地服务。
        try await capture.start(candidate.capture, snapshot: result, fixed: candidate.proxy.isFixed)
    }

    func listenerConflict(_ value: ServiceSnapshot, for change: PendingChange) -> DesktopError? {
        guard let address = value.boundAddress, let port = value.boundPort,
              let message = entries?.conflict(ProxyConfig(listenHost: address, listenPort: String(port)),
                                              excluding: self, routes: change.config.routes) else { return nil }
        return DesktopError(code: "ERR_CONFIG", message: message, field: "listenPort")
    }

    func checkUnclaimedLaunch(_ value: ServiceSnapshot, owner: Instance, change: PendingChange) async throws {
        let conflict = listenerConflict(value, for: change)
        guard Task.isCancelled || conflict != nil else { return }
        // 仅本次尚未交给界面的启动可以补偿停机。先标记，结果未知时不能由后续快照重新提交。
        if phase != .cancelling { markStartCancelling() }
        try await Task {
            try await self.stopCancelledLaunch(owner, change: change)
        }.value
        if let conflict { throw conflict }
        throw CancellationError()
    }

    private func stopCancelledLaunch(_ started: Instance, change: PendingChange) async throws {
        let runtime = change.config.runtime
        var owner = started
        while true {
            do {
                let result: ServiceSnapshot = try await control.send(
                    ControlRequest(action: .stop, expected: owner), using: runtime
                )
                guard result.state == .absent else { throw DesktopError.offline }
                return
            } catch let error as DesktopError where error.code == "ERR_CONFLICT" {
                // 只有明确被拒绝才按新快照收尾，不重发结果未知的停机操作。
                let live: ServiceSnapshot = try await control.send(ControlRequest(action: .snapshot), using: runtime)
                if live.state == .absent { return }
                guard let next = live.instance, next != owner,
                      next.supervisorID == started.supervisorID, live.requestID == change.requestID,
                      next.routeID == started.routeID, next.configRevision == started.configRevision,
                      live.restarting || live.state == .listening else { throw error }
                owner = next
            }
        }
    }

    func retryCandidate(restore: Bool) {
        guard recovery == .candidate, !busy, let change = record.pending,
              let candidate = restore ? record.current.restoring(record.previous) : change.config,
              let args = candidate.launchConfig else { return }
        let verify = !restore && change.wizardCheck
        let independentEdit = !showWizard && change.config == record.current && (dirty || editor != nil)
        let preserveEdit = independentEdit && candidate == record.current
        if verify && !matchesDraft(candidate) {
            issue = "引导配置已变化，请先修正配置后再检查。"
            return
        }
        let perform = {
            guard self.recovery == .candidate, self.record.pending == change else { return }
            let feedback: LaunchFeedback = restore ? .restore : preserveEdit ? .saved : .form
            self.serial(.launch(candidate, args, feedback)) {
                try await self.runCandidate(candidate, args: args, replacing: nil, retryCheck: verify)
            } success: {
                if !preserveEdit {
                    self.editor = nil
                    self.dirty = false
                    self.formErrors = [:]
                    self.page = .overview
                    self.showWizard = verify
                }
                // 独立草稿只影响编辑器的去留，不能吞掉用户明确请求的检查。
                if verify { self.verifyWizard() }
            }
        }
        let proceed = {
            if independentEdit && !preserveEdit { self.guardChanges(perform) }
            else { perform() }
        }
        if restore {
            let mode = candidate.proxy.fixedTarget.map { "固定 TCP 目标：\($0)" } ?? "SOCKS5 / HTTP 代理"
            confirm(Confirmation(symbol: "arrow.counterclockwise", title: "恢复上次配置并启动？",
                                 detail: "恢复最近成功监听的参数和文件引用，不还原外部文件。\n\(candidate.selectedRoute.map(candidate.routeSummary) ?? "")\n\(mode)",
                                 action: "恢复并启动", perform: proceed))
        } else {
            proceed()
        }
    }
}
