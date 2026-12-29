import Foundation
import NetworkExtension
import Testing
@testable import Wataru

extension CaptureBridge {
    /// 仅复用公开测试叶证书的 DER，不需要相应私钥或系统信任设置。
    static func fixture(port: Int = 57002, replacementCertificate: Bool = false, tokenByte: UInt8 = 0xfb) throws -> Self {
        let fixtures = URL(filePath: #filePath).deletingLastPathComponent()
            .appending(path: "../../../../core/test/fixtures").standardizedFileURL
        let file = replacementCertificate ? "tls-expired-server.pem" : "tls-server.pem"
        let pem = try String(contentsOf: fixtures.appending(path: file), encoding: .utf8)
        let der = pem.split(whereSeparator: { $0.isNewline }).filter { !$0.hasPrefix("-----") }.joined(separator: "")
        return Self(bridgePort: port, token: Data(repeating: tokenByte, count: 32).base64EncodedString(),
                    certificate: der)
    }
}

// 偏好、授权、监听检查及三个系统扩展均用本次用例独有的内存替身，不读写真机网络状态。
final class ProxyFixture: ProxyPreferences, @unchecked Sendable {
    private let lock = NSLock()
    private var data: ProxyServices = [
        "wifi": [
            "HTTPEnable": 1, "HTTPProxy": "old.proxy", "HTTPPort": 8080, "HTTPUser": "other",
            "ProxyAutoConfigEnable": 1, "ProxyAutoConfigURLString": "https://proxy.test/config.pac",
            "ExceptionsList": ["intranet.test"], "ExcludeSimpleHostnames": 1,
        ],
        "wired": ["SOCKSEnable": 0, "SOCKSProxy": "saved.test", "ProxyAutoDiscoveryEnable": 1],
        "other": ["HTTPSProxy": "unselected.test"],
    ]
    private var failAfterCommit = false
    private var denyRecovery = false
    private var restores = 0

    var attempts: Int { lock.withLock { restores } }
    var all: ProxyServices { lock.withLock { data } }

    func fail(apply: Bool, restore: Bool) {
        lock.withLock {
            failAfterCommit = apply
            denyRecovery = restore
        }
    }

    func externally(_ edit: (inout ProxyServices) -> Void) { lock.withLock { edit(&data) } }

    func read(_ ids: Set<String>) -> ProxyServices {
        lock.withLock { data.filter { ids.contains($0.key) } }
    }

    func edit(_ ids: Set<String>, operation: ProxyEdit, _ change: (inout ProxyServices) throws -> Void) throws {
        try lock.withLock {
            if operation == .restore {
                restores += 1
                if denyRecovery { throw CaptureFailure("recovery denied") }
            }
            var values = data.filter { ids.contains($0.key) }
            guard operation != .install || ids.count == values.count else { throw CaptureFailure.changed }
            try change(&values)
            data.merge(values) { _, edited in edited }
            if failAfterCommit && operation != .restore { throw CaptureFailure("apply failed") }
        }
    }
}

@MainActor
final class ExtensionFixture: ExtensionManaging {
    var activations = 0
    var provisioned = true
    var competingExtension = false
    var sessions: [(mode: CaptureMode, dns: Bool, port: Int)] = []
    var stopped: [String] = []
    var beforeActivation: (() -> Void)?
    var duringStart: (() -> Void)?
    var beforeStop: (() async throws -> Void)?
    var fail = false
    var current = ExtensionStatus(phase: .connecting, dnsEnabled: false)
    private var activeBridge: CaptureBridge?

    func preflight() throws {
        if !provisioned { throw CaptureFailure("extension unavailable") }
    }
    func checkResume(_ profile: CaptureProfile) async throws {
        if competingExtension { throw CaptureFailure.changed }
    }
    func activate() async throws {
        activations += 1
        beforeActivation?()
    }
    func start(_ lease: CaptureLease, bridge: CaptureBridge) async throws {
        sessions.append((lease.profile.mode, lease.profile.dnsProxy, bridge.bridgePort))
        duringStart?()
        if fail { throw CaptureFailure("extension failed") }
        activeBridge = bridge
    }
    func status(_ lease: CaptureLease, matching bridge: CaptureBridge) async throws -> ExtensionStatus {
        var result = current
        result.matchesBridge = activeBridge == bridge
        return result
    }
    func stop(_ lease: CaptureLease) async throws {
        try await beforeStop?()
        stopped.append(lease.owner)
        activeBridge = nil
    }
}

@MainActor
struct CaptureTests {
    private let system = CaptureProfile(mode: .system, serviceIDs: ["wifi", "wired"])
    private let running = ServiceSnapshot(state: .listening, supervisorID: "sup", runID: "first",
                                          routeID: "route", configRevision: "rev", boundAddress: "127.0.0.1",
                                          boundPort: 57001)

    private func bridgedSnapshot() throws -> ServiceSnapshot {
        var snapshot = running
        snapshot.bridge = try CaptureBridge.fixture()
        return snapshot
    }

    private func isolated(_ test: (URL, ProxyFixture, ExtensionFixture) async throws -> Void) async throws {
        let directory = FileManager.default.temporaryDirectory.appending(path: "capture-\(UUID())")
        try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: false)
        defer { try? FileManager.default.removeItem(at: directory) }
        try await test(directory, ProxyFixture(), ExtensionFixture())
    }

    private func controller(_ directory: URL, _ proxy: ProxyFixture, _ ext: ExtensionFixture,
                            verify: @escaping @Sendable (ProxyListener) throws -> Void = { _ in }) -> CaptureController {
        CaptureController(directory: directory, system: SystemProxyDriver(preferences: proxy, verify: verify), extensions: ext)
    }

    enum Replacement: CaseIterable { case success, recoveryDenied, stopFailed }

    @Test(arguments: Replacement.allCases)
    func appCommitsBeforeCaptureAndRestoresBeforeReplacingTheService(_ outcome: Replacement) async throws {
        try await isolated { directory, proxy, ext in
            let original = proxy.all
            let store = ConfigStore(directory: directory)
            let endpoint = Endpoint(name: "测试出口", serverName: "exit.test", tokenFile: "/fixture/one")
            var config = Configuration(proxy: ProxyConfig(listenPort: "0"), capture: system)
            config.upsert(endpoint)
            config.upsert(Route(name: "通用 TCP", endpointID: endpoint.id, dialPort: "57725"))
            _ = try store.save(ConfigRecord(current: config))
            let control = SimulatedControl()
            let capture = controller(directory, proxy, ext) { listener in
                let accepted = try store.load()
                #expect(accepted.pending == nil)
                #expect(accepted.configRevision != nil)
                #expect(accepted.current.capture.mode == .system)
                #expect(listener.port > 0)
            }
            let model = AppModel(store: store, control: control, capture: capture)
            defer {
                model.toastTimer?.cancel()
                model.draftSave?.cancel()
                model.probe.cancel()
                model.confirmation = nil
            }
            let ledger = CaptureLedger(directory: directory)
            control.onStart = {
                let pending = try store.load()
                #expect(pending.pending?.phase == .starting)
                #expect((proxy.all as NSDictionary).isEqual(original))
            }
            control.onStop = {
                let lease = try ledger.load()
                #expect(lease == nil)
                #expect((proxy.all as NSDictionary).isEqual(original))
            }
            await model.bootstrap()
            model.start()
            await model.operation?.value
            await capture.finishReconciliation()
            let first = try #require(model.snapshot.instance)
            #expect(capture.issue == nil)
            #expect(control.calls.first { $0.action == .start }?.config?.configuration.capture.mode == .system)
            #expect(proxy.all["wifi"]?["HTTPPort"] as? Int == 49178)

            var quit = false
            model.quitApplication = { quit = true }
            model.requestQuit(keepRunning: true)
            #expect(quit)
            #expect(!control.actions.contains(.stop))
            #expect(proxy.attempts == 0)

            var candidate = model.config
            candidate.proxy.listenPort = "59011"
            model.apply(candidate)
            await model.operation?.value
            #expect(proxy.attempts == 0)
            control.failStop = outcome == .stopFailed
            proxy.fail(apply: false, restore: outcome == .recoveryDenied)
            try await LifecycleTests().confirm(model)
            await capture.finishReconciliation()
            let updated = try store.load()
            switch outcome {
            case .success:
                #expect(updated.pending == nil)
                #expect(updated.current == candidate)
                #expect(model.snapshot.instance?.supervisorID != first.supervisorID)
                #expect(proxy.all["wifi"]?["HTTPPort"] as? Int == 59011)
                #expect(control.actions.filter { $0 == .start }.count == 2)
            case .recoveryDenied, .stopFailed:
                #expect(updated.current == config)
                #expect(updated.pending?.phase == .stopping)
                #expect(model.snapshot.instance == first)
                #expect(control.actions.filter { $0 == .start }.count == 1)
                #expect(control.actions.contains(.stop) == (outcome == .stopFailed))
                #expect(capture.issue != nil)
                model.abandonChange()
                control.failStop = false
                if outcome == .recoveryDenied {
                    #expect(proxy.all["wifi"]?["HTTPPort"] as? Int == 49178)
                    // 停止被拒绝后，旧监管者若又异常退出，新后台也不能抢走恢复记录。
                    control.current = ServiceSnapshot(state: .absent)
                    await model.syncStatus()
                    model.start()
                    await model.operation?.value
                    #expect(control.actions.filter { $0 == .start }.count == 1)
                    let blocked = try store.load()
                    #expect(blocked.pending == nil)
                    proxy.fail(apply: false, restore: false)
                    try await capture.stop()
                    #expect((proxy.all as NSDictionary).isEqual(original))
                    return
                }
            }
            model.requestStop()
            try await LifecycleTests().confirm(model)
            #expect(control.current.state == .absent)
            #expect((proxy.all as NSDictionary).isEqual(original))
        }
    }

    @Test func noImplicitTakeoverAndNoFixedMappingOrOfflineActivation() async throws {
        try await isolated { directory, proxy, ext in
            let original = proxy.all
            let capture = controller(directory, proxy, ext) { _ in throw CaptureFailure.offline }
            capture.reconcile(system, snapshot: running, fixed: false)
            await capture.finishReconciliation()
            #expect(capture.issue != nil)
            try await capture.start(CaptureProfile(), snapshot: running, fixed: true)
            #expect(capture.statusText == "固定 TCP")
            for mode in [CaptureMode.system, .transparent, .tun] {
                let profile = CaptureProfile(mode: mode, serviceIDs: ["wifi"])
                await #expect(throws: CaptureFailure.offline) {
                    try await capture.start(profile, snapshot: running, fixed: true)
                }
                await #expect(throws: CaptureFailure.offline) {
                    try await capture.start(profile, snapshot: ServiceSnapshot(state: .backoff), fixed: false)
                }
            }
            await #expect(throws: CaptureFailure.offline) {
                try await capture.start(system, snapshot: running, fixed: false)
            }
            #expect(ext.activations == 0)
            #expect((proxy.all as NSDictionary).isEqual(original))
            let record = try CaptureLedger(directory: directory).load()
            #expect(record == nil)
        }
    }

    @Test(arguments: [CaptureMode.transparent, .tun], [false, true])
    func missingExtensionCapabilityNeverReplacesRunningProxy(_ mode: CaptureMode, duringConfirmation: Bool) async throws {
        try await isolated { directory, proxy, ext in
            let store = ConfigStore(directory: directory)
            let endpoint = Endpoint(name: "测试出口", serverName: "exit.test", tokenFile: "/fixture/one")
            var config = Configuration(capture: system)
            config.upsert(endpoint)
            config.upsert(Route(name: "通用 TCP", endpointID: endpoint.id, dialHost: "192.0.2.1", dialPort: "57725"))
            _ = try store.save(ConfigRecord(current: config))
            let control = SimulatedControl()
            let capture = controller(directory, proxy, ext)
            let model = AppModel(store: store, control: control, capture: capture)
            await model.bootstrap()
            model.start()
            await model.operation?.value
            await capture.finishReconciliation()
            let owner = try #require(model.snapshot.instance)
            let previous = try store.load()
            let installed = proxy.all
            var candidate = model.config
            candidate.capture.mode = mode
            ext.provisioned = duringConfirmation
            model.apply(candidate)
            await model.operation?.value
            if duringConfirmation {
                #expect(model.confirmation?.detail.contains("192.0.2.1:57725") == true)
                try await LifecycleTests().confirm(model)
                #expect(model.confirmation?.action == "保存并重启")
                ext.provisioned = false
                try await LifecycleTests().confirm(model)
            }
            await capture.finishReconciliation()
            let saved = try store.load()
            #expect(saved == previous)
            #expect(model.confirmation == nil)
            #expect(model.issue?.contains("extension unavailable") == true)
            #expect(model.snapshot.instance == owner)
            #expect((proxy.all as NSDictionary).isEqual(installed))
            #expect(!control.actions.contains(.stop))
            #expect(control.actions.filter { $0 == .start }.count == 1)
            #expect(ext.activations == 0)
            #expect(proxy.attempts == 0)
            model.requestStop()
            try await LifecycleTests().confirm(model)
        }
    }

    @Test(arguments: [CaptureMode.transparent, .tun])
    func automaticStartNeedsDirectConfirmationBeforeLaunchAndCannotUseAStalePrompt(_ mode: CaptureMode) async throws {
        try await isolated { directory, proxy, ext in
            let store = ConfigStore(directory: directory)
            let json = RouteJSON.config(selected: "u", port: "54001")
            var config = try JSONDecoder().decode(Configuration.self, from: Data(json.utf8))
            config.capture.mode = mode
            // 地址式 TUN 只能用 IP 规则；域名锁线由原生预检用例验证拒绝路径。
            if mode == .tun { config.policy = .init(mode: .proxy) }
            config.preferences.startOnOpen = true
            let original = try store.save(ConfigRecord(current: config))
            let control = SimulatedControl()
            control.onStart = { [weak control] in control?.current.bridge = try CaptureBridge.fixture() }
            let capture = controller(directory, proxy, ext)
            let model = AppModel(store: store, control: control, capture: capture)
            await model.bootstrap()
            await model.operation?.value
            #expect(model.confirmation?.detail.contains("192.0.2.12:40512") == true)
            #expect(control.actions == [.snapshot, .preflight] && ext.activations == 0)
            model.confirmation = nil
            #expect(try store.load() == original)

            model.start()
            await model.operation?.value
            model.ingest(ServiceSnapshot(state: .unknown))
            try await LifecycleTests().confirm(model)
            #expect(control.actions == [.snapshot, .preflight, .preflight] && ext.activations == 0)
            #expect(try store.load() == original)
            model.ingest(ServiceSnapshot(state: .absent))
            model.start()
            await model.operation?.value
            try await LifecycleTests().confirm(model)
            await capture.finishReconciliation()
            #expect(control.actions == [.snapshot, .preflight, .preflight, .preflight, .preflight,
                                        .start, .snapshot, .snapshot, .snapshot])
            #expect(ext.sessions.map(\.mode) == [mode])
            #expect(model.config == config && model.record.pending == nil)
            let live = try #require(model.snapshot.instance)
            #expect(try capture.activeLease()?.belongs(to: live) == true)

            var changed = config
            changed.routes[0].dialPort = "40519"
            model.apply(changed)
            await model.operation?.value
            #expect(model.confirmation?.detail.contains("192.0.2.12:40519") == true)
            model.confirmation = nil
            #expect(model.snapshot.instance == live && model.config == config && ext.stopped.isEmpty)
            model.requestStop()
            try await LifecycleTests().confirm(model)
            #expect(try capture.activeLease() == nil)
        }
    }

    @Test func correctingAnOpaqueTCPAddressDoesNotLeaveTheWizardBlocked() async throws {
        try await isolated { directory, proxy, ext in
            let store = ConfigStore(directory: directory)
            let control = SimulatedControl()
            let model = AppModel(store: store, control: control, capture: controller(directory, proxy, ext))
            defer { model.draftSave?.cancel(); model.confirmation = nil }
            await model.bootstrap()
            let exit = Endpoint(name: "测试", serverName: "exit.test", tokenFile: "/fixture/test")
            let mapping = Route(name: "线路", endpointID: exit.id, dialPort: "57725")
            model.wizard = WizardDraft(step: 3, endpoint: exit, route: mapping,
                                       probes: .init(connect: .init(url: "https://probe.test/")),
                                       capture: .init(mode: .transparent))
            model.launchWizard(check: true)
            await model.operation?.value
            #expect(model.issue?.contains(mapping.address) == true)
            #expect(model.confirmation == nil && model.record.pending == nil)
            #expect(control.actions == [.snapshot, .preflight] && ext.activations == 0)
            model.wizard.route.dialHost = "direct.example.test"
            model.draftChanged(to: model.wizardCandidate)
            #expect(model.formErrors.isEmpty && model.wizard.canSubmit(check: true))
            model.launchWizard(check: true)
            await model.operation?.value
            #expect(model.confirmation?.detail.contains("direct.example.test:57725") == true)
            #expect(control.actions == [.snapshot, .preflight, .preflight] && ext.activations == 0)
        }
    }

    @Test(arguments: ["activate", "start", "resume", "rebind"])
    func extensionActivationRechecksUpstreamsAcrossAsyncBoundaries(_ boundary: String) async throws {
        try await isolated { directory, proxy, ext in
            let capture = controller(directory, proxy, ext)
            let profile = CaptureProfile(mode: .transparent)
            let active = try bridgedSnapshot()
            var valid = true
            capture.validateUpstreams = { _, _ in if !valid { throw CaptureFailure("入口已变化") } }
            if boundary == "resume" || boundary == "rebind" {
                try await capture.start(profile, snapshot: active, fixed: false)
                let original = try #require(try capture.activeLease())
                if boundary == "resume" {
                    try await capture.stop(expected: active.instance, owner: original.owner)
                    ext.beforeActivation = { valid = false }
                    await #expect(throws: CaptureFailure("入口已变化")) {
                        try await capture.resume(original, snapshot: active)
                    }
                } else {
                    ext.beforeStop = { valid = false }
                    var replacement = active
                    replacement.runID = "next"
                    replacement.bridge = try CaptureBridge.fixture(port: 57009)
                    capture.reconcile(profile, snapshot: replacement, fixed: false)
                    await capture.finishReconciliation()
                }
                #expect(ext.stopped == [original.owner])
                #expect(ext.sessions.count == 1)
            } else {
                if boundary == "activate" { ext.beforeActivation = { valid = false } }
                else { ext.duringStart = { valid = false } }
                await #expect(throws: CaptureFailure("入口已变化")) {
                    try await capture.start(profile, snapshot: active, fixed: false)
                }
                #expect(ext.sessions.count == (boundary == "start" ? 1 : 0))
                #expect(ext.stopped.count == ext.sessions.count)
            }
            #expect(capture.issue == "入口已变化")
            #expect(try capture.activeLease() == nil)
        }
    }

    @Test(arguments: [ServiceState.unknown, .absent, .listening])
    func delayedActivationCannotAttachToALostOrReplacedListener(_ state: ServiceState) async throws {
        try await isolated { directory, proxy, ext in
            let store = ConfigStore(directory: directory)
            let route = Route(id: "route", name: "隧道", endpointID: "exit", transport: .cloudflare,
                              hostname: "edge.test")
            let endpoint = Endpoint(id: "exit", name: "出口", serverName: "exit.test", tokenFile: "/fixture/test")
            let config = Configuration(endpoints: [endpoint], routes: [route], selectedRouteID: route.id,
                                       capture: .init(mode: .transparent))
            _ = try store.save(ConfigRecord(current: config, configRevision: "rev"))
            let capture = controller(directory, proxy, ext)
            let control = SimulatedControl()
            let model = AppModel(store: store, control: control, capture: capture)
            let active = try bridgedSnapshot()
            control.current = active
            model.ingest(active)
            // 重试开始前发出的轮询可能在系统授权等待期间返回。
            ext.beforeActivation = {
                var latest = state == .listening ? active : ServiceSnapshot(state: state)
                if state == .listening { latest.runID = "another" }
                model.ingest(latest)
            }
            defer { ext.beforeActivation = nil }
            await #expect(throws: CaptureFailure.conflict) {
                try await capture.start(config.capture, snapshot: active, fixed: false)
            }
            #expect(ext.activations == 1 && ext.sessions.isEmpty)
            #expect(try capture.activeLease() == nil)
        }
    }

    @Test(arguments: ["absent", "replacement", "listener", "bridge"], [false, true])
    func activationChecksTheActualBackendEvenWhenPollingIsPaused(_ change: String, duringStart: Bool) async throws {
        try await isolated { directory, proxy, ext in
            let store = ConfigStore(directory: directory)
            let route = Route(id: "route", name: "隧道", endpointID: "exit", transport: .cloudflare,
                              hostname: "edge.test")
            let endpoint = Endpoint(id: "exit", name: "出口", serverName: "exit.test", tokenFile: "/fixture/test")
            let config = Configuration(endpoints: [endpoint], routes: [route], selectedRouteID: route.id,
                                       capture: .init(mode: .transparent))
            _ = try store.save(ConfigRecord(current: config, configRevision: "rev"))
            let capture = controller(directory, proxy, ext)
            let control = SimulatedControl()
            let model = AppModel(store: store, control: control, capture: capture)
            let active = try bridgedSnapshot()
            control.current = active
            model.ingest(active)
            let replacement = try CaptureBridge.fixture(tokenByte: 0x7d)
            let mutate = {
                if change == "absent" { control.current = ServiceSnapshot(state: .absent) }
                else if change == "replacement" { control.current.runID = "another" }
                else if change == "listener" { control.current.boundPort = 57003 }
                else { control.current.bridge = replacement }
            }
            if duringStart { ext.duringStart = mutate } else { ext.beforeActivation = mutate }
            await #expect(throws: CaptureFailure.conflict) {
                try await capture.start(config.capture, snapshot: active, fixed: false)
            }
            #expect(model.snapshot.instance == active.instance && model.snapshot.bridge == active.bridge)
            #expect(ext.activations == 1 && ext.sessions.count == (duringStart ? 1 : 0))
            #expect(ext.stopped.count == ext.sessions.count)
            #expect(try capture.activeLease() == nil)
        }
    }

    @Test(arguments: [CaptureMode.tun, .transparent], [true, false])
    func onlyPacketTunnelEnforcesTheIncludedAndExcludedRoutes(_ mode: CaptureMode, dnsProxy: Bool) throws {
        // 只构造未附着到任何 manager 的协议对象。不安装扩展，不读取或写入系统配置。
        let manager = CaptureExtensions()
        let instance = try #require(running.instance)
        let bridge = try CaptureBridge.fixture()
        let lease = try CaptureLease(CaptureProfile(mode: mode, dnsProxy: dnsProxy), instance: instance)
        let provider = manager.providerProtocol(lease, bridge: bridge)
        #expect(!provider.includeAllNetworks)
        #expect(provider.enforceRoutes == (mode == .tun))
        func checkConfiguration(_ values: [String: Any]?) {
            let owner = values?["owner"] as? String
            let port = values?["bridgePort"] as? Int
            let credentialsMatch = values?["token"] as? String == bridge.token &&
                values?["certificate"] as? String == bridge.certificate
            #expect(owner == lease.owner)
            #expect(port == bridge.bridgePort)
            #expect(credentialsMatch)
        }
        checkConfiguration(provider.providerConfiguration)
        let dns = manager.dnsProtocol(lease, bridge: bridge)
        if dnsProxy {
            let configured = try #require(dns)
            #expect(configured.providerBundleIdentifier == provider.providerBundleIdentifier)
            checkConfiguration(configured.providerConfiguration)
        } else {
            #expect(dns == nil)
        }
    }

    @Test func bridgeRequiresCurrentCertificateAndStandardBase64Secret() throws {
        let current = try CaptureBridge.fixture()
        var wire: [String: Any] = ["bridgePort": current.bridgePort, "token": current.token]
        let missingCertificate = try JSONSerialization.data(withJSONObject: wire)
        #expect(throws: DecodingError.self) {
            _ = try JSONDecoder().decode(CaptureBridge.self, from: missingCertificate)
        }
        let acceptsIncomplete = current.matches(wire)
        #expect(!acceptsIncomplete)
        wire["certificate"] = current.certificate
        let encoded = try JSONSerialization.data(withJSONObject: wire)
        let decoded = try JSONDecoder().decode(CaptureBridge.self, from: encoded)
        let validated = decoded.isValid && decoded.matches(wire)
        #expect(validated)
        let second = try CaptureBridge.fixture(replacementCertificate: true)
        let staleCertificate = second.matches(wire)
        #expect(!staleCertificate)
        wire["token"] = Data(repeating: 0x31, count: 32).base64EncodedString()
        let staleToken = decoded.matches(wire)
        #expect(!staleToken)
    }

    @Test func invalidBridgeCannotReplaceLiveCaptureOrExposeItsSecrets() async throws {
        try await isolated { directory, proxy, ext in
            let capture = controller(directory, proxy, ext)
            let profile = CaptureProfile(mode: .tun)
            var live = try bridgedSnapshot()
            let valid = try #require(live.bridge)
            try await capture.start(profile, snapshot: live, fixed: false)
            let original = try #require(try capture.activeLease())
            let urlToken = valid.token.replacingOccurrences(of: "+", with: "-").replacingOccurrences(of: "/", with: "_")
            for (token, pin) in [
                (urlToken, valid.certificate),
                (Data(repeating: 0x31, count: 31).base64EncodedString(), valid.certificate),
                (Data(repeating: 0x31, count: 33).base64EncodedString(), valid.certificate),
                (valid.token, ""),
                (valid.token, "not-base64"),
                (valid.token, Data("not a certificate".utf8).base64EncodedString()),
            ] {
                live.bridge = CaptureBridge(bridgePort: valid.bridgePort, token: token, certificate: pin)
                await #expect(throws: CaptureFailure.self) { try await capture.start(profile, snapshot: live, fixed: false) }
                let issue = try #require(capture.issue)
                let disclosed = issue.contains(token) || (!pin.isEmpty && issue.contains(pin))
                #expect(!disclosed)
            }
            let retained = try #require(try capture.activeLease())
            #expect(retained.owner == original.owner && !retained.restoring)
            #expect(ext.activations == 1 && ext.stopped.isEmpty)
            try await capture.stop(expected: live.instance)
        }
    }

    @Test func onlyANewWorkerCanReplaceThePinOnAnOtherwiseIdenticalChannel() async throws {
        try await isolated { directory, proxy, ext in
            let capture = controller(directory, proxy, ext)
            let profile = CaptureProfile(mode: .tun, dnsProxy: true)
            var live = try bridgedSnapshot()
            ext.current = ExtensionStatus(phase: .connected, dnsEnabled: true)
            try await capture.start(profile, snapshot: live, fixed: false)
            live.bridge = try CaptureBridge.fixture(replacementCertificate: true)
            capture.reconcile(profile, snapshot: live, fixed: false)
            await capture.finishReconciliation()
            #expect(capture.issue != nil && !capture.statusText.contains("已连接"))
            #expect(ext.sessions.count == 1 && ext.stopped.isEmpty)
            live.runID = "restarted"
            capture.reconcile(profile, snapshot: live, fixed: false)
            await capture.finishReconciliation()
            #expect(ext.sessions.map(\.port) == [57002, 57002] && ext.stopped.count == 1)
            #expect(capture.issue == nil && capture.statusText.contains("已连接"))
            try await capture.stop(expected: live.instance)
        }
    }

    @Test func restoresOnlyOwnedGroupsAcrossServicesAndPreservesExceptions() async throws {
        try await isolated { directory, proxy, ext in
            let original = proxy.all
            let capture = controller(directory, proxy, ext)
            try await capture.start(system, snapshot: running, fixed: false)
            for service in ["wifi", "wired"] {
                let values = try #require(proxy.all[service])
                for kind in ["HTTP", "HTTPS", "SOCKS"] {
                    #expect(values[kind + "Enable"] as? Int == 1)
                    #expect(values[kind + "Proxy"] as? String == "127.0.0.1")
                    #expect(values[kind + "Port"] as? Int == 57001)
                }
            }
            #expect(proxy.all["wifi"]?["ProxyAutoConfigEnable"] as? Int == 0)
            #expect(proxy.all["wired"]?["ProxyAutoDiscoveryEnable"] as? Int == 0)
            #expect(proxy.all["wifi"]?["ExceptionsList"] as? [String] == ["intranet.test"])
            #expect(proxy.all["wifi"]?["HTTPUser"] as? String == "other")
            #expect((proxy.all["other"] as? NSDictionary)?.isEqual(original["other"]) == true)
            proxy.externally {
                $0["wifi"]?["HTTPSPort"] = 3128
                $0["wifi"]?["ExceptionsList"] = ["new.test"]
                $0["wifi"]?["ProxyAutoConfigURLString"] = "https://new.test/changed.pac"
                $0["wired"]?["SOCKSProxy"] = "elsewhere.test"
                $0["wired"]?["ProxyAutoDiscoveryEnable"] = nil
            }
            capture.reconcile(system, snapshot: running, fixed: false)
            await capture.finishReconciliation()
            #expect(capture.issue == CaptureFailure.changed.message)
            try await capture.stop(expected: running.instance)
            var wanted = original
            wanted["wifi"]?["HTTPSProxy"] = "127.0.0.1"
            wanted["wifi"]?["HTTPSPort"] = 3128
            wanted["wifi"]?["HTTPSEnable"] = 1
            wanted["wifi"]?["ExceptionsList"] = ["new.test"]
            wanted["wifi"]?["ProxyAutoConfigURLString"] = "https://new.test/changed.pac"
            wanted["wifi"]?["ProxyAutoConfigEnable"] = 0
            wanted["wired"]?["SOCKSProxy"] = "elsewhere.test"
            wanted["wired"]?["SOCKSPort"] = 57001
            wanted["wired"]?["SOCKSEnable"] = 1
            wanted["wired"]?["ProxyAutoDiscoveryEnable"] = nil
            #expect((proxy.all as NSDictionary).isEqual(wanted))
            let record = try CaptureLedger(directory: directory).load()
            #expect(record == nil)
        }
    }

    @Test func reconnectingToSameSupervisorUsesActualNewListenerAndSurvivesUIExit() async throws {
        try await isolated { directory, proxy, ext in
            let original = proxy.all
            try await controller(directory, proxy, ext).start(system, snapshot: running, fixed: false)
            let relaunched = controller(directory, proxy, ext)
            for state in [ServiceState.loading, .unknown, .backoff, .starting] {
                relaunched.reconcile(system, snapshot: ServiceSnapshot(state: state), fixed: false)
                await relaunched.finishReconciliation()
                #expect(proxy.all["wifi"]?["HTTPPort"] as? Int == 57001)
            }
            var next = running
            next.supervisorID = "unrelated"
            await #expect(throws: CaptureFailure.conflict) { try await relaunched.stop(expected: next.instance) }
            #expect(proxy.attempts == 0)
            next.supervisorID = running.supervisorID
            next.runID = "second"
            next.boundAddress = "::"
            next.boundPort = 57999
            relaunched.reconcile(system, snapshot: next, fixed: false)
            #expect(relaunched.busy)
            await relaunched.finishReconciliation()
            #expect(!relaunched.busy)
            #expect(proxy.all["wifi"]?["HTTPProxy"] as? String == "::1")
            #expect(proxy.all["wired"]?["SOCKSPort"] as? Int == 57999)
            #expect(relaunched.issue == nil)
            relaunched.reconcile(system, snapshot: ServiceSnapshot(state: .absent), fixed: false)
            #expect(relaunched.busy)
            await relaunched.finishReconciliation()
            #expect(!relaunched.busy)
            #expect((proxy.all as NSDictionary).isEqual(original))
            #expect(proxy.attempts == 1)
        }
    }

    @Test func staleRecoveryConfirmationCannotReleaseAReplacementOrDisappearedLease() async throws {
        try await isolated { directory, proxy, ext in
            let capture = controller(directory, proxy, ext)
            try await capture.start(system, snapshot: running, fixed: false)
            let original = try #require(try capture.activeLease())
            try await capture.stop(expected: running.instance, owner: original.owner)
            await #expect(throws: CaptureFailure.conflict) { try await capture.stop(owner: original.owner) }
            try await capture.start(system, snapshot: running, fixed: false)
            let replacement = try #require(try capture.activeLease())
            #expect(replacement.owner != original.owner)
            await #expect(throws: CaptureFailure.conflict) {
                try await capture.stop(expected: running.instance, owner: original.owner)
            }
            #expect(proxy.attempts == 1)
            #expect(proxy.all["wifi"]?["HTTPPort"] as? Int == 57001)
            try await capture.stop(owner: replacement.owner)
            #expect(proxy.attempts == 2)
        }
    }

    @Test func resumeRequiresUnchangedProxyAndSameSupervisorWithoutAReplacementLease() async throws {
        try await isolated { directory, proxy, ext in
            let capture = controller(directory, proxy, ext)
            let original = proxy.all
            try await capture.start(system, snapshot: running, fixed: false)
            let previous = try #require(try capture.activeLease())
            try await capture.stop(expected: running.instance, owner: previous.owner)
            #expect((proxy.all as NSDictionary).isEqual(original))
            var other = running
            other.supervisorID = "replacement"
            await #expect(throws: CaptureFailure.conflict) { try await capture.resume(previous, snapshot: other) }
            #expect((proxy.all as NSDictionary).isEqual(original))
            try await capture.resume(previous, snapshot: running)
            let current = try #require(try capture.activeLease())
            #expect(current.owner != previous.owner)
            await #expect(throws: CaptureFailure.conflict) { try await capture.resume(previous, snapshot: running) }
            #expect(proxy.attempts == 1)
            try await capture.stop(expected: running.instance, owner: current.owner)
            proxy.externally { $0["wifi"]?["ExceptionsList"] = ["auth.test"] }
            let edited = proxy.all
            await #expect(throws: CaptureFailure.changed) { try await capture.resume(current, snapshot: running) }
            #expect((proxy.all as NSDictionary).isEqual(edited))
            let pending = try capture.activeLease()
            #expect(pending == nil)
        }
    }

    @Test(arguments: [CaptureMode.tun, .transparent], [true, false])
    func resumeCannotReplaceAnEnabledExtension(_ mode: CaptureMode, dnsProxy: Bool) async throws {
        try await isolated { directory, proxy, ext in
            let capture = controller(directory, proxy, ext)
            let profile = CaptureProfile(mode: mode, dnsProxy: dnsProxy)
            let active = try bridgedSnapshot()
            try await capture.start(profile, snapshot: active, fixed: false)
            let previous = try #require(try capture.activeLease())
            try await capture.stop(expected: active.instance, owner: previous.owner)
            ext.competingExtension = true
            await #expect(throws: CaptureFailure.changed) { try await capture.resume(previous, snapshot: active) }
            #expect(ext.stopped == [previous.owner])
            #expect(ext.sessions.count == 1)
            let pending = try capture.activeLease()
            #expect(pending == nil)
            ext.competingExtension = false
            try await capture.resume(previous, snapshot: active)
            #expect(ext.sessions.count == 2)
            #expect(ext.sessions.allSatisfy { $0.dns == dnsProxy && $0.mode == mode })
            try await capture.stop()
        }
    }

    @Test func failedApplyAndDeniedRollbackRemainRecoverableWithoutAnAuthorizationLoop() async throws {
        try await isolated { directory, proxy, ext in
            let original = proxy.all
            let capture = controller(directory, proxy, ext)
            proxy.fail(apply: true, restore: true)
            await #expect(throws: CaptureFailure("recovery denied")) {
                try await capture.start(system, snapshot: running, fixed: false)
            }
            let pending = try CaptureLedger(directory: directory).load()
            #expect(pending?.restoring == true)
            await #expect(throws: CaptureFailure.self) { try await capture.prepareToLaunch() }
            for _ in 0..<3 {
                capture.reconcile(system, snapshot: ServiceSnapshot(state: .absent), fixed: false)
                await capture.finishReconciliation()
            }
            #expect(proxy.attempts == 1)
            proxy.fail(apply: false, restore: false)
            let newSession = controller(directory, proxy, ext)
            newSession.reconcile(system, snapshot: ServiceSnapshot(state: .absent), fixed: false)
            try await newSession.prepareToLaunch()
            #expect((proxy.all as NSDictionary).isEqual(original))
            let record = try CaptureLedger(directory: directory).load()
            #expect(record == nil)
        }
    }

    @Test func restartCannotTakeBackAnExternallyEditedService() async throws {
        try await isolated { directory, proxy, ext in
            let capture = controller(directory, proxy, ext)
            try await capture.start(system, snapshot: running, fixed: false)
            proxy.externally {
                $0["wifi"]?["HTTPPort"] = 54321
                $0["wifi"]?["HTTPProxy"] = "another.test"
            }
            var edited = proxy.all
            for name in ["HTTPS", "SOCKS"] { edited["wifi"]?[name + "Port"] = 59000 }
            for name in ["HTTP", "HTTPS", "SOCKS"] { edited["wired"]?[name + "Port"] = 59000 }
            var next = running
            next.runID = "restarted"
            next.boundPort = 59000
            capture.reconcile(system, snapshot: next, fixed: false)
            await capture.finishReconciliation()
            #expect(capture.issue == CaptureFailure.changed.message)
            #expect((proxy.all as NSDictionary).isEqual(edited))
            #expect(proxy.all["wifi"]?["HTTPPort"] as? Int == 54321)
            #expect(proxy.all["wifi"]?["HTTPProxy"] as? String == "another.test")
            #expect(proxy.all["wifi"]?["HTTPSPort"] as? Int == 59000)
            #expect(proxy.all["wired"]?["SOCKSPort"] as? Int == 59000)
            try await capture.stop(expected: next.instance)
            #expect(proxy.all["wifi"]?["HTTPPort"] as? Int == 54321)
            #expect(proxy.all["wifi"]?["HTTPProxy"] as? String == "another.test")
            #expect(proxy.all["wired"]?["SOCKSProxy"] as? String == "saved.test")
        }
    }

    @Test func lostServiceAndReusedPortCannotGrantBackOwnership() async throws {
        try await isolated { directory, proxy, ext in
            let capture = controller(directory, proxy, ext)
            try await capture.start(system, snapshot: running, fixed: false)
            proxy.externally {
                $0["wifi"]?["HTTPPort"] = 59000
                $0["wifi"]?["ProxyAutoConfigEnable"] = 1
                $0["wired"] = nil
            }
            var next = running
            for port in [59000, 59001] {
                next.runID = "worker-\(port)"
                next.boundPort = port
                capture.reconcile(system, snapshot: next, fixed: false)
                await capture.finishReconciliation()
                #expect(capture.issue == CaptureFailure.changed.message)
                #expect(proxy.all["wifi"]?["HTTPPort"] as? Int == 59000)
                #expect(proxy.all["wifi"]?["ProxyAutoConfigEnable"] as? Int == 1)
                #expect(proxy.all["wifi"]?["SOCKSPort"] as? Int == port)
                #expect(proxy.all["wired"] == nil)
            }
            try await capture.stop(expected: next.instance)
            #expect(proxy.all["wifi"]?["HTTPPort"] as? Int == 59000)
            #expect(proxy.all["wifi"]?["SOCKSPort"] == nil)
            #expect(proxy.all["wired"] == nil)
        }
    }

    @Test func failedDynamicRebindRestoresBothPossibleSidesOfACommit() async throws {
        try await isolated { directory, proxy, ext in
            let original = proxy.all
            let capture = controller(directory, proxy, ext)
            try await capture.start(system, snapshot: running, fixed: false)
            let before = proxy.all
            proxy.fail(apply: true, restore: false)
            var next = running
            next.runID = "replacement"
            next.boundPort = 59000
            capture.reconcile(system, snapshot: next, fixed: false)
            await capture.finishReconciliation()
            #expect(capture.issue == "apply failed")
            let pending = try #require(try CaptureLedger(directory: directory).load()?.proxies)
            var first = before
            try pending.restore(in: &first)
            #expect((first as NSDictionary).isEqual(original))
            #expect(proxy.all["wifi"]?["HTTPPort"] as? Int == 59000)
            let relaunched = controller(directory, proxy, ext)
            relaunched.reconcile(system, snapshot: ServiceSnapshot(state: .absent), fixed: false)
            try await relaunched.prepareToLaunch()
            #expect((proxy.all as NSDictionary).isEqual(original))
        }
    }

    @Test func extensionNeedsCurrentCapabilityAndReportsObservedStateOnly() async throws {
        try await isolated { directory, proxy, ext in
            let capture = controller(directory, proxy, ext)
            let profile = CaptureProfile(mode: .transparent, dnsProxy: true)
            await #expect(throws: CaptureFailure.self) { try await capture.start(profile, snapshot: running, fixed: false) }
            #expect(ext.activations == 0)
            var live = try bridgedSnapshot()
            try await capture.start(profile, snapshot: live, fixed: false)
            #expect(capture.statusText == "透明代理 · 连接中 · DNS 未启用")
            #expect(capture.issue != nil)
            #expect(ext.sessions.first?.dns == true)
            let journal = try String(contentsOf: directory.appending(path: "capture.json"), encoding: .utf8)
            let bridge = try #require(live.bridge)
            for value in [journal, String(describing: live), String(reflecting: bridge)] {
                let disclosed = value.contains(bridge.token) || value.contains(bridge.certificate)
                #expect(!disclosed)
            }
            let personalFields = journal.contains("\"certificate\"") || journal.contains("\"token\"")
            #expect(!personalFields)
            ext.current = ExtensionStatus(phase: .connected, dnsEnabled: true)
            capture.reconcile(profile, snapshot: live, fixed: false)
            await capture.finishReconciliation()
            #expect(capture.statusText == "透明代理 · 已连接 · DNS 配置已启用")
            #expect(capture.issue == nil)
            live.runID = "second"
            capture.reconcile(profile, snapshot: live, fixed: false)
            await capture.finishReconciliation()
            #expect(ext.sessions.count == 1)
            #expect(ext.stopped.isEmpty)
            #expect(capture.issue == nil)
            live.runID = "third"
            live.bridge = try CaptureBridge.fixture(port: 59000, tokenByte: 0xfe)
            capture.reconcile(profile, snapshot: live, fixed: false)
            await capture.finishReconciliation()
            #expect(ext.sessions.map(\.port) == [57002, 59000])
            #expect(ext.stopped.count == 1)
            try await capture.stop(expected: live.instance)
            #expect(ext.stopped.count == 2)
            #expect(proxy.attempts == 0)
        }
    }

    @Test func failedTunnelActivationCleansOnlyTheOwnedSession() async throws {
        try await isolated { directory, proxy, ext in
            let capture = controller(directory, proxy, ext)
            ext.fail = true
            let active = try bridgedSnapshot()
            await #expect(throws: CaptureFailure("extension failed")) {
                try await capture.start(CaptureProfile(mode: .tun), snapshot: active, fixed: false)
            }
            #expect(ext.sessions.first?.mode == .tun)
            #expect(ext.sessions.first?.dns == false)
            #expect(ext.stopped.count == 1)
            let record = try CaptureLedger(directory: directory).load()
            #expect(record == nil)
            #expect(CaptureProfile(mode: .tun, dnsProxy: true).validationError == nil)
            #expect(CaptureProfile(mode: .manual, dnsProxy: true).validationError != nil)
            #expect(CaptureProfile(mode: .system, serviceIDs: ["wifi"], dnsProxy: true).validationError != nil)
            #expect(CaptureProfile(mode: .tun, mtu: 1279).validationError != nil)
            #expect(CaptureProfile(mode: .system).validationError != nil)
        }
    }
}
