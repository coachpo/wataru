import Foundation

extension AppModel {
    func runCheck() {
        guard canProbe else { return }
        if probe.isRunning { navigate(.diagnostics); return }
        if config.proxy.isFixed {
            probe.startFixed(run: performProbe)
            return
        }
        guard config.probes.error == nil else {
            openConsole()
            guardChanges {
                self.editor = nil
                self.page = .diagnostics
                self.showProbeOptions = true
            }
            return
        }
        probe.start(options: config.probes, run: performProbe)
    }

    func performProbe(_ request: ProbeRequest, progress: @escaping ProbeProgressHandler) async throws -> ProbeResponse {
        guard let owner = snapshot.instance, owner.state == .listening,
              config.proxy.isFixed == (request.mode == .fixed) else { throw DesktopError.conflict }
        let reply: ProbeResponse = try await control.call(
            ControlRequest(action: .probe, expected: owner, probe: request), using: config.runtime,
            progress: { [weak self] event in
                guard self?.snapshot.instance == owner, case .probe(let update) = event else { return }
                progress(update)
            }
        )
        guard snapshot.instance == owner else { throw CancellationError() }
        guard usesUU || config.selectedRoute?.transport == .cloudflare else {
            refresh()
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
            probe.invalidate()
            throw CancellationError()
        }
        return reply
    }

    /// 检查结果加上此刻的 UU 会话。只含结构化字段，不带设备、地址和账号。
    var diagnosticReport: String {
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
