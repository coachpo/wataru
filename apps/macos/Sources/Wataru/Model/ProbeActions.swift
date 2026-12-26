import Foundation

extension AppModel {
    var latestProbe: ProbeController {
        if periodicProbe.isLatest || probe.idle, let result = periodicProbe.result { return result }
        return probe
    }

    var latestProbeSummary: String {
        if latestProbe !== probe { return "定时 · \(latestProbe.summary)" }
        if record.periodicProbeSeconds != nil, probe.idle, snapshot.state == .listening { return "等待定时检查" }
        return probe.summary
    }

    func setPeriodicProbe(seconds: Int?) {
        guard canEdit, record.pending == nil, seconds != record.periodicProbeSeconds else { return }
        if let seconds {
            guard PeriodicProbe.intervals.contains(seconds), config.hasPeriodicTarget else { return }
        }
        var next = record
        next.periodicProbeSeconds = seconds
        if persist(next) { updatePeriodicProbe() }
    }

    private var periodicInterval: Int? {
        guard let seconds = record.periodicProbeSeconds, PeriodicProbe.intervals.contains(seconds),
              !initialRefresh, entries?.isMonitoring != false, entries?.stoppingAll != true,
              canProbe, !needsReload, !loadFailed, record.pending == nil, !probe.awaitingCompletion,
              let owner = snapshot.instance, owner.configRevision == record.configRevision,
              owner.routeID == record.current.selectedRouteID,
              pendingNetworkID == nil, networkUpdate == nil else { return nil }
        if let component = selectedComponent, component.state == "backoff" || component.state == "failed" { return nil }
        if let status = uuStatus, status.session != .connected { return nil }
        return seconds
    }

    func updatePeriodicProbe() {
        guard let seconds = periodicInterval else { return }
        periodicProbe.checkIfDue(every: seconds, config: config) { [weak self] request, progress in
            guard let self, periodicInterval != nil else { throw CancellationError() }
            // 另一控制台关闭定时检查或修改目标不会更换监听代次。仅在到期派单时核对磁盘版本。
            guard try store.load().version == record.version else {
                needsReload = true
                periodicProbe.reset()
                throw CancellationError()
            }
            return try await performProbe(request, progress: progress, periodic: true)
        }
    }

    func runCheck() {
        guard canProbe else { return }
        if probe.isRunning { navigate(.diagnostics); return }
        if !config.proxy.isFixed, config.probes.error != nil {
            openConsole()
            guardChanges {
                self.editor = nil
                self.page = .diagnostics
                self.showProbeOptions = true
            }
            return
        }
        periodicProbe.postpone()
        if config.proxy.isFixed { probe.startFixed(run: performManualProbe) }
        else { probe.start(options: config.probes, run: performManualProbe) }
    }

    func reviewCheck() {
        guard canProbe, probe.canReview else { return }
        periodicProbe.postpone()
        probe.startAutomaticReview(run: performManualProbe)
    }

    private func performManualProbe(_ request: ProbeRequest,
                                    progress: @escaping ProbeProgressHandler) async throws -> ProbeResponse {
        // 取消后控制通道仍需等旧检查收尾，避免和用户刚发起的检查争用同一条线路。
        await periodicProbe.task?.value
        try Task.checkCancellation()
        defer {
            if !Task.isCancelled { periodicProbe.postpone() }
        }
        return try await performProbe(request, progress: progress, periodic: false)
    }

    private func performProbe(_ request: ProbeRequest, progress: @escaping ProbeProgressHandler,
                              periodic: Bool) async throws -> ProbeResponse {
        guard let owner = snapshot.instance, owner.state == .listening,
              config.proxy.isFixed == (request.mode == .fixed) else { throw DesktopError.conflict }
        let reply: ProbeResponse = try await control.call(
            ControlRequest(action: .probe, expected: owner, probe: request), using: config.runtime,
            progress: { [weak self] event in
                guard self?.snapshot.instance == owner, case .probe(let update) = event else { return }
                progress(update)
            }
        )
        try Task.checkCancellation()
        guard snapshot.instance == owner else { throw CancellationError() }
        guard usesUU || config.selectedRoute?.transport == .cloudflare else {
            if !periodic { refresh() }
            return reply
        }
        // 首次检查可能等候组件就绪。在交付结果前重新采样，避免把新会话的成功归到启动时的代次。
        generation += 1
        let ticket = generation
        refreshingGeneration = ticket
        defer { if refreshingGeneration == ticket { refreshingGeneration = nil } }
        let latest = try await readSnapshot()
        try Task.checkCancellation()
        guard generation == ticket, snapshot.instance == owner, latest.instance == owner else {
            throw CancellationError()
        }
        ingest(latest)
        // 回执与采样之间也可能掉线；不能在明确已失效的组件上留下通过标记。
        if let routes = latest.metrics?.routes, routes.first(where: { $0.id == owner.routeID })?.state != "ready",
           !reply.results.isEmpty, reply.results.allSatisfy({ $0.outcome == .succeeded }) {
            if !periodic { probe.invalidate() }
            throw CancellationError()
        }
        return reply
    }

    /// 检查结果加上此刻的 UU 会话。只含结构化字段，不带设备、地址和账号。
    var diagnosticReport: String { diagnosticReport(for: latestProbe) }

    func diagnosticReport(for probe: ProbeController) -> String {
        guard let status = uuStatus else { return probe.report }
        let line = ["UU", status.session.rawValue, status.route.rawValue, "会话 \(status.generation)", status.problem,
                    status.version.map { "uu-client \($0)" }].compactMap { $0 }.joined(separator: " · ")
        let target = status.mappingHeadline.map { ["TCP 映射：\($0)"] } ?? []
        return ([probe.report, line] + target + status.mappingLines).joined(separator: "\n")
    }

    @discardableResult
    func saveProbes(_ options: ProbeOptions) -> Bool {
        guard canEdit, !config.proxy.isFixed, options.error == nil else { return false }
        if options == config.probes {
            discardSaveFailure(for: .probes)
            return true
        }
        var next = record
        next.current.probes = options
        guard persist(next, from: .probes) else { return false }
        probe.reset()
        return true
    }
}
