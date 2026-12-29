import Foundation
import Observation

enum Recovery {
    case candidate, writeBack, previousRunning, cancelledStart
}

extension AppModel {
    func bootstrap(allowAutoStart: Bool = true) async {
        guard initialRefresh else { return }
        // 菜单和订阅也会发起首次查询。不能把 syncStatus 的并发去重当成状态已返回。
        if isRefreshing {
            while isRefreshing && !Task.isCancelled {
                await withCheckedContinuation { ready in
                    withObservationTracking { _ = isRefreshing } onChange: { ready.resume() }
                }
            }
            // 发起查询的调用方可能已经取消，仍需为自动启动取得首份回执。
            if snapshot.state == .loading && !Task.isCancelled { await syncStatus() }
        } else {
            await syncStatus()
        }
        await capture.finishReconciliation()
        guard initialRefresh, !Task.isCancelled else { return }
        initialRefresh = false
        if let entries {
            await entries.finishedBootstrap(of: self, allowAutoStart: allowAutoStart)
        } else if allowAutoStart && canStartOnOpen {
            start()
        }
        updatePeriodicProbe()
    }

    var canStartOnOpen: Bool {
        // 引导还没有完成的线路不自动启动。
        let unfinished = record.wizard.map { $0.route.id == config.remoteRoute?.id } ?? false
        // 首次状态返回前就可以打开退出确认框，此时再启动会被退出打断，或留在后台。
        return canEdit && confirmation == nil && capture.issue == nil && snapshot.state == .absent &&
            config.preferences.startOnOpen && !showWizard && !unfinished && config.errors.isEmpty
    }

    func refresh() {
        if !busy { saveCancellationIfNeeded() }
        Task { await syncStatus() }
    }

    func resumeConnectionSampling() {
        // 暂停或网络变化前已发出的采样不能成为新基线。首次查询还负责判定是否应自动启动。
        if isRefreshing && !initialRefresh { generation += 1 }
        activity.resetRates()
        refresh()
    }

    func networkEnvironmentChanged(_ category: NetworkCategory = .other) {
        networkID = category.newID()
        pendingNetworkID = networkID
        probe.invalidate()
        periodicProbe.reset()
        // 首次 NWPath 更新可能先于 bootstrap；不能让额外的刷新抢走自动启动所需的首份快照。
        if !initialRefresh { resumeConnectionSampling() }
        updateNetworkIfNeeded()
    }

    /// 切线、重启及唤醒可能交错，按顺序发布，跳过已经过期的中间网络。
    private func updateNetworkIfNeeded() {
        guard networkUpdate == nil, !busy, pendingNetworkID != nil, snapshot.state == .listening else { return }
        networkUpdate = Task {
            defer {
                networkUpdate = nil
                updatePeriodicProbe()
            }
            while let next = pendingNetworkID, !busy, snapshot.state == .listening, let expected = snapshot.instance {
                pendingNetworkID = nil
                do {
                    let _: EmptyResponse = try await control.send(
                        ControlRequest(action: .networkChanged, expected: expected, networkID: next), using: config.runtime
                    )
                } catch {
                    if networkID == next {
                        pendingNetworkID = next
                        if snapshot.instance == expected { notice = "网络变化尚未同步：\(error.localizedDescription)" }
                    }
                    break
                }
            }
        }
    }

    func syncNetworkState() {
        guard !busy else { return }
        updateNetworkIfNeeded()
        // 换代可能重新安装扩展。先取得所有入口的首份状态，撤销遗留接管则无需等待。
        if snapshot.state == .listening, config.capture.mode.usesNetworkExtension,
           entries?.awaitingInitialStatus == true { return }
        if record.pending?.phase != .cancelling {
            capture.reconcile(config.capture, snapshot: snapshot, fixed: config.proxy.isFixed)
        }
        updatePeriodicProbe()
    }

    func retryCapture() {
        guard canEdit else { return }
        let current = snapshot
        if current.state == .listening, config.capture.mode.usesNetworkExtension,
           pauseForCaptureReview(config, routes: runningRoutes, then: retryCapture) { return }
        Task {
            guard canEdit, snapshot.instance == current.instance else { return }
            do {
                if current.state == .listening {
                    if config.capture.mode != .manual {
                        try captureReview(for: config, routes: runningRoutes).validate()
                    }
                    try await capture.start(config.capture, snapshot: current, fixed: config.proxy.isFixed)
                } else {
                    try await capture.stop()
                }
                issue = nil
            } catch {
                issue = error.localizedDescription
            }
        }
    }

    func syncStatus() async {
        guard !loadFailed, !busy, !isRefreshing else { return }
        let ticket = generation
        refreshingGeneration = ticket
        defer { if refreshingGeneration == ticket { refreshingGeneration = nil } }
        do {
            let value = try await readSnapshot()
            guard ticket == generation, !Task.isCancelled else { return }
            ingest(value)
        } catch {
            guard ticket == generation, !Task.isCancelled else { return }
            ingest(ServiceSnapshot(state: .unknown))
            notice = error.localizedDescription
        }
    }

    /// 新旧配置共用同一应用包，只按本地监管协议中的请求、线路和运行版本核对归属。
    func readSnapshot() async throws -> ServiceSnapshot {
        let pending = record.pending
        do {
            let value: ServiceSnapshot = try await control.send(
                ControlRequest(action: .snapshot, cursor: cursor), using: store.runtime
            )
            if value.state == .absent { return value }
            let current = value.configRevision == record.configRevision && value.routeID == record.current.activeRouteID
            let candidate = pending.map {
                value.configRevision == $0.configRevision && value.routeID == $0.config.activeRouteID &&
                    value.requestID == $0.requestID
            } ?? false
            guard value.instance != nil && (current || candidate) else { throw DesktopError.conflict }
            return value
        } catch let failure as DesktopError where ["ERR_CORE", "ERR_PROJECT", "ERR_OFFLINE"].contains(failure.code) {
            // 内置组件异常时，只有明确不存在控制记录才允许新建配置。
            do {
                _ = try FileManager.default.attributesOfItem(atPath: stateDir.appendingPathComponent("client.pid").path)
            } catch CocoaError.fileReadNoSuchFile {
                return ServiceSnapshot(state: .absent)
            }
            throw failure
        }
    }

    func ingest(_ value: ServiceSnapshot) {
        let old = snapshot
        let previousEntry = config.proxy.entryName
        if old.instance != value.instance || value.state != .listening {
            probe.reset()
            periodicProbe.reset()
            selectedComponent = nil
        }
        // 缺失整批采样不表示线路消失。下次仍应与最近一次可观察的代次比较。
        if let routes = value.metrics?.routes, value.state == .listening {
            let current = routes.first { $0.id == value.routeID }
            if let previous = selectedComponent, previous.id == value.routeID {
                reconcileProbePath(from: previous, to: current)
            }
            selectedComponent = current
        }
        // 检查通过只说明当时的会话可用。检查本身可能就在等会话建立，进行中的不能取消。
        if usesUU {
            let wasConnected = old.transport?.session == .connected
            let connected = value.transport?.session == .connected
            let changed = old.transport?.generation != value.transport?.generation
            if !probe.isRunning, changed || (wasConnected && !connected) { probe.invalidate() }
            if (wasConnected && (!connected || changed)) || (!wasConnected && connected && periodicProbe.task == nil) {
                periodicProbe.reset()
            }
        }
        snapshot = value
        uu.follow(value.transport)
        if !quitBlocked { showingQuitWait = false }
        retryDate = value.retryAt.flatMap(ActivityFormat.timestamp)
        activity.ingest(runID: value.state == .listening ? value.runID : nil, metrics: value.metrics,
                        events: value.events, gap: value.gap, gapCount: value.gapCount, cursor: value.cursor)

        if value.state != .unknown { notice = nil }
        if !busy {
            if !initialRefresh && old.state == .listening && recovery != .cancelledStart &&
                (value.state == .backoff || value.state == .absent ||
                 (old.supervisorID == value.supervisorID && old.runID != value.runID)) {
                if value.state == .absent { issue = "后台\(previousEntry)已退出，请检查最近事件。" }
                if config.preferences.notifyOnUnexpectedExit && notifiedSupervisor != old.supervisorID {
                    notifiedSupervisor = old.supervisorID
                    unexpectedExit(previousEntry)
                }
            }
            if value.state == .listening && old.instance == value.instance { notifiedSupervisor = nil }
            reconcile()
        }
        acceptLaunchValidation()
        if !busy { syncNetworkState() }
    }

    private func reconcileProbePath(from previous: RouteHealth, to current: RouteHealth?) {
        let changed = previous.generation != nil && previous.generation != current?.generation
        let disconnected = previous.state == "ready" && current?.state != "ready"
        if probe.passed == true, disconnected || changed { probe.invalidate() }
        if previous.state == "ready", disconnected || changed {
            periodicProbe.reset()
            return
        }
        // 检查本身也会产生 OPEN/RESULT 成功采样，不能把它当成恢复事件再拨一次。
        guard let current, current.state == "ready", periodicProbe.task == nil,
              current.stage != ProbeStage.target.rawValue else { return }
        let recovered = previous.healthy == false && current.healthy == true && current.stage == ProbeStage.authentication.rawValue
        if previous.state != "ready" || recovered { periodicProbe.reset() }
    }

    func reconcile() {
        recovery = nil
        guard let pending = record.pending else { return }
        if pending.phase == .applying {
            reconcileSwitch(pending)
        } else if pending.phase == .cancelling && snapshot.state == .absent {
            recovery = .cancelledStart
            if !saveFailed { discardPending() }
        } else if pending.phase == .cancelling && snapshot.requestID == pending.requestID {
            recovery = .cancelledStart
        } else if snapshot.state == .absent {
            recovery = .candidate
        } else if snapshot.state == .listening {
            if pending.listener(in: snapshot) != nil {
                recovery = .writeBack
                commitCandidate(automatically: true)
            } else {
                recovery = .previousRunning
            }
        }
    }

    /// 没有生效的切换不需要用户处理：入口从未离开原来的配置。
    private func reconcileSwitch(_ pending: PendingChange) {
        if snapshot.requestID == pending.requestID && snapshot.configRevision == pending.configRevision {
            // 生效后入口异常退出时，监管者会以新配置重启它，等恢复监听再写回。
            guard snapshot.state == .listening else { return }
            recovery = .writeBack
            commitCandidate(automatically: true)
            return
        }
        // 入口仍在准备这一次切换，或者状态还没有核实，结果未定。
        guard snapshot.switching?.requestID != pending.requestID,
              snapshot.state != .unknown, snapshot.state != .loading else { return }
        // 后台已经停止，无从得知它停止之前有没有生效，交给用户决定重试还是放弃。
        guard snapshot.state != .absent else {
            recovery = .candidate
            return
        }
        var next = record
        next.pending = nil
        guard persist(next) else {
            recovery = .previousRunning
            return
        }
        if issue == nil {
            failedOutbound = pending.config.outbound == record.current.outbound ? nil : pending.config.outbound
            issue = "上次更改没有生效，仍使用原来的配置。"
        }
    }

    @discardableResult
    func commitCandidate(automatically: Bool = false) -> Bool {
        guard let change = record.pending, change.phase != .cancelling, change.listener(in: snapshot) != nil else {
            return false
        }
        // 切换沿用已有的监听，不会产生新的占用。
        if change.phase != .applying, let conflict = listenerConflict(snapshot, for: change) {
            // 重开或重试写回时已不持有在途启动，只记录取消并让用户核对、停止实际实例。
            markStartCancelling()
            recovery = .cancelledStart
            cancellationIssue = conflict.message
            issue = conflict.message
            return false
        }
        guard !automatically || !saveFailed else { return false }
        // 重试或重载后的写回不再经过原编辑器的回调。等候快照时挂载的设置仍以旧配置为基线。
        // 仅启动已保存的参数时，不影响窗口中无关的编辑。
        let submittedEdit = !showWizard && pendingReplacesDraft
        let resetForm = recovery == .writeBack && submittedEdit
        var next = record
        next.current = change.config
        next.previous = change.config
        next.configRevision = change.configRevision
        next.pending = nil
        if persist(next) {
            if resetForm {
                if editor != nil { browsedEndpointID = change.config.selectedEndpoint?.id }
                editor = nil
                dirty = false
                formErrors = [:]
                formResetID += 1
            }
            recovery = nil
            issue = nil
            return true
        }
        // 本次编辑已经写入候选且实际生效，关窗不能再承诺通过放弃草稿撤回它。
        if submittedEdit { dirty = false }
        recovery = .writeBack
        return false
    }

    func abandonChange() {
        guard !busy, recovery == .candidate || recovery == .previousRunning ||
                (recovery == .cancelledStart && snapshot.state == .absent) else { return }
        discardPending()
    }

    private func discardPending() {
        let resetEditor = editor != nil && pendingReplacesDraft
        var next = record
        next.pending = nil
        guard persist(next) else { return }
        // 设置和已生效的表单仍可能显示刚放弃的参数。独立草稿及未能启动的编辑保留给用户修正。
        if !dirty && (page == .settings || resetEditor) { formResetID += 1 }
        // absent 只证明监听已消失，不能代替取消启动或补偿停机的组件清理回执。
        issue = cancellationIssue
        cancellationIssue = nil
        recovery = nil
    }

    func editCandidate() {
        guard recovery == .candidate, let pending = record.pending, !busy else { return }
        if showWizard || dirty {
            // 原编辑器仍在时仅解锁这次提交，不把失败的候选当成已应用设置。
            abandonChange()
            return
        }
        var next = record
        next.current = pending.config
        next.configRevision = nil
        next.pending = nil
        guard persist(next) else { return }
        recovery = nil
        issue = nil
        dirty = false
        formResetID += 1
        editor = nil
        if formErrors.isEmpty { repairRoute() }
        else { repairConfiguration() }
    }
}
