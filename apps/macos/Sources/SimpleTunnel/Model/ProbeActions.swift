import Foundation

extension AppModel {
    func runCheck() {
        guard canProbe else { return }
        if probe.isRunning { navigate(.diagnostics); return }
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

    func performProbe(_ request: ProbeRequest, progress: @escaping ProgressHandler) async throws -> ProbeResponse {
        guard let owner = snapshot.instance, owner.state == .listening else { throw DesktopError.conflict }
        let reply: ProbeResponse = try await control.call(
            ControlRequest(action: .probe, expected: owner, probe: request), using: config.runtime,
            progress: { [weak self] event in
                guard self?.snapshot.instance == owner else { return }
                progress(event)
            }
        )
        guard snapshot.instance == owner else { throw CancellationError() }
        refresh()
        return reply
    }

    @discardableResult
    func saveProbes(_ options: ProbeOptions) -> Bool {
        guard canEdit, options.error == nil else { return false }
        if options == config.probes { return true }
        var next = record
        next.current.probes = options
        guard persist(next) else { return false }
        probe.reset()
        return true
    }
}
