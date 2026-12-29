import Foundation

extension Configuration {
    func routeSummary(_ route: Route) -> String {
        let endpoint = endpoints.first { $0.id == route.endpointID }?.name ?? "出口"
        return "\(endpoint) · \(route.name) · \(route.transport.title) · \(route.address)"
    }

    /// 恢复最近一次监听所需的参数，不用历史列表覆盖其后保存的其他线路、名称和偏好。
    func restoring(_ previous: Configuration?) -> Configuration? {
        guard let previous else { return nil }
        var merged = self
        if var route = previous.selectedRoute, var endpoint = previous.selectedEndpoint,
           let currentRoute = routes.first(where: { $0.id == route.id }),
           let currentEndpoint = endpoints.first(where: { $0.id == endpoint.id }) {
            route.name = currentRoute.name
            if let device = currentRoute.uu, device.deviceID == route.uu?.deviceID { route.uu?.deviceName = device.deviceName }
            endpoint.name = currentEndpoint.name
            merged.upsert(route)
            merged.upsert(endpoint)
            merged.selectedRouteID = route.id
        } else if !previous.usesLocal {
            return nil
        }
        merged.direct = previous.direct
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
        change("默认出口", old.outbound.map(old.title), outbound.map(title))
        let (before, after) = (old.remoteRoute, remoteRoute)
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
        if before != nil && after != nil {
            change("证书名称", old.selectedEndpoint?.serverName, selectedEndpoint?.serverName)
            if reload || old.selectedEndpoint?.tokenFile != selectedEndpoint?.tokenFile ||
                old.selectedEndpoint?.caFile != selectedEndpoint?.caFile {
                lines.append("重新读取身份文件（此出口关联 \(routes(of: selectedEndpoint?.id ?? "").count) 条线路）")
            }
        }
        change("监听地址", old.proxy.listenHost, proxy.listenHost)
        change("监听端口", old.proxy.listenPort, proxy.listenPort)
        change("入口模式与目标", old.proxy.fixedTarget ?? "SOCKS5 / HTTP", proxy.fixedTarget ?? "SOCKS5 / HTTP")
        change("建链超时（秒）", old.limits.connectSeconds, limits.connectSeconds)
        change("心跳超时（秒）", old.limits.heartbeatSeconds, limits.heartbeatSeconds)
        change("无进展超时（秒）", old.limits.stallSeconds, limits.stallSeconds)
        change("连接上限", old.limits.maxConnections, limits.maxConnections)
        if old.outbound == outbound { change("线路偏好", old.routePolicy.title, routePolicy.title) }
        if old.routePolicies != routePolicies { lines.append("更新按网络选择的线路偏好") }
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
        if lines.isEmpty { lines.append("更新可用线路及其身份") }
        lines.append("重启会中断当前连接。")
        if old.proxy != proxy || Int(proxy.listenPort) == 0 { lines.append("请在启动后核对\(proxy.addressLabel)。") }
        return lines.joined(separator: "\n")
    }
}

extension PendingChange {
    func listener(in value: ServiceSnapshot) -> Instance? {
        guard value.state == .listening, value.requestID == requestID,
              value.routeID == config.activeRouteID, value.configRevision == configRevision else { return nil }
        return value.instance
    }
}

extension AppModel {
    func apply(_ candidate: Configuration, reloadIdentity: Bool = false, onSaved: @escaping () -> Void = {}) {
        submit(candidate, reloadIdentity: reloadIdentity, onSaved: onSaved)
    }

    /// 保存草稿、更换运行配置与在线检查是三个动作。只有要求启动或影响运行的内容变化时才联系内核。
    func submit(_ candidate: Configuration, launch: Bool = false, reloadIdentity: Bool = false,
                onSaved: @escaping () -> Void) {
        guard canEdit else { return }
        if let message = entries?.conflict(candidate.proxy, excluding: self, routes: candidate.routes) {
            showError(DesktopError(code: "ERR_CONFIG", message: message, field: "listenPort"), candidate: candidate)
            return
        }
        if let message = candidate.tunnelDNSRequirement {
            showError(DesktopError(code: "ERR_CONFIG", message: message + " 请在「设置 → 系统接管」调整。", field: "capture"),
                      candidate: candidate)
            return
        }
        let current = config
        let live = snapshot.state == .listening
        let affected = reloadIdentity || current.runtime != candidate.runtime ||
            current.operational != candidate.operational
        let complete = {
            // 菜单启动的是已保存配置，不能把窗口里尚未提交的编辑标成已保存。
            if !launch || self.showWizard {
                self.formErrors = [:]
                self.dirty = false
            }
            self.issue = nil
            onSaved()
        }
        if live ? !affected : !launch {
            if current != candidate {
                var next = record
                next.current = candidate
                if !live { next.configRevision = nil }
                next.previous = candidate.restoring(next.previous)
                guard persist(next, from: dirty ? .editor : .record) else { return }
                if current.probes != candidate.probes || current.proxy != candidate.proxy ||
                    current.outbound != candidate.outbound { probe.reset() }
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
        if live {
            change(candidate, args: args, reload: reloadIdentity, onSuccess: complete)
            return
        }
        let preserveEdit = launch && !showWizard && (dirty || editor != nil)
        serial(.launch(candidate, args, preserveEdit ? .saved : .form), { plan in
            try await self.runCandidate(candidate, args: args, plan: plan, replacing: nil)
        }, success: complete)
    }

    /// 更换运行中的配置。能否保持监听和已有连接由内核判断，不能时先征得同意再重启。
    private func change(_ candidate: Configuration, args: LaunchConfig, reload: Bool, onSuccess: @escaping () -> Void) {
        let current = config
        let owner = snapshot.instance
        let version = record.version
        var applied = false
        serial(.change(candidate, args), { plan in
            guard let owner, owner == self.snapshot.instance else { throw DesktopError.conflict }
            let cost = try await self.cost(of: args, plan: plan, from: owner, reload: reload,
                                           runtime: candidate.runtime)
            // 等待期间又选了别的去向，由最后一次选择决定。
            try Task.checkCancellation()
            guard cost.change == .restart else {
                try await self.switchCandidate(candidate, args: args, plan: plan, owner: owner, reload: reload)
                applied = true
                return
            }
            guard self.entries?.localTun.ownsCapture != true else {
                throw DesktopError(code: "ERR_CONFIG", message: "这项更改需要重启入口。请先停止本地 TUN，再启动或改动入口。")
            }
            let switching = current.outbound != candidate.outbound && current.proxy == candidate.proxy
            let reason = cost.reasons == ["uu"]
                ? "同一个 UU 登录同时只能连接一台设备，需要先断开正在使用的 UU 线路。\n" : ""
            self.confirm(Confirmation(
                symbol: switching ? "arrow.left.arrow.right" : "arrow.clockwise",
                title: switching ? "重启本地\(candidate.proxy.entryName)并切换出口？" : "保存并重启\(candidate.proxy.entryName)？",
                detail: reason + candidate.changeSummary(from: current, reload: reload),
                action: switching ? "重启并切换" : "保存并重启"
            ) {
                guard self.canEdit, self.snapshot.instance == owner, self.record.version == version else {
                    self.issue = DesktopError.conflict.message
                    return
                }
                // 确认弹窗可能停留很久；再次预检通过后才能停旧。
                self.serial(.launch(candidate, args, .form), { plan in
                    try await self.runCandidate(candidate, args: args, plan: plan, replacing: owner)
                }, success: onSuccess)
            })
        }, success: {
            if applied { onSuccess() }
        })
    }

    private func cost(of args: LaunchConfig, plan: RunPlan, from owner: Instance, reload: Bool,
                      runtime: RuntimeConfig) async throws -> ChangeCost {
        var request = ControlRequest(action: .apply, config: args, routeID: plan.routeID,
                                     configRevision: owner.configRevision, expected: owner)
        request.compare = true
        request.reload = reload
        do {
            return try await control.send(request, using: runtime)
        } catch let error as DesktopError where error.code == "ERR_ACTION" {
            // 应用更新后，1.x 启动的后台可能仍在运行。它不认识切换，只能停止后重新启动。
            return ChangeCost(change: .restart, reasons: ["version"])
        }
    }

    /// 先记下候选配置，再请入口切换。只有收到入口的回执才更换当前配置，失败时原来的照常使用。
    private func switchCandidate(_ candidate: Configuration, args: LaunchConfig, plan: RunPlan, owner: Instance,
                                 reload: Bool) async throws {
        guard owner == snapshot.instance else { throw DesktopError.conflict }
        try entries?.localTun.checkChange(of: self, to: candidate, routes: Participant(candidate, using: plan.routes).routes)
        let previous = config.capture
        let change = PendingChange(supervisorID: owner.supervisorID, phase: .applying, config: candidate,
                                   routeIDs: plan.routes)
        var next = record
        next.pending = change
        let editing = dirty && candidate != record.current && record.pending == nil
        guard persist(next, from: editing ? .editor : .record) else { throw ConfigStoreError.write }
        phase = .switching
        var request = ControlRequest(requestID: change.requestID, action: .apply, config: args, routeID: plan.routeID,
                                     configRevision: change.configRevision, expected: owner, cursor: cursor)
        request.reload = reload
        request.config?.networkID = networkID
        let result: ServiceSnapshot = try await control.send(request, using: candidate.runtime)
        guard let live = result.instance, live.sharesListener(with: owner), result.requestID == change.requestID,
              result.routeID == plan.routeID, result.configRevision == change.configRevision else {
            throw DesktopError.conflict
        }
        ingest(result)
        guard commitCandidate() else { throw ConfigStoreError.write }
        if networkID == request.config?.networkID { pendingNetworkID = nil }
        reloadWizardIdentity = false
        // 手动与系统代理经过同一个监听，互换或更换网络服务只需更新系统设置。
        guard candidate.capture != previous else { return }
        if candidate.capture.mode == .manual { try await capture.stop(expected: live) }
        else { try await capture.start(candidate.capture, snapshot: result, fixed: candidate.proxy.isFixed) }
    }

    private func runCandidate(_ candidate: Configuration, args: LaunchConfig, plan: RunPlan, replacing owner: Instance?,
                              retryCheck: Bool? = nil) async throws {
        guard owner == snapshot.instance else { throw DesktopError.conflict }
        let routes = Participant(candidate, using: plan.routes).routes
        if owner == nil { try await capture.prepareToLaunch() }
        try captureReview(for: candidate, routes: routes).validate()
        var next = record
        let change = PendingChange(supervisorID: owner?.supervisorID,
                                   phase: owner == nil ? .starting : .stopping, config: candidate,
                                   routeIDs: plan.routes,
                                   wizardCheck: retryCheck ?? (showWizard && (candidate.proxy.isFixed ||
                                       candidate.probes.connect.error(for: .connect) == nil)))
        next.pending = change
        let editing = dirty && candidate != record.current && record.pending == nil
        guard persist(next, from: editing ? .editor : .record) else { throw ConfigStoreError.write }
        if let owner {
            try await stop(owner)
            try await capture.prepareToLaunch()
            try captureReview(for: candidate, routes: routes).validate()
            next = record
            next.pending?.phase = .starting
            guard persist(next) else { throw ConfigStoreError.write }
        }
        phase = .starting
        var request = ControlRequest(requestID: change.requestID, action: .start, config: args,
                                     routeID: plan.routeID, configRevision: change.configRevision)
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
            self.serial(.launch(candidate, args, feedback)) { plan in
                try await self.runCandidate(candidate, args: args, plan: plan, replacing: nil, retryCheck: verify)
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
                                 detail: "恢复最近成功监听的参数和文件引用，不还原外部文件。\n\(candidate.outbound.map(candidate.title) ?? "")\n\(mode)",
                                 action: "恢复并启动", perform: proceed))
        } else {
            proceed()
        }
    }
}
