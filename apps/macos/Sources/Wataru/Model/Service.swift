import Foundation

enum LaunchFeedback { case form, saved, restore }

enum ServiceCommand {
    case stopping
    case launch(Configuration, LaunchConfig, LaunchFeedback)
}

extension AppModel {
    /// 退出登录影响使用这份授权的所有线路，不影响官方客户端和账号里的设备登记。
    func signOutUU(using runtime: RuntimeConfig) {
        let usesAccount = snapshot.state == .listening && (config.launchConfig?.routes.contains { $0.kind == .uu } == true)
        let live = usesAccount ? "正在使用的 UU 连接会断开。\n" : ""
        let count = config.routes.count { $0.transport == .uu }
        confirm(Confirmation(
            symbol: "rectangle.portrait.and.arrow.right", title: "退出 UU 登录？",
            detail: "\(live)\(count) 条 UU 线路在重新扫码前不可用，线路和设备选择会保留。\n只删除这台 Mac 上本应用的授权，不影响 UU 官方客户端，也不会从账号中移除设备。",
            action: "退出登录", destructive: true
        ) {
            Task {
                do { try await self.uu.signOut(using: runtime) } catch { self.issue = UUProblem.describe(error) }
            }
        })
    }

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
        operation?.cancel()
        markStartCancelling()
    }

    func markStartCancelling() {
        if phase == .starting { phase = .cancelling }
        // 回执可能已发出。即使中途退出，重新接回的实例也不能作为已申请保存的候选写回。
        guard record.pending != nil else { return }
        record.pending?.phase = .cancelling
        cancellationNeedsSave = true
        saveCancellationIfNeeded()
    }

    /// 标记写入失败时，内存是取消意图的唯一副本。刷新、重载或退出前只补记这笔请求，
    /// 不重发结果未知的停止操作，也不把磁盘上的其他启动视作本次取消的对象。
    @discardableResult
    func saveCancellationIfNeeded() -> Bool {
        guard cancellationNeedsSave, let change = record.pending else { return true }
        do {
            let saved = try store.markCancelling(change)
            // 锁内合并可能同时取回了另一窗口的新引导。不能用新的版本号保存旧的内存草稿。
            if saved.wizard != record.wizard {
                if showWizard && wizard != record.wizard && wizard != saved.wizard {
                    throw ConfigStoreError.conflict
                }
                if saved.wizard == nil { showWizard = false }
                wizard = saved.wizard ?? WizardDraft(configuration: saved.current)
            }
            record = saved
            cancellationNeedsSave = false
            clearSaveFailure()
            needsReload = false
        } catch {
            reportSaveFailure(error)
            // 版本冲突时需要重载；原请求已被替换或取消标记已落盘，不能覆盖其他编辑。
            cancellationNeedsSave = (error as? ConfigStoreError) != .conflict
        }
        return !cancellationNeedsSave
    }

    func requestStop(andQuit: Bool = false) {
        guard !busy, let owner = snapshot.instance else { return }
        let stop = {
            self.serial(.stopping) {
                try await self.stop(owner)
                self.reconcile()
                if andQuit { self.finishQuit() }
            } failure: {
                // 旧代的停止重试不能直接停止已恢复的监听。重问时保留原来的退出意图。
                guard owner.state != .listening, self.snapshot.state == .listening else { return }
                if andQuit { self.requestQuit() } else { self.requestStop() }
            }
        }
        if andQuit || snapshot.restarting {
            stop()
        } else if owner.state == .listening {
            let count = snapshot.metrics.map { "当前有 \($0.activeCount) 条活跃连接。\n" } ?? ""
            let name = config.proxy.entryName
            let uu = usesUU ? "UU 会话会一并断开，登录状态保留。" : ""
            confirm(Confirmation(symbol: "stop.fill", title: "停止本地\(name)？",
                                 detail: count + "停止\(name)会关闭监听并中断当前连接。" + uu,
                                 action: "停止\(name)", perform: stop))
        }
    }

    func stop(_ expected: Instance) async throws {
        guard snapshot.instance == expected else { throw DesktopError.conflict }
        try entries?.localTun.withdraw(self)
        probe.reset()
        periodicProbe.reset()
        phase = .stopping
        try await capture.stop(expected: expected)
        let stopped: ServiceSnapshot = try await control.send(
            ControlRequest(action: .stop, expected: expected, cursor: cursor), using: config.runtime
        )
        guard stopped.state == .absent else { throw DesktopError.offline }
        ingest(stopped)
    }

    private func preflight(_ args: LaunchConfig, using runtime: RuntimeConfig) async throws {
        try capture.preflight(args.capture)
        let accepted: Validated = try await control.send(ControlRequest(action: .preflight, config: args),
                                                          using: runtime)
        guard accepted.uu == args.uu else {
            throw DesktopError(code: "ERR_PROJECT", message: "内置 UU 与控制组件不配套，请重新安装 Wataru。",
                               field: "corePath", capability: "uu")
        }
        guard accepted.cloudflare == args.cloudflare, accepted.selectedRouteID == args.selectedRouteID else {
            throw DesktopError(code: "ERR_PROJECT", message: "内置控制组件未确认线路，请重新安装 Wataru。",
                               field: "corePath")
        }
        // 省略固定目标意味着普通代理，预检必须确认入口模式和目标。
        guard accepted.fixedTarget == args.fixedTarget else {
            throw DesktopError(code: "ERR_FIXED_UNSUPPORTED", message: "控制组件未确认固定 TCP 目标，请重新安装 Wataru。",
                               field: "corePath")
        }
    }

    /// 控制操作跨异步边界持有唯一写入权；废弃同时到达的旧轮询。
    func serial(_ command: ServiceCommand,
                _ body: @escaping @MainActor () async throws -> Void,
                success: @escaping () -> Void = {}, failure: @escaping () -> Void = {}) {
        guard !busy else { return }
        pendingAutoStartVersion = nil
        if case .launch(let candidate, _, _) = command,
           pauseForCaptureReview(candidate, then: {
               self.serial(command, body, success: success, failure: failure)
           }) { return }
        // 与上面的确认检查同在一次主线程执行中完成预留。下一入口必须先看到本次意向再决定是否询问。
        let reservation = Result {
            if case .launch(let candidate, _, _) = command, let entries {
                try entries.reserve(candidate, for: self)
            }
        }
        generation += 1
        switch command {
        case .stopping: phase = .stopping
        case .launch: phase = .validating
        }
        cancellationIssue = nil
        issue = nil
        operation = Task {
            var completed = false
            let previousRun = observedListenerID
            var verifiedRuntime: RuntimeConfig?
            do {
                if case .launch(let candidate, let args, _) = command {
                    try reservation.get()
                    try await preflight(args, using: candidate.runtime)
                    acceptPreflight(candidate)
                    verifiedRuntime = candidate.runtime
                }
                try await body()
                completed = true
            } catch {
                var launchFailure: String?
                if !(error is CancellationError), error as? ConfigStoreError != .write {
                    // 停旧回执和候选启动之间仍须核对接管范围。收到 absent 才能区分
                    // 候选被拒与停旧失败；两者都不应把旧环境的错误标在新表单上。
                    if phase == .stopping, snapshot.state == .absent, case .launch = command {
                        issue = "原服务已停止，新配置尚未启动：\(UUProblem.describe(error))"
                    } else if phase == .stopping {
                        issue = "停止本地服务失败：\(UUProblem.describe(error))"
                        if record.pending?.phase == .cancelling { cancellationIssue = issue }
                    } else if phase == .starting, record.pending == nil, snapshot.state == .listening {
                        issue = "本地入口已启动，但系统接管失败：\(error.localizedDescription)"
                    } else if case .launch(let candidate, _, let feedback) = command {
                        reportLaunchFailure(error, candidate: candidate, feedback: feedback)
                        launchFailure = issue
                    }
                }
                if phase != .validating || error as? DesktopError == .conflict {
                    // 即使发起任务已取消，仍须用新请求确认清理结果。
                    let result = await Task { [self] in try await snapshotAfterFailure(command) }.result
                    // 查询期间仍可能收到取消。此时保存提示可以覆盖 issue，但不能替代先前的
                    // 启动回执；复查中若已有补偿停机的结果，则保留更具体的那一份。
                    if phase == .cancelling, cancellationIssue == nil { cancellationIssue = launchFailure }
                    switch result {
                    case .success(let value): ingest(value)
                    case .failure(let failure):
                        ingest(ServiceSnapshot(state: .unknown))
                        notice = failure.localizedDescription
                    }
                    if snapshot.state == .absent, let pending = record.pending, pending.phase != .cancelling,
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
            // 通过预检后仍可能在确认或绑定处停下。已挂载表单按自己的输入复核，不用先前的缓存。
            if let verifiedRuntime, previousRun == observedListenerID { recheckFiles(using: verifiedRuntime) }
            reservedConfiguration = nil
            phase = .idle
            syncNetworkState()
            if !quitBlocked { showingQuitWait = false }
            operation = nil
            if completed { success() } else { failure() }
        }
    }

    private func snapshotAfterFailure(_ command: ServiceCommand) async throws -> ServiceSnapshot {
        let value = try await readSnapshot()
        // 启动回执丢失时，首次复查仍属于在途启动。已经交接或发过补偿的请求只核对状态。
        guard case .launch(_, _, let feedback) = command, phase == .starting, snapshot.state == .absent,
              let change = record.pending, change.phase == .starting,
              let owner = change.listener(in: value) else { return value }
        do {
            try await checkUnclaimedLaunch(value, owner: owner, change: change)
            return value
        } catch {
            reportLaunchFailure(error, candidate: change.config, feedback: feedback)
            return try await readSnapshot()
        }
    }

    private func reportLaunchFailure(_ error: Error, candidate: Configuration, feedback: LaunchFeedback) {
        switch feedback {
        case .saved: issue = "启动已保存的配置失败：\(UUProblem.describe(error))"
        case .restore: issue = "恢复上次配置失败：\(UUProblem.describe(error))"
        case .form: showError(error, candidate: candidate)
        }
        if phase == .cancelling { cancellationIssue = issue }
    }

    func showError(_ error: Error, candidate: Configuration? = nil, routeID: String? = nil) {
        if let failure = error as? DesktopError, let field = failure.field {
            if showWizard, let id = failure.routeID, id != wizard.route.id,
               let route = candidate?.routes.first(where: { $0.id == id }) {
                // 引导只能编辑当前线路，不能把其他出口的凭据错误归到这里。
                formErrors = [:]
                issue = "请先在「出口与线路」中检查「\(route.name)」：\(failure.message)"
                return
            }
            rejectedField = RejectedField(field, error: failure, candidate: candidate, routeID: routeID)
            formErrors = [field: failure.message]
            if showWizard {
                switch field {
                case "corePath": wizard.step = 1
                case "caFile", "tokenFile", "serverName": wizard.step = 2
                default: wizard.step = 3
                }
            } else if (dirty || editor != nil) && !showingFailedForm {
                // 外部文件等错误仍须提示，但不能用当前草稿无法编辑的字段锁死重新预检。
                formErrors = [:]
            }
        }
        issue = UUProblem.describe(error)
    }

    var quitBlocked: Bool {
        busy || (snapshot.state == .starting && !snapshot.restarting) ||
            snapshot.state == .stopping || (snapshot.state == .loading && !initialRefresh)
    }

    func requestQuit(keepRunning: Bool? = nil) {
        if let entries, entries.entries.count > 1 || entries.localTun.ownsCapture {
            entries.requestQuit(keepRunning: keepRunning)
            return
        }
        if keepRunning == nil { openConsole() }
        guard !showProbeOptions, !editingPolicyRule, confirmation == nil else { return }
        guard !quitBlocked else {
            showingQuitWait = true
            return
        }
        let owner = snapshot.instance
        let quit = {
            if let keepRunning, let owner {
                if keepRunning { self.finishQuit() }
                else if self.snapshot.instance == owner {
                    self.confirm(Confirmation(
                        symbol: "stop.circle", title: "停止服务并退出？",
                        detail: "这将中断现有连接，并恢复仍由 Wataru 管理的网络设置。",
                        action: "停止并退出", destructive: true
                    ) {
                        guard self.snapshot.instance == owner else { self.issue = DesktopError.conflict.message; return }
                        self.requestStop(andQuit: true)
                    })
                } else { self.issue = DesktopError.conflict.message }
            } else {
                self.confirmQuit()
            }
        }
        guardChanges {
            if self.showWizard && !self.persistWizard() {
                self.confirm(Confirmation(
                    symbol: "pencil", title: "引导草稿未保存",
                    detail: "无法写入本次更改。放弃更改后继续退出，或返回检查配置。",
                    action: "放弃更改", destructive: true, cancel: "继续编辑", perform: quit
                ))
            } else {
                quit()
            }
        }
    }

    private func finishQuit() {
        guard saveCancellationIfNeeded() else { return }
        probe.cancel()
        uu.cancelSignIn()
        quitApplication()
    }

    private func confirmQuit() {
        if snapshot.state == .absent {
            finishQuit()
            return
        }
        let owner = snapshot.instance
        let unknown = owner == nil
        let loading = snapshot.state == .loading
        let retry = snapshot.restarting
        let name = config.proxy.entryName
        confirm(Confirmation(
            symbol: "rectangle.portrait.and.arrow.right", title: "退出控制台？",
            detail: unknown ? "\(loading ? "仍在读取" : "无法确认")本地服务状态。仅退出不会发送停止命令。" :
                (retry ? "是否保留后台监管？" : "是否让本地\(name)\(usesUU ? "和 UU 连接" : "")继续在后台运行？") +
                "\n保留后台会隐藏控制台和程序坞图标，菜单栏仍可停止服务。",
            action: unknown ? "仅退出控制台" : (retry ? "仅退出控制台，保留后台监管" : "仅退出控制台，保持\(name)运行"),
            alternative: loading ? nil : (unknown ? "重试" : "停止\(name)并退出"),
            alternativeFirst: !unknown && !config.preferences.keepRunningOnQuit,
            alternativeDestructive: !unknown,
            alternativeAction: {
                if unknown { self.refresh(); return }
                guard owner == self.snapshot.instance else {
                    if retry && self.snapshot.state == .listening { self.requestQuit() }
                    else { self.issue = DesktopError.conflict.message }
                    return
                }
                self.requestStop(andQuit: true)
            }, perform: finishQuit
        ))
    }
}
