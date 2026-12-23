import Foundation

extension WizardDraft {
    /// 引导暂缓后，从控制台编辑或删除同一条线路时，同步关联字段而不是用旧草稿覆盖新配置。
    func mergingChanges(from old: Configuration, to current: Configuration) -> WizardDraft? {
        var draft = self
        if old.runtime != current.runtime { draft.runtime = current.runtime }
        if old.proxy != current.proxy { draft.proxy = current.proxy }
        if old.probes != current.probes { draft.probes = current.probes }
        if let before = old.routes.first(where: { $0.id == route.id }) {
            guard let updated = current.routes.first(where: { $0.id == route.id }) else { return nil }
            if before != updated { draft.route = updated }
        }
        let id = draft.route.endpointID
        let before = old.endpoints.first { $0.id == id }
        let after = current.endpoints.first { $0.id == id }
        if before != after || id != endpoint.id {
            guard let after else { return nil }
            draft.endpoint = after
        }
        if draft.step == 4 && !draft.hasCheckTarget { draft.step = 3 }
        return draft
    }
}

extension AppModel {
    func continueSetup() {
        guard !showWizard, !busy, recovery == nil, !loadFailed else { return }
        openConsole()
        guardChanges {
            self.editor = nil
            self.showWizard = true
        }
    }

    func scheduleDraftSave() {
        draftSave?.cancel()
        draftSave = Task { [weak self] in
            try? await Task.sleep(for: .milliseconds(500))
            guard !Task.isCancelled, let self, showWizard, !busy else { return }
            persistWizard()
        }
    }

    @discardableResult
    func persistWizard() -> Bool {
        draftSave?.cancel()
        let draft = wizard.persistable
        if draft == record.wizard { return true }
        var next = record
        next.wizard = draft
        return persist(next)
    }

    func deferWizard() {
        guard persistWizard() else { return }
        showWizard = false
        page = .overview
    }

    func finishWizard() {
        draftSave?.cancel()
        var next = record
        next.wizard = nil
        guard persist(next) else { return }
        showWizard = false
        page = .overview
        formErrors = [:]
    }

    func launchWizard(check: Bool, reloadIdentity: Bool = false) {
        guard canEdit, !probe.isRunning, persistWizard() else { return }
        var candidate = config
        candidate.runtime = wizard.runtime
        candidate.proxy = wizard.proxy
        if !wizard.proxy.isFixed {
            candidate.probes = wizard.probes
            candidate.probes.mode = .quick
        }
        candidate.upsert(wizard.endpoint)
        candidate.upsert(wizard.route)
        candidate.selectedRouteID = wizard.route.id
        submit(candidate, launch: check, reloadIdentity: reloadIdentity) {
            if !check {
                self.finishWizard()
                return
            }
            self.verifyWizard()
        }
    }

    func verifyWizard() {
        wizard.step = 4
        guard persistWizard() else { return }
        runCheck()
    }

    func matchesDraft(_ candidate: Configuration) -> Bool {
        candidate.runtime == wizard.runtime && candidate.proxy == wizard.proxy &&
            candidate.selectedRoute == wizard.route && candidate.selectedEndpoint == wizard.endpoint &&
            (wizard.proxy.isFixed || candidate.probes.connect == wizard.probes.connect)
    }

    var wizardCheckIsCurrent: Bool {
        matchesDraft(config) && wizard.matchesCheck(probe.request, snapshot: snapshot)
    }
}
