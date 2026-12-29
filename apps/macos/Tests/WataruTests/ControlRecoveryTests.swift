import Foundation
import SwiftUI
import Testing
@testable import Wataru

@MainActor
@Suite(.timeLimit(.minutes(1)))
struct ControlRecoveryTests {
    private func isolated(
        _ mode: CaptureMode,
        _ body: (AppModel, SimulatedControl, ProxyFixture, ExtensionFixture) async throws -> Void
    ) async throws {
        let directory = FileManager.default.temporaryDirectory.appending(path: UUID().uuidString)
        defer { try? FileManager.default.removeItem(at: directory) }
        let store = ConfigStore(directory: directory)
        let system = ProxyFixture()
        let ext = ExtensionFixture()
        ext.current = ExtensionStatus(phase: .connected, dnsEnabled: mode.usesNetworkExtension)
        let capture = CaptureController(directory: directory,
                                        system: SystemProxyDriver(preferences: system, verify: { _ in }),
                                        extensions: ext)
        let control = SimulatedControl()
        control.onStart = { [weak control] in
            control?.current.bridge = try CaptureBridge.fixture()
        }
        let endpoint = Endpoint(id: "endpoint", name: "出口", serverName: "exit.test", tokenFile: "/fixture/test")
        let route = Route(id: "selected", name: "Cloudflare", endpointID: endpoint.id, transport: .cloudflare,
                          hostname: "edge.example.test")
        let alternative = Route(id: "other", name: "通用 TCP", endpointID: endpoint.id,
                                dialHost: "192.0.2.1", dialPort: "57003")
        var config = Configuration(proxy: .init(listenPort: "0"), endpoints: [endpoint],
                                   routes: [route, alternative], selectedRouteID: route.id)
        config.capture = .init(mode: mode, serviceIDs: mode == .system ? ["wifi"] : [], dnsProxy: mode.usesNetworkExtension)
        if mode == .tun { config.policy.mode = .proxy }
        else { config.policy.rules = [.init(value: route.cloudflareHost, action: .proxy, routeID: route.id)] }
        config.probes.connect.url = "https://probe.test/"
        _ = try store.save(ConfigRecord(current: config))
        let model = AppModel(store: store, control: control, capture: capture)
        defer {
            model.toastTimer?.cancel()
            model.draftSave?.cancel()
            model.confirmation = nil
            model.probe.cancel()
            control.onAccess = nil
            control.onProbe = nil
        }
        await model.bootstrap()
        model.start()
        await model.operation?.value
        if mode.usesNetworkExtension {
            #expect(model.confirmation?.detail.contains(alternative.address) == true)
            try await LifecycleTests().confirm(model)
        }
        await model.capture.finishReconciliation()
        try #require(model.snapshot.state == .listening && model.capture.issue == nil)
        try await body(model, control, system, ext)
    }

    @Test(arguments: [false, true])
    func damagedConfigCanOnlyReleaseTheConfirmedLease(replaced: Bool) async throws {
        try await isolated(.system) { model, _, system, _ in
            let config = model.store.directory.appending(path: "config.json")
            let broken = Data("{".utf8)
            try broken.write(to: config, options: .atomic)
            let offline = SimulatedControl()
            let recovery = AppModel(store: model.store, control: offline, capture: model.capture)
            await recovery.bootstrap()
            #expect(recovery.loadFailed && recovery.snapshot.state == .unknown)
            #expect(!recovery.canEdit && offline.calls.isEmpty && system.attempts == 0)
            let ui = MountedConsole(recovery, content: ConsoleRoot())
            defer { ui.unmount() }
            let recover = try #require(ui.button("仅恢复网络设置…"))
            try #require(recover.accessibilityPerformPress?() == true)
            let prompt = try #require(recovery.confirmation)
            recovery.confirmation = nil
            #expect(system.attempts == 0)
            if replaced {
                try await model.capture.stop()
                try await model.capture.start(model.config.capture, snapshot: model.snapshot, fixed: false)
            } else {
                system.externally { $0["wifi"]?["HTTPSPort"] = 4747 }
            }
            prompt.perform()
            await recovery.operation?.value
            let remaining = try recovery.capture.activeLease()
            #expect(offline.calls.isEmpty && recovery.loadFailed && !recovery.canEdit)
            #expect(system.attempts == 1)
            #expect(try Data(contentsOf: config) == broken)
            if replaced {
                #expect(remaining != nil && recovery.recoveryLease?.owner == remaining?.owner)
                #expect(recovery.issue?.contains("未完成") == true)
                #expect(system.all["wifi"]?["HTTPPort"] as? Int == 49178)
            } else {
                #expect(remaining == nil && recovery.recoveryLease == nil)
                #expect(system.all["wifi"]?["HTTPPort"] as? Int == 8080)
                #expect(system.all["wifi"]?["HTTPSPort"] as? Int == 4747)
            }
        }
    }

    enum Result: CaseIterable { case success, fail, cancel }

    @Test(arguments: [CaptureMode.system, .transparent, .tun], Result.allCases)
    func capturedAccessLoginRestoresAfterEveryOutcome(_ mode: CaptureMode, _ outcome: Result) async throws {
        try await isolated(mode) { model, control, system, ext in
            let selected = try #require(model.config.selectedRoute)
            let saved = model.record
            let lease = try #require(try model.capture.activeLease())
            let (visited, signal) = AsyncStream<Void>.makeStream()
            control.onAccess = {
                let active = try model.capture.activeLease()
                #expect(active == nil && model.accessPhase == .browser)
                #expect(!model.canEdit && model.quitBlocked && model.config.policy == saved.current.policy)
                if mode == .system { #expect(system.all["wifi"]?["HTTPPort"] as? Int == 8080) }
                else { #expect(ext.stopped == [lease.owner]) }
                signal.finish()
                switch outcome {
                case .success: break
                case .fail: throw DesktopError(code: "ERR_CLOUDFLARE_DENIED", message: "access denied")
                case .cancel: try await Task.sleep(for: .seconds(30))
                }
            }
            model.requestAccessLogin(selected)
            let prompt = try #require(model.confirmation)
            #expect(prompt.detail.contains(selected.cloudflareHost) && prompt.detail.contains("其他应用"))
            #expect(system.attempts == 0 && ext.stopped.isEmpty && !control.actions.contains(.cloudflareLogin))
            model.confirmation = nil
            prompt.perform()
            let operation = try #require(model.operation)
            for await _ in visited {}
            if outcome == .cancel {
                let ui = MountedConsole(model, content: ConsoleRoot())
                defer { ui.unmount() }
                let cancel = try #require(ui.button("取消登录"))
                try #require(cancel.accessibilityPerformPress?() == true)
            }
            await operation.value
            await model.capture.finishReconciliation()
            let resumed = try #require(try model.capture.activeLease())
            #expect(lease.owner != resumed.owner && lease.supervisorID == resumed.supervisorID)
            #expect(lease.profile == resumed.profile && model.capture.issue == nil)
            #expect(model.record == saved && model.accessPhase == nil)
            #expect(control.actions.filter { $0 == .cloudflareLogin }.count == 1)
            #expect(control.actions.filter { $0 == .start }.count == 1 && !control.actions.contains(.stop))
            #expect(control.calls.first { $0.action == .cloudflareLogin }?.cloudflare?.hostname == selected.hostname)
            if mode == .system { #expect(system.all["wifi"]?["HTTPPort"] as? Int == 49178) }
            else { #expect(ext.sessions.map(\.mode) == [mode, mode]) }
            if outcome == .fail { #expect(model.issue == "access denied") }
            if outcome == .cancel { #expect(model.toast?.contains("已取消") == true) }
        }
    }

    @Test(arguments: [false, true])
    func cancellingAccessCannotHideAnUnconfirmedCleanup(resumeFails: Bool) async throws {
        try await isolated(.system) { model, control, _, _ in
            let failure = DesktopError(code: "ERR_CLOUDFLARE_CLEANUP", message: "无法确认内置 cloudflared 已全部退出。")
            control.onAccess = {
                model.cancelAccessLogin()
                if resumeFails { control.current.supervisorID = "another" }
                throw failure
            }
            model.requestAccessLogin(try #require(model.config.selectedRoute))
            try await LifecycleTests().confirm(model)
            await model.capture.finishReconciliation()
            #expect(model.issue?.contains(failure.message) == true)
            #expect(model.toast?.contains("已取消") != true)
            #expect((model.issue?.contains("尚未恢复接管") == true) == resumeFails)
            let resumed = try model.capture.activeLease()
            #expect((resumed == nil) == resumeFails)
        }
    }

    @Test func launchWatchdogsAllowSequentialHelperChecksAndSupervisorCleanup() async throws {
        try await LifecycleTests().withFixture { model, _ in
            var config = model.config
            let endpoint = try #require(config.selectedEndpoint)
            let tcp = try #require(config.launchConfig)
            config.upsert(Route(name: "UU", endpointID: endpoint.id, transport: .uu, uu: .init(deviceID: "one")))
            config.upsert(Route(name: "A", endpointID: endpoint.id, transport: .cloudflare, hostname: "a.test"))
            config.upsert(Route(name: "B", endpointID: endpoint.id, transport: .cloudflare, hostname: "b.test"))
            let mixed = try #require(config.launchConfig)
            let baseline = ControlRequest(action: .preflight, config: tcp).watchdogSeconds
            let preflight = ControlRequest(action: .preflight, config: mixed).watchdogSeconds
            let start = ControlRequest(action: .start, config: mixed).watchdogSeconds
            #expect(baseline >= ControlRequest(action: .runtime).watchdogSeconds)
            #expect(preflight >= baseline + 15)
            #expect(start >= preflight + 40)
        }
    }

    @Test func stopWaitsForTheCleanupReplyAfterTheComponentGracePeriod() async throws {
        let files = FileManager.default
        let directory = files.temporaryDirectory.appending(path: UUID().uuidString)
        try files.createDirectory(at: directory, withIntermediateDirectories: false)
        defer { try? files.removeItem(at: directory) }
        let adapter = directory.appending(path: "adapter")
        let script = #"""
        #!/bin/sh
        read -r request
        sleep 15
        echo '{"requestID":"stop","outcome":"unknown","error":{"code":"ERR_CLOUDFLARE_CLEANUP","message":"未确认回收"}}'
        """#
        try #require(files.createFile(atPath: adapter.path, contents: Data(script.utf8),
                                      attributes: [.posixPermissions: 0o700]))
        let control = CoreControl(store: ConfigStore(directory: directory))
        let request = ControlRequest(requestID: "stop", action: .stop)
        do {
            let _: EmptyResponse = try await control.send(request, using: .init(corePath: adapter.path))
            Issue.record("没有收到清理失败的应答")
        } catch let error as DesktopError {
            #expect(error.code == "ERR_CLOUDFLARE_CLEANUP")
        }
    }

    @Test(arguments: [false, true])
    func loginDoesNotTakeOverAReplacementBackgroundOrChangedProxy(newOwner: Bool) async throws {
        try await isolated(.system) { model, control, system, _ in
            control.onAccess = {
                if newOwner { control.current.supervisorID = "another" }
                else { system.externally { $0["wifi"]?["HTTPPort"] = 56900 } }
            }
            model.requestAccessLogin(try #require(model.config.selectedRoute))
            try await LifecycleTests().confirm(model)
            let lease = try model.capture.activeLease()
            #expect(lease == nil && model.issue?.contains("尚未恢复接管") == true)
            #expect(system.all["wifi"]?["HTTPPort"] as? Int == (newOwner ? 8080 : 56900))
            #expect(control.actions.filter { $0 == .cloudflareLogin }.count == 1)
        }
    }

    @Test func reopeningRequiresDirectConfirmationBeforePausingCaptureForAccess() async throws {
        try await isolated(.transparent) { model, control, system, ext in
            let lease = try #require(try model.capture.activeLease())
            let capture = CaptureController(directory: model.store.directory,
                                            system: SystemProxyDriver(preferences: system, verify: { _ in }),
                                            extensions: ext)
            let reopened = AppModel(store: model.store, control: control, capture: capture)
            await reopened.bootstrap()
            #expect(capture.issue == nil && ext.stopped.isEmpty && ext.activations == 1)
            let route = try #require(reopened.config.selectedRoute)
            reopened.requestAccessLogin(route)
            #expect(reopened.confirmation?.detail.contains("192.0.2.1:57003") == true)
            reopened.confirmation = nil
            #expect(ext.stopped.isEmpty && !control.actions.contains(.cloudflareLogin))
            #expect(try capture.activeLease()?.owner == lease.owner)

            control.onAccess = {}
            reopened.requestAccessLogin(route)
            try await LifecycleTests().confirm(reopened)
            #expect(reopened.confirmation?.action == "暂停接管并登录")
            #expect(ext.stopped.isEmpty && !control.actions.contains(.cloudflareLogin))
            try await LifecycleTests().confirm(reopened)
            await capture.finishReconciliation()
            #expect(control.actions.filter { $0 == .cloudflareLogin }.count == 1)
            #expect(ext.stopped == [lease.owner] && ext.activations == 2)
            #expect(try capture.activeLease()?.profile == lease.profile)
        }
    }

    @Test func changedBridgeCannotReinstallAnExtensionWithoutRecheckingDirectTCP() async throws {
        try await isolated(.tun) { model, control, system, ext in
            let lease = try #require(try model.capture.activeLease())
            let capture = CaptureController(directory: model.store.directory,
                                            system: SystemProxyDriver(preferences: system, verify: { _ in }),
                                            extensions: ext)
            let reopened = AppModel(store: model.store, control: control, capture: capture)
            control.current.runID = UUID().uuidString
            control.current.bridge = try CaptureBridge.fixture(port: 57004, tokenByte: 0xfe)
            await reopened.bootstrap()
            #expect(capture.issue?.contains("直连出口") == true)
            #expect(ext.stopped.isEmpty && ext.sessions.count == 1)
            #expect(try capture.activeLease()?.runID == lease.runID)
            reopened.retryCapture()
            #expect(reopened.confirmation?.detail.contains("192.0.2.1:57003") == true)
            #expect(ext.stopped.isEmpty && ext.sessions.count == 1)
            try await LifecycleTests().confirm(reopened)
            let ui = MountedConsole(reopened, content: CaptureStatus())
            defer { ui.unmount() }
            try await ui.waitUntil { !capture.busy && ext.sessions.count == 2 }
            #expect(capture.issue == nil && ext.stopped == [lease.owner])
            #expect(try capture.activeLease()?.runID == control.current.runID)
        }
    }

    @Test func loginRequiresSuccessfulPauseAndAllowsCancellingTheConfirmation() async throws {
        try await isolated(.system) { model, control, system, _ in
            let route = try #require(model.config.selectedRoute)
            model.requestAccessLogin(route)
            model.confirmation = nil
            #expect(system.attempts == 0 && !control.actions.contains(.cloudflareLogin))
            system.fail(apply: false, restore: true)
            model.requestAccessLogin(route)
            try await LifecycleTests().confirm(model)
            #expect(!control.actions.contains(.cloudflareLogin))
            #expect(model.issue?.contains("未发起登录") == true)
            #expect(system.all["wifi"]?["HTTPPort"] as? Int == 49178)
        }
    }

    @Test func selectedComponentGenerationOwnsOnlyCompletedChecks() async throws {
        try await isolated(.manual) { model, control, _, _ in
            @MainActor func sample(_ generation: Int, state: String = "ready", other: Int = 0) async {
                let selected = RouteHealth(id: "selected", endpointID: "endpoint", kind: "cloudflare",
                                           state: state, generation: generation)
                let alternative = RouteHealth(id: "other", endpointID: "endpoint", kind: "tcp",
                                              state: "ready", generation: other)
                control.current.metrics = Metrics(seq: 1, sampleTimeMs: 1, upBytes: 0, downBytes: 0,
                                                  activeCount: 0, tunnels: [], routes: [alternative, selected])
                await model.syncStatus()
            }
            await sample(1, state: "starting")
            let (entered, signal) = AsyncStream<Void>.makeStream()
            let (resume, next) = AsyncStream<Void>.makeStream()
            control.onProbe = { signal.finish(); for await _ in resume {} }
            model.runCheck()
            for await _ in entered {}
            await sample(2)
            #expect(model.probe.isRunning)
            next.finish()
            while model.probe.isRunning { await Task.yield() }
            #expect(model.probe.passed == true)
            await sample(2, other: 1)
            #expect(model.probe.passed == true)
            control.current.metrics = nil
            await model.syncStatus()
            #expect(model.probe.passed == true)
            await sample(3, other: 1)
            #expect(model.probe.passed == nil && model.probe.summary == "需重新检查")
            control.onProbe = nil
            model.runCheck()
            while model.probe.isRunning { await Task.yield() }
            #expect(model.probe.passed == true)
            await sample(3, state: "backoff")
            #expect(model.probe.passed == nil && model.probe.summary == "需重新检查")
            #expect(control.actions.filter { $0 == .probe }.count == 2)
        }
    }

    @Test func selectingTunnelDoesNotRequireExtraBypassAddresses() async throws {
        try await LifecycleTests().withFixture { model, control in
            #expect(model.config.bypass.isEmpty)
            model.chooseCapture(.tun)
            #expect(model.config.capture.mode == .tun && model.config.bypass.isEmpty)
            #expect(control.actions == [.snapshot])
        }
    }
}

extension ControlRecoveryTests {
    @Test func menuRequiresExplicitDNSConsentForTunnelOverAManagedLine() async throws {
        try await LifecycleTests().withFixture { model, control in
            var configured = model.config
            configured.routes[0].transport = .cloudflare
            configured.routes[0].hostname = "edge.example.test"
            model.apply(configured)
            model.chooseCapture(.tun)
            #expect(model.page == .settings && model.settingsTab == .capture && model.captureDraftMode == .tun)
            let ui = MountedConsole(model, content: SettingsView())
            defer { ui.unmount() }
            try await ui.waitUntil { model.dirty && model.captureDraftMode == nil }
            #expect(!ui.enabled("应用更改"))
            #expect(!model.config.capture.dnsProxy && model.config.capture.mode == .manual)
            #expect(control.actions.allSatisfy { $0 == .snapshot })
            let current = try model.store.load().current
            #expect(current == configured)
        }
    }

    @Test func explicitIndependentDNSChoiceCarriesBetweenSupportedModes() async throws {
        try await LifecycleTests().withFixture { model, control in
            var configured = model.config
            configured.capture = CaptureProfile(mode: .transparent, dnsProxy: true)
            configured.routes[1].dialHost = "dial.example.test"
            model.apply(configured)
            model.chooseCapture(.tun)
            #expect(model.config.capture.mode == .tun && model.config.capture.dnsProxy)
            #expect(model.config.launchConfig?.configuration.capture.mode == .tun)
            model.chooseCapture(.manual)
            #expect(!model.config.capture.dnsProxy)
            #expect(control.actions == [.snapshot])
        }
    }
}
