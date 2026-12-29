import Foundation

extension WizardDraft {
    init(configuration: Configuration) {
        self.init(runtime: configuration.runtime, proxy: configuration.proxy,
                  capture: configuration.capture, bypass: configuration.bypass)
    }

    /// 出口和线路都还没有填写。
    var isBlank: Bool {
        endpoint == Endpoint(id: endpoint.id) && route == Route(id: route.id, endpointID: endpoint.id)
    }

    func canSubmit(check: Bool) -> Bool {
        routeErrors.isEmpty && (!check || hasCheckTarget)
    }

    static let fixedProxyTimeout = "45"

    func offersFixedProxy(in config: Configuration) -> Bool {
        config.routes.isEmpty && !proxy.isFixed && capture.mode == .manual
    }

    func usesFixedProxy(in config: Configuration) -> Bool {
        fixedProxy && offersFixedProxy(in: config)
    }

    func applying(to config: Configuration) -> Configuration {
        var candidate = config
        candidate.runtime = runtime
        candidate.proxy = proxy
        candidate.capture = proxy.isFixed ? CaptureProfile() : capture
        candidate.bypass = bypass
        if usesFixedProxy(in: config) {
            candidate.policy.mode = .proxy
            candidate.routePolicy = .locked
            candidate.limits.connectSeconds = Self.fixedProxyTimeout
        }
        if !proxy.isFixed {
            // 引导只编辑 CONNECT，不能用草稿中不可见的默认值覆盖完整检查的其他目标。
            candidate.probes.connect = probes.connect
            candidate.probes.mode = .quick
        }
        candidate.upsert(endpoint)
        candidate.upsert(route)
        candidate.direct = nil
        candidate.selectedRouteID = route.id
        return candidate
    }

    // 从固定映射切回代理后，原先隐藏的检查网址和预期状态可能还没有填完。
    fileprivate mutating func validateVerificationStep() {
        if step == 4 && !canSubmit(check: true) { step = 3 }
    }

    /// 暂缓引导后，只同步用户在控制台实际修改的字段；同一表单的其他输入仍属于引导草稿。
    func mergingChanges(from old: Configuration, to current: Configuration) -> WizardDraft? {
        var draft = self
        if old.runtime != current.runtime { draft.runtime = current.runtime }
        if old.capture != current.capture { draft.capture = current.capture }
        if old.policy != current.policy || old.routePolicy != current.routePolicy ||
            old.routePolicies != current.routePolicies || old.limits.connectSeconds != current.limits.connectSeconds {
            // 暂缓引导后手动修改的设置优先，仍可在向导中重新选择预设。
            draft.fixedProxy = false
        }
        if old.bypass != current.bypass { draft.bypass = current.bypass }
        if old.proxy.listenHost != current.proxy.listenHost { draft.proxy.listenHost = current.proxy.listenHost }
        if old.proxy.listenPort != current.proxy.listenPort { draft.proxy.listenPort = current.proxy.listenPort }
        if old.proxy.fixedTarget != current.proxy.fixedTarget { draft.proxy.fixedTarget = current.proxy.fixedTarget }
        if draft.proxy.isFixed { draft.capture = CaptureProfile() }
        // 每个检查目标连同其响应预期一起同步，不把一个目标的验证条件用于另一个目标。
        if old.probes.mode != current.probes.mode { draft.probes.mode = current.probes.mode }
        if old.probes.connect != current.probes.connect { draft.probes.connect = current.probes.connect }
        if old.probes.socks != current.probes.socks { draft.probes.socks = current.probes.socks }
        if old.probes.http != current.probes.http { draft.probes.http = current.probes.http }
        if let before = old.routes.first(where: { $0.id == route.id }) {
            guard let updated = current.routes.first(where: { $0.id == route.id }) else { return nil }
            if before.name != updated.name { draft.route.name = updated.name }
            if before.endpointID != updated.endpointID { draft.route.endpointID = updated.endpointID }
            if before.transport != updated.transport { draft.route.transport = updated.transport }
            if before.dialHost != updated.dialHost { draft.route.dialHost = updated.dialHost }
            if before.dialPort != updated.dialPort { draft.route.dialPort = updated.dialPort }
            if before.hostname != updated.hostname { draft.route.hostname = updated.hostname }
            if before.uu != updated.uu {
                if let original = before.uu, let saved = updated.uu, var edited = draft.route.uu {
                    // 名称仅属于对应的设备，刷新已保存的名称不能给另一个草稿设备改名。
                    if original.deviceID != saved.deviceID {
                        edited.deviceID = saved.deviceID
                        edited.deviceName = saved.deviceName
                    } else if original.deviceName != saved.deviceName, edited.deviceID == saved.deviceID {
                        edited.deviceName = saved.deviceName
                    }
                    if original.host != saved.host { edited.host = saved.host }
                    if original.port != saved.port { edited.port = saved.port }
                    draft.route.uu = edited
                } else {
                    draft.route.uu = updated.uu
                }
            }
        }
        let id = draft.route.endpointID
        let before = old.endpoints.first { $0.id == id }
        let after = current.endpoints.first { $0.id == id }
        if before != after || id != endpoint.id {
            guard let after else { return nil }
            if let before, id == endpoint.id {
                if before.name != after.name { draft.endpoint.name = after.name }
                if before.serverName != after.serverName { draft.endpoint.serverName = after.serverName }
                if before.caFile != after.caFile || before.requiresPrivateCA != after.requiresPrivateCA {
                    draft.endpoint.caFile = after.caFile
                    draft.endpoint.requiresPrivateCA = after.requiresPrivateCA
                }
                if before.tokenFile != after.tokenFile { draft.endpoint.tokenFile = after.tokenFile }
            } else {
                draft.endpoint = after
            }
        }
        draft.validateVerificationStep()
        return draft
    }
}

extension AppModel {
    // 待确认的参数会重写暂缓的引导基线。先完成合并，再让用户继续编辑。
    var canContinueSetup: Bool {
        !showWizard && canEditDraft && recovery == nil && !loadFailed
    }

    func continueSetup() {
        guard canContinueSetup else { return }
        openConsole()
        guardChanges {
            self.editor = nil
            self.wizard.validateVerificationStep()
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
        if draft == record.wizard {
            discardSaveFailure(for: .wizard)
            return true
        }
        var next = record
        next.wizard = draft
        return persist(next, from: .wizard)
    }

    func deferWizard() {
        guard persistWizard() else { return }
        formErrors = [:]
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

    /// 不配置出口，先由本机直接连接。代理地址和之后添加的出口都沿用这个入口，没有填写过的引导不再保留。
    func startLocally() {
        guard canEdit, !config.proxy.isFixed else { return }
        var candidate = config
        candidate.runtime = wizard.runtime
        candidate.choose(.local)
        let untouched = wizard == WizardDraft(step: wizard.step, runtime: wizard.runtime, endpoint: wizard.endpoint,
                                              route: wizard.route, proxy: config.proxy, capture: config.capture,
                                              bypass: config.bypass) && wizard.isBlank
        submit(candidate, launch: snapshot.state == .absent) {
            if untouched { self.finishWizard() } else { self.deferWizard() }
        }
    }

    var wizardCandidate: Configuration {
        wizard.applying(to: config)
    }

    func launchWizard(check: Bool) {
        guard canEdit, !probe.isRunning, wizard.canSubmit(check: check), persistWizard() else { return }
        let candidate = wizardCandidate
        submit(candidate, launch: check, reloadIdentity: reloadWizardIdentity) {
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
            candidate.capture == wizard.capture && candidate.bypass == wizard.bypass &&
            candidate.remoteRoute == wizard.route && candidate.selectedEndpoint == wizard.endpoint &&
            (wizard.proxy.isFixed || candidate.probes.connect == wizard.probes.connect)
    }

    // 检查目标和显示名称不参与启动；监听只证明该线路的运行参数，不能证明检查已通过。
    var wizardListenerIsCurrent: Bool {
        guard snapshot.state == .listening, snapshot.routeID == wizard.route.id,
              config.runtime == wizard.runtime, config.selectedEndpoint?.id == wizard.endpoint.id else { return false }
        return config.operational == wizardCandidate.operational
    }

    var wizardCheckIsCurrent: Bool {
        matchesDraft(config) && wizard.matchesCheck(probe.request, snapshot: snapshot)
    }
}
