import Foundation

extension AppModel {
    func checkRuntime(_ runtime: RuntimeConfig) async throws -> String {
        let info: RuntimeInfo = try await control.send(ControlRequest(action: .runtime), using: runtime)
        return "v" + info.version
    }

    func checkEndpoint(_ endpoint: Endpoint, runtime: RuntimeConfig) async throws {
        let _: Validated = try await control.send(ControlRequest(action: .identity, identity: endpoint), using: runtime)
    }

    func start() {
        guard canEdit, snapshot.state == .absent else { return }
        guard config.selectedRoute != nil else {
            if record.wizard != nil || config.endpoints.isEmpty {
                continueSetup()
            } else {
                navigate(.routes)
            }
            return
        }
        submit(config, launch: true) {}
    }

    func cancelStart() {
        guard canCancelStart else { return }
        phase = .cancelling
        operation?.cancel()
    }

    func requestStop(andQuit: Bool = false) {
        guard !busy, let owner = snapshot.instance else { return }
        let stop = {
            self.serial(.stopping) {
                try await self.stop(owner)
                self.reconcile()
                if andQuit { self.quitApplication() }
            }
        }
        if andQuit || snapshot.restarting {
            stop()
        } else if owner.state == .listening {
            let count = snapshot.metrics.map { "当前有 \($0.activeCount) 条活跃隧道。\n" } ?? ""
            let name = config.proxy.entryName
            confirm(Confirmation(symbol: "stop.fill", title: "停止本地\(name)？",
                                 detail: count + "停止\(name)会关闭监听并中断当前连接。",
                                 action: "停止\(name)", perform: stop))
        }
    }

    func stop(_ expected: Instance) async throws {
        guard snapshot.instance == expected else { throw DesktopError.conflict }
        probe.reset()
        phase = .stopping
        let stopped: ServiceSnapshot = try await control.send(
            ControlRequest(action: .stop, expected: expected, cursor: cursor), using: config.runtime
        )
        guard stopped.state == .absent else { throw DesktopError.offline }
        ingest(stopped)
    }

    /// 控制操作跨异步边界持有唯一写入权；废弃同时到达的旧轮询。
    func serial(_ entry: OperationPhase, _ body: @escaping @MainActor () async throws -> Void,
                success: @escaping () -> Void = {}) {
        guard !busy else { return }
        generation += 1
        phase = entry
        issue = nil
        operation = Task {
            var completed = false
            let stoppingRetry = entry == .stopping && snapshot.restarting
            do {
                try await body()
                completed = true
            } catch {
                if !(error is CancellationError), error as? ConfigStoreError != .write { showError(error) }
                if phase != .validating || error as? DesktopError == .conflict {
                    // 即使发起任务已取消，仍须用新请求确认清理结果。
                    let result = await Task { [self] in try await readSnapshot() }.result
                    switch result {
                    case .success(let value): ingest(value)
                    case .failure(let failure):
                        ingest(ServiceSnapshot(state: .unknown))
                        notice = failure.localizedDescription
                    }
                    if snapshot.state == .absent, let pending = record.pending,
                       error is CancellationError || pending.config == record.current ||
                        (showWizard && record.current.routes.isEmpty && matchesDraft(pending.config)) {
                        // 首次引导已有草稿，不用第二份冻结的候选拦住端口修正。
                        var next = record
                        next.pending = nil
                        persist(next)
                    }
                    reconcile()
                }
            }
            phase = .idle
            operation = nil
            if completed { success() }
            if stoppingRetry && snapshot.state == .listening { requestStop() }
        }
    }

    func showError(_ error: Error) {
        issue = error.localizedDescription
        if let failure = error as? DesktopError, let field = failure.field {
            formErrors[field] = failure.message
            if showWizard {
                switch field {
                case "nodePath", "projectPath": wizard.step = 1
                case "caFile", "tokenFile", "serverName": wizard.step = 2
                default: wizard.step = 3
                }
            }
        }
    }

    func requestQuit() {
        openConsole()
        guard !showProbeOptions, confirmation == nil else { return }
        guard !busy, snapshot.state != .starting || snapshot.restarting,
              snapshot.state != .stopping, snapshot.state != .loading else {
            issue = "请等待当前操作完成，或先取消启动。"
            return
        }
        guardChanges {
            if self.showWizard && !self.persistWizard() {
                self.confirm(Confirmation(
                    symbol: "pencil", title: "引导草稿未保存",
                    detail: "无法写入本次更改。放弃更改后继续退出，或返回检查配置。",
                    action: "放弃更改", destructive: true, cancel: "继续编辑", perform: self.confirmQuit
                ))
            } else {
                self.confirmQuit()
            }
        }
    }

    private func confirmQuit() {
        let keep = {
            self.probe.cancel()
            self.quitApplication()
        }
        if snapshot.state == .absent {
            keep()
            return
        }
        let owner = snapshot.instance
        let unknown = owner == nil
        let retry = snapshot.restarting
        let name = config.proxy.entryName
        confirm(Confirmation(
            symbol: "rectangle.portrait.and.arrow.right", title: "退出控制台？",
            detail: unknown ? "无法确认本地服务状态。仅退出不会发送停止命令。" :
                (retry ? "是否保留后台监管？" : "是否让本地\(name)继续在后台运行？"),
            action: unknown ? "仅退出控制台" : (retry ? "仅退出控制台，保留后台监管" : "仅退出控制台，保持\(name)运行"),
            alternative: unknown ? "重试" : "停止\(name)并退出",
            alternativeAction: {
                if unknown { self.refresh(); return }
                guard owner == self.snapshot.instance else { self.issue = DesktopError.conflict.message; return }
                self.requestStop(andQuit: true)
            }, perform: keep
        ))
    }
}
