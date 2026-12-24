import Foundation

enum Recovery {
    case candidate, writeBack, previousRunning, cancelledStart
}

extension AppModel {
    func bootstrap() async {
        guard initialRefresh else { return }
        await syncStatus()
        initialRefresh = false
        // 首次状态返回前就可以打开退出确认框，此时再启动会被退出打断，或留在后台。
        if canEdit, confirmation == nil, snapshot.state == .absent, config.preferences.startOnOpen,
           !showWizard, record.wizard?.route.id != config.selectedRouteID, config.errors.isEmpty {
            start()
        }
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

    func networkEnvironmentChanged() {
        probe.invalidate()
        resumeConnectionSampling()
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

    /// 崩溃可能发生在提交新入口和写回配置之间。仅尝试预先记下的入口，不按 PID 猜测所有权。
    func readSnapshot() async throws -> ServiceSnapshot {
        let old = record.current.runtime
        let pending = record.pending
        var runtimes = [old]
        if let pending, pending.config.runtime != old {
            if pending.phase == .starting || pending.phase == .cancelling { runtimes.insert(pending.config.runtime, at: 0) }
            else { runtimes.append(pending.config.runtime) }
        }
        var error: Error = DesktopError.offline
        for runtime in runtimes {
            do {
                let value: ServiceSnapshot = try await control.send(
                    ControlRequest(action: .snapshot, cursor: cursor), using: runtime
                )
                if value.state == .absent { return value }
                if value.instance != nil && (
                    (value.configRevision == record.configRevision &&
                     value.routeID == record.current.selectedRouteID && runtime == old) ||
                    (value.configRevision == pending?.configRevision &&
                     value.routeID == pending?.config.selectedRouteID &&
                     value.requestID == pending?.requestID && runtime == pending?.config.runtime)
                ) { return value }
                throw DesktopError.conflict
            } catch let failure {
                error = failure
            }
        }
        // 尚未选定运行环境时，只有明确不存在控制记录才允许新建配置。
        if let failure = error as? DesktopError, ["ERR_NODE", "ERR_PROJECT", "ERR_OFFLINE"].contains(failure.code) {
            do {
                _ = try FileManager.default.attributesOfItem(atPath: stateDir.appendingPathComponent("client.pid").path)
            } catch CocoaError.fileReadNoSuchFile {
                return ServiceSnapshot(state: .absent)
            }
        }
        throw error
    }

    func ingest(_ value: ServiceSnapshot) {
        let old = snapshot
        let previousEntry = config.proxy.entryName
        if old.instance != value.instance || value.state != .listening {
            probe.reset()
        }
        // 检查通过只说明当时的会话可用。检查本身可能就在等会话建立，进行中的不能取消。
        if !probe.isRunning, old.transport?.generation != value.transport?.generation
            || (old.transport?.session == .connected && value.transport?.session != .connected) {
            probe.invalidate()
        }
        snapshot = value
        uu.follow(value.transport)
        acceptLaunchValidation()
        if !quitBlocked { showingQuitWait = false }
        retryDate = value.retryAt.flatMap(ActivityFormat.timestamp)
        activity.ingest(runID: value.state == .listening ? value.runID : nil, metrics: value.metrics,
                        events: value.events, gap: value.gap, gapCount: value.gapCount, cursor: value.cursor)

        if value.state != .unknown { notice = nil }
        if !busy {
            if !initialRefresh && old.state == .listening &&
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
    }

    func reconcile() {
        recovery = nil
        guard let pending = record.pending else { return }
        if pending.phase == .cancelling && snapshot.state == .absent {
            recovery = .cancelledStart
            if !saveFailed { discardPending() }
        } else if pending.phase == .cancelling && snapshot.requestID == pending.requestID {
            recovery = .cancelledStart
        } else if snapshot.state == .absent {
            recovery = .candidate
        } else if snapshot.state == .listening {
            if snapshot.requestID == pending.requestID && snapshot.configRevision == pending.configRevision {
                recovery = .writeBack
                if !saveFailed { commitCandidate() }
            } else {
                recovery = .previousRunning
            }
        }
    }

    @discardableResult
    func commitCandidate() -> Bool {
        guard let change = record.pending, change.phase != .cancelling,
              snapshot.requestID == change.requestID, snapshot.routeID == change.config.selectedRouteID,
              snapshot.configRevision == change.configRevision, snapshot.state == .listening else { return false }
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
        recovery = nil
        issue = nil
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
