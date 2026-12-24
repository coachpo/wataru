import Foundation

extension Configuration {
    func routeSummary(_ route: Route) -> String {
        let endpoint = endpoints.first { $0.id == route.endpointID }?.name ?? "出口"
        return "\(endpoint) · \(route.name) · \(route.address)"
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
        merged.runtime = previous.runtime
        merged.proxy = previous.proxy
        merged.limits = previous.limits
        return merged
    }

    func changeSummary(from old: Configuration, reload: Bool) -> String {
        var lines: [String] = []
        func change(_ title: String, _ before: String?, _ after: String?) {
            if let before, let after, before != after { lines.append("\(title)：\(before) → \(after)") }
        }
        let (before, after) = (old.selectedRoute, selectedRoute)
        change("转发方式", before?.transport.title, after?.transport.title)
        if before?.transport == .uu && after?.transport == .uu {
            if before?.uu?.deviceID != after?.uu?.deviceID {
                lines.append("UU 设备：\(before?.uu?.label ?? "未选择") → \(after?.uu?.label ?? "未选择")")
            }
            change("出口端点", before?.uu?.address, after?.uu?.address)
        } else if before?.transport == .uu || after?.transport == .uu {
            change("连接到", before?.address, after?.address)
        } else {
            change("转发地址", before?.dialHost, after?.dialHost)
            change("转发端口", before?.dialPort, after?.dialPort)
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
        if runtime.nodePath != old.runtime.nodePath { lines.append("更换 Node.js 可执行文件") }
        if runtime.projectPath != old.runtime.projectPath { lines.append("更换项目入口") }
        lines.append("重启会中断当前连接。")
        if old.proxy != proxy || Int(proxy.listenPort) == 0 { lines.append("请在启动后核对\(proxy.addressLabel)。") }
        return lines.joined(separator: "\n")
    }
}

extension AppModel {
    func selectRoute(_ route: Route) {
        guard canEdit, route.id != config.selectedRouteID, config.routes.contains(route) else { return }
        guardChanges {
            var next = self.config
            next.selectedRouteID = route.id
            self.submit(next) { self.browsedEndpointID = route.endpointID }
        }
    }

    func deleteRoute(_ route: Route) {
        guard canEdit, snapshot.routeID != route.id else { return }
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
                guard persist(next) else { return }
                if current.probes != candidate.probes || current.proxy != candidate.proxy || switching { probe.reset() }
                notify("已保存")
            }
            complete()
            return
        }

        guard let args = candidate.launchConfig else {
            if let key = candidate.errors.keys.sorted().first, let message = candidate.errors[key] {
                showError(DesktopError(code: "ERR_CONFIG", message: message, field: key))
            }
            return
        }
        let expected = snapshot.instance
        let originalVersion = record.version
        serial(.validating) {
            try await self.preflight(args, using: candidate.runtime)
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

    private func preflight(_ args: LaunchConfig, using runtime: RuntimeConfig) async throws {
        let unsupported = DesktopError(code: "ERR_PROJECT", message: "当前项目不支持内置 UU，请选择配套项目。",
                                       field: "projectPath")
        let accepted: Validated
        do {
            accepted = try await control.send(ControlRequest(action: .preflight, config: args), using: runtime)
        } catch let error as DesktopError where args.uu != nil && error.code == "ERR_CONTROL" {
            // 旧版项目只认识拨号地址，会因为缺少它而拒绝这份配置。
            throw unsupported
        }
        guard accepted.uu == args.uu else { throw unsupported }
        // 旧版 desktop.js 会忽略未知字段并启动代理，固定映射绝不能静默退回代理模式。
        guard accepted.fixedTarget == args.fixedTarget else {
            throw DesktopError(code: "ERR_PROJECT", message: "当前项目未确认固定 TCP 目标，请选择支持固定映射的项目。",
                               field: "projectPath")
        }
    }

    private func activate(_ candidate: Configuration, args: LaunchConfig, replacing owner: Instance?,
                          onSuccess: @escaping () -> Void) {
        serial(.validating, {
            // 确认弹窗可能停留很久；文件在此期间失效时不能先关掉可用的旧进程。
            try await self.preflight(args, using: candidate.runtime)
            try await self.runCandidate(candidate, args: args, replacing: owner)
        }, success: onSuccess)
    }

    private func runCandidate(_ candidate: Configuration, args: LaunchConfig, replacing owner: Instance?,
                              retryCheck: Bool? = nil) async throws {
        guard let routeID = candidate.selectedRouteID, owner == snapshot.instance else { throw DesktopError.conflict }
        var next = record
        let change = PendingChange(supervisorID: owner?.supervisorID,
                                   phase: owner == nil ? .starting : .stopping, config: candidate,
                                   wizardCheck: retryCheck ?? (showWizard && (candidate.proxy.isFixed ||
                                       candidate.probes.connect.error(for: .connect) == nil)))
        next.pending = change
        guard persist(next) else { throw ConfigStoreError.write }
        if let owner {
            try await stop(owner)
            next = record
            next.pending?.phase = .starting
            guard persist(next) else { throw ConfigStoreError.write }
        }
        phase = .starting
        let request = ControlRequest(requestID: change.requestID, action: .start, config: args,
                                     routeID: routeID, configRevision: change.configRevision)
        let result: ServiceSnapshot = try await control.send(request, using: candidate.runtime)
        guard result.state == .listening, let started = result.instance, result.requestID == change.requestID,
              result.routeID == routeID, result.configRevision == change.configRevision else {
            throw DesktopError.conflict
        }
        if Task.isCancelled {
            // 取消和首次监听交错：只回收这次启动的实例，不能把取消后的新连接交给检查器。
            let _: ServiceSnapshot = try await Task { [control] in
                try await control.send(ControlRequest(action: .stop, expected: started), using: candidate.runtime)
            }.value
            throw CancellationError()
        }
        ingest(result)
        guard commitCandidate() else { throw ConfigStoreError.write }
    }

    func retryCandidate(restore: Bool) {
        guard recovery == .candidate, !busy, let change = record.pending,
              let candidate = restore ? record.current.restoring(record.previous) : change.config,
              let args = candidate.launchConfig else { return }
        let verify = !restore && change.wizardCheck
        if verify && !matchesDraft(candidate) {
            issue = "引导配置已变化，请先修正配置后再检查。"
            return
        }
        let perform = {
            guard self.recovery == .candidate, self.record.pending == change else { return }
            self.serial(.validating) {
                try await self.preflight(args, using: candidate.runtime)
                try await self.runCandidate(candidate, args: args, replacing: nil, retryCheck: verify)
            } success: {
                self.editor = nil
                self.dirty = false
                self.page = .overview
                self.showWizard = verify
                if verify { self.verifyWizard() }
            }
        }
        if restore {
            let mode = candidate.proxy.fixedTarget.map { "固定 TCP 目标：\($0)" } ?? "SOCKS5 / HTTP 代理"
            confirm(Confirmation(symbol: "arrow.counterclockwise", title: "恢复上次配置并启动？",
                                 detail: "恢复最近成功监听的参数和文件引用，不还原外部文件。\n\(candidate.selectedRoute.map(candidate.routeSummary) ?? "")\n\(mode)",
                                 action: "恢复并启动", perform: perform))
        } else {
            perform()
        }
    }
}
