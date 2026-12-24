import Foundation

enum Recovery {
    case candidate, writeBack, previousRunning
}

extension AppModel {
    func bootstrap() async {
        guard initialRefresh else { return }
        await syncStatus()
        initialRefresh = false
        // 首次状态返回前就可以打开退出确认框，此时再启动会被退出打断，或留在后台。
        if canEdit, confirmation == nil, snapshot.state == .absent, config.preferences.startOnOpen,
           !showWizard, record.wizard == nil, config.errors.isEmpty {
            start()
        }
    }

    func refresh() {
        Task { await syncStatus() }
    }

    func syncStatus() async {
        guard !loadFailed, !busy, !isRefreshing else { return }
        isRefreshing = true
        defer { isRefreshing = false }
        let ticket = generation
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
            if pending.phase == .starting { runtimes.insert(pending.config.runtime, at: 0) }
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
        retryDate = value.retryAt.flatMap(ActivityFormat.timestamp)
        if let newCursor = value.cursor { cursor = newCursor }
        activity.ingest(runID: value.state == .listening ? value.runID : nil, metrics: value.metrics,
                        events: value.events, gap: value.gap, gapCount: value.gapCount)

        if value.state != .unknown { notice = nil }
        if !busy {
            if !initialRefresh && old.state == .listening &&
                (value.state == .backoff || value.state == .absent ||
                 (old.supervisorID == value.supervisorID && old.runID != value.runID)) {
                if value.state == .absent { issue = "后台\(config.proxy.entryName)已退出，请检查最近事件。" }
                if config.preferences.notifyOnUnexpectedExit && notifiedSupervisor != old.supervisorID {
                    notifiedSupervisor = old.supervisorID
                    unexpectedExit()
                }
            }
            if value.state == .listening && old.instance == value.instance { notifiedSupervisor = nil }
            reconcile()
        }
    }

    func reconcile() {
        recovery = nil
        guard let pending = record.pending else { return }
        if snapshot.state == .absent {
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
        guard let change = record.pending,
              snapshot.requestID == change.requestID, snapshot.routeID == change.config.selectedRouteID,
              snapshot.configRevision == change.configRevision, snapshot.state == .listening else { return false }
        var next = record
        next.current = change.config
        next.previous = change.config
        next.configRevision = change.configRevision
        next.pending = nil
        if persist(next) {
            recovery = nil
            issue = nil
            return true
        }
        recovery = .writeBack
        return false
    }

    func abandonChange() {
        guard !busy, recovery == .candidate || recovery == .previousRunning else { return }
        var next = record
        next.pending = nil
        guard persist(next) else { return }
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
        if formErrors["listenPort"] != nil || formErrors["listenHost"] != nil || formErrors["fixedTarget"] != nil { repairProxy() }
        else if formErrors["caFile"] != nil || formErrors["tokenFile"] != nil { repairIdentity() }
        else { repairRoute() }
    }
}
