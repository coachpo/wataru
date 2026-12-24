import Foundation
import Testing
@testable import SimpleTunnel

@MainActor
final class SimulatedControl: DesktopControlling {
    var current = ServiceSnapshot(state: .absent)
    var calls: [ControlRequest] = []
    var preflightError: DesktopError?
    var acceptsFixed = true
    var acceptsUU = true
    var failStart = false
    var failStop = false
    var onStart: (() async throws -> Void)?
    var onSnapshot: (() async throws -> Void)?
    var actions: [ControlRequest.Action] { calls.map(\.action) }

    func call<T: Decodable & Sendable>(
        _ request: ControlRequest, using runtime: RuntimeConfig, progress: ProgressHandler?
    ) async throws -> T {
        calls.append(request)
        switch request.action {
        case .preflight:
            if let preflightError { throw preflightError }
            return try #require(Validated(fixedTarget: acceptsFixed ? request.config?.fixedTarget : nil,
                                          uu: acceptsUU ? request.config?.uu : nil) as? T)
        case .snapshot:
            let snapshot = current
            try await onSnapshot?()
            return try #require(snapshot as? T)
        case .stop:
            guard !failStop && current.instance == request.expected else { throw DesktopError.conflict }
            current = ServiceSnapshot(state: .absent)
        case .start:
            if failStart { throw DesktopError(code: "EADDRINUSE", message: "端口占用", field: "listenPort") }
            current = ServiceSnapshot(state: .listening, supervisorID: UUID().uuidString,
                                      runID: UUID().uuidString, requestID: request.requestID, routeID: request.routeID,
                                      configRevision: request.configRevision, boundAddress: "127.0.0.1",
                                      boundPort: request.config?.listenPort == 0 ? 49178 : request.config?.listenPort)
            try await onStart?()
        case .probe:
            let probe = try #require(request.probe)
            let item = try #require(probe.cases.first)
            let fixed = probe.mode == .fixed
            let success = ProbeProgress(probeID: probe.probeID, caseID: item.caseID, protocol: item.protocol,
                                        stage: fixed ? .target : .response, outcome: .succeeded, httpStatus: fixed ? nil : 200)
            return try #require(ProbeResponse(probeID: probe.probeID, results: [success]) as? T)
        default:
            throw DesktopError.offline
        }
        return try #require(current as? T)
    }
}

@MainActor
@Suite(.timeLimit(.minutes(1)))
struct LifecycleTests {
    private func withFixture(_ body: (AppModel, SimulatedControl) async throws -> Void) async throws {
        let directory = FileManager.default.temporaryDirectory.appending(path: UUID().uuidString)
        defer { try? FileManager.default.removeItem(at: directory) }
        let store = ConfigStore(directory: directory)
        let endpoint = Endpoint(name: "出口", serverName: "exit.test", tokenFile: "/fixture/one")
        var config = Configuration(runtime: .init(nodePath: "/fixture/node", projectPath: "/fixture/root"))
        config.upsert(endpoint)
        config.upsert(Route(name: "同名线路", endpointID: endpoint.id, dialPort: "57725"))
        config.upsert(Route(name: "同名线路", endpointID: endpoint.id, dialPort: "40512"))
        _ = try store.save(ConfigRecord(current: config))
        let control = SimulatedControl()
        let model = AppModel(store: store, control: control)
        defer {
            model.draftSave?.cancel()
            model.toastTimer?.cancel()
            model.probe.cancel()
            model.confirmation = nil
        }
        await model.bootstrap()
        try await body(model, control)
    }

    private func confirm(_ model: AppModel, alternative: Bool = false) async throws {
        let dialog = try #require(model.confirmation)
        model.confirmation = nil
        if alternative {
            let other = try #require(dialog.alternativeAction)
            other()
        } else {
            dialog.perform()
        }
        await model.operation?.value
    }

    @Test func cancelledLateStartCannotUndoAnUnrelatedRequest() async throws {
        try await withFixture { model, control in
            let (started, gate) = AsyncStream<Void>.makeStream()
            var release: CheckedContinuation<Void, Never>?
            control.onStart = {
                await withCheckedContinuation { wait in
                    release = wait
                    gate.finish()
                }
            }
            model.start()
            for await _ in started {}
            #expect(model.canCancelStart)
            #expect(!model.canEdit)
            #expect(model.address == nil)
            model.start()
            model.selectRoute(model.config.routes[1])
            model.cancelStart()
            #expect(!model.canCancelStart)
            release?.resume()
            await model.operation?.value
            #expect(control.actions == [.snapshot, .preflight, .start, .stop, .snapshot])
            #expect(control.current.state == .absent)
            #expect(model.snapshot.state == .absent)
            let saved = try model.store.load()
            #expect(saved.pending == nil)
            #expect(model.issue == nil)
        }
    }

    @Test func concurrentRefreshCannotReplaceNewerStartOrLoseEditorDraft() async throws {
        try await withFixture { model, control in
            let (waiting, gate) = AsyncStream<Void>.makeStream()
            var release: CheckedContinuation<Void, Never>?
            control.onSnapshot = {
                await withCheckedContinuation { wait in
                    release = wait
                    gate.finish()
                }
            }
            let refresh = Task { await model.syncStatus() }
            for await _ in waiting {}
            model.dirty = true
            model.formErrors = ["listenPort": "错误"]
            model.start()
            await model.operation?.value
            release?.resume()
            await refresh.value
            #expect(model.snapshot.state == .listening)
            #expect(model.dirty)
            #expect(model.formErrors["listenPort"] == "错误")
            #expect(model.probe.request == nil)
            model.navigate(.connections)
            #expect(model.confirmation?.destructive == true)
        }
    }

    @Test func switchingRevalidatesAndAbortsBeforeStopping() async throws {
        try await withFixture { model, control in
            model.start()
            await model.operation?.value
            let live = try #require(model.snapshot.instance)
            let other = model.config.routes[1]
            model.selectRoute(other)
            await model.operation?.value
            let prompt = try #require(model.confirmation)
            #expect(prompt.detail.contains("57725") && prompt.detail.contains("40512"))
            control.preflightError = DesktopError(code: "ERR_CONFIG", message: "凭据已被移走", field: "tokenFile")
            try await confirm(model)
            #expect(!control.actions.contains(.stop))
            #expect(model.issue == "凭据已被移走")
            #expect(model.snapshot.instance == live)
            #expect(try model.store.load().pending == nil)
            control.preflightError = nil
            model.selectRoute(other)
            await model.operation?.value
            control.failStop = true
            try await confirm(model)
            #expect(model.recovery == .previousRunning)
            #expect(control.actions.filter { $0 == .start }.count == 1)
            #expect(model.snapshot.instance == live)
        }
    }

    @Test func failedRestartRetainsAllOtherEditsOnExplicitRecovery() async throws {
        try await withFixture { model, control in
            model.start()
            await model.operation?.value
            var latest = model.config
            latest.routes.removeLast()
            latest.upsert(Route(name: "新增", endpointID: latest.endpoints[0].id, dialPort: "40519"))
            latest.routes[0].name = "已改名"
            latest.preferences.showMenuBar = false
            latest.probes.connect.url = "https://example.test/a"
            model.apply(latest)
            var candidate = latest
            candidate.proxy.listenPort = "57727"
            model.apply(candidate)
            await model.operation?.value
            control.failStart = true
            try await confirm(model)
            #expect(model.recovery == .candidate)
            #expect(model.snapshot.state == .absent)
            #expect(model.config == latest)
            #expect(try model.store.load().pending?.config == candidate)
            control.failStart = false
            model.retryCandidate(restore: true)
            try await confirm(model)
            #expect(model.config == latest)
            #expect(model.snapshot.state == .listening)
            #expect(try model.store.load().pending == nil)
            #expect(model.probe.request == nil)
        }
    }

    @Test func interruptAfterListeningCanFinishDiskWriteWithoutRestart() async throws {
        try await withFixture { model, control in
            // 模拟新实例已监听，但控制台写回前发生版本冲突。
            control.onStart = {
                var inProgress = try model.store.load()
                #expect(inProgress.pending?.requestID == control.current.requestID)
                inProgress.previous = inProgress.current
                _ = try model.store.save(inProgress)
            }
            model.start()
            await model.operation?.value
            control.onStart = nil
            #expect(model.needsReload)
            #expect(model.recovery == .writeBack)
            #expect(model.snapshot.state == .listening)
            let reopened = AppModel(store: model.store, control: control)
            await reopened.bootstrap()
            #expect(reopened.snapshot.instance == control.current.instance)
            let saved = try reopened.store.load()
            #expect(saved.pending == nil)
            #expect(control.actions.filter { $0 == .start }.count == 1)
            #expect(!control.actions.contains(.stop))
        }
    }

    @Test func unverifiedOwnershipDoesNotAllowLifecycleWrites() async throws {
        try await withFixture { model, control in
            control.current = ServiceSnapshot(state: .listening, supervisorID: "different", runID: "old",
                                              routeID: "unrelated", configRevision: "other")
            await model.syncStatus()
            #expect(model.snapshot.state == .unknown)
            model.start()
            model.requestStop()
            model.selectRoute(model.config.routes[1])
            #expect(!model.canEdit)
            #expect(model.address == nil)
            #expect(control.actions.allSatisfy { $0 == .snapshot })
            model.requestQuit()
            #expect(model.confirmation?.alternative == "重试")
        }
    }

    @Test func backoffRecoveryNeedsNewStopConfirmation() async throws {
        try await withFixture { model, control in
            model.start()
            await model.operation?.value
            control.current.state = .backoff
            await model.syncStatus()
            #expect(!model.canEdit)
            #expect(model.address == nil)
            control.current.state = .listening
            control.current.runID = "new"
            model.requestStop()
            await model.operation?.value
            #expect(model.confirmation?.action == "停止代理")
            #expect(control.current.state == .listening)
            try await confirm(model)
            #expect(control.current.state == .absent)
        }
    }

    @Test func quitAfterStopOnlyWhenConfirmedAndCleanedUp() async throws {
        try await withFixture { model, control in
            var exited = false
            model.quitApplication = { exited = true }
            model.start()
            await model.operation?.value
            control.failStop = true
            model.requestQuit()
            try await confirm(model, alternative: true)
            #expect(!exited)
            #expect(model.snapshot.state == .listening)
            control.failStop = false
            model.requestQuit()
            try await confirm(model, alternative: true)
            #expect(exited)
            #expect(model.snapshot.state == .absent)
        }
    }

    /// 首次读取项目要等用户回答系统询问。在此之前仍能退出，等待确认时也不自动启动。
    @Test func quitBeforeTheFirstStatusStartsNothing() async throws {
        try await withFixture { model, control in
            var record = model.record
            record.current.preferences.startOnOpen = true
            _ = try model.store.save(record)
            let (answer, question) = AsyncStream<Void>.makeStream()
            control.onSnapshot = { for await _ in answer {} }
            let opened = AppModel(store: model.store, control: control)
            var exited = false
            opened.quitApplication = { exited = true }
            let boot = Task { await opened.bootstrap() }
            #expect(opened.snapshot.state == .loading)
            opened.requestQuit()
            #expect(opened.confirmation?.action == "仅退出控制台")
            #expect(opened.confirmation?.alternative == nil)
            question.finish()
            await boot.value
            await opened.operation?.value
            #expect(opened.snapshot.state == .absent)
            #expect(!control.actions.contains(.start))
            try await confirm(opened)
            #expect(exited)
            #expect(try opened.store.load().pending == nil)
        }
    }

    @Test func samePathReloadStillRequiresConfirmedRestart() async throws {
        try await withFixture { model, control in
            model.start()
            await model.operation?.value
            let old = model.snapshot.runID
            model.apply(model.config, reloadIdentity: true)
            await model.operation?.value
            #expect(!control.actions.contains(.stop))
            try await confirm(model)
            #expect(model.snapshot.runID != old)
            #expect(model.record.configRevision == model.snapshot.configRevision)
            #expect(model.probe.passed == nil)
        }
    }

    @Test func fixedTargetChangeRequiresExplicitSupportAndNewRevision() async throws {
        try await withFixture { model, control in
            model.start()
            await model.operation?.value
            let original = try #require(model.snapshot.instance)
            var candidate = model.config
            candidate.proxy.fixedTarget = "127.0.0.1:8080"
            control.acceptsFixed = false
            model.apply(candidate)
            await model.operation?.value
            #expect(model.formErrors["projectPath"] != nil)
            #expect(model.confirmation == nil && !control.actions.contains(.stop))
            #expect(model.snapshot.instance == original)
            control.acceptsFixed = true
            model.apply(candidate)
            await model.operation?.value
            #expect(model.confirmation?.detail.contains("127.0.0.1:8080") == true)
            #expect(model.snapshot.instance == original)
            try await confirm(model)
            let started = try #require(model.snapshot.instance)
            #expect(started.configRevision != original.configRevision)
            #expect(model.copyValue(.address) == "127.0.0.1:57724")
            for kind in CopyKind.allCases where kind != .address { #expect(model.copyValue(kind) == nil) }
            #expect(model.serviceTitle.contains("TCP"))
            #expect(!control.actions.contains(.probe))
            #expect(try model.store.load().current.proxy.fixedTarget == candidate.proxy.fixedTarget)
            candidate.proxy.fixedTarget = "db.test:5432"
            model.apply(candidate)
            await model.operation?.value
            #expect(model.confirmation?.detail.contains("127.0.0.1:8080 → db.test:5432") == true)
            try await confirm(model)
            #expect(model.snapshot.configRevision != started.configRevision)
            model.selectRoute(candidate.routes[1])
            await model.operation?.value
            #expect(model.confirmation?.detail.contains("切换后，出口将连接 db.test:5432") == true)
            model.confirmation = nil
            candidate.proxy.fixedTarget = nil
            model.apply(candidate)
            await model.operation?.value
            try await confirm(model)
            #expect(model.copyValue(.socks) == "socks5h://127.0.0.1:57724")
        }
    }

    @Test func fixedWizardNeverSendsOrSavesAHiddenHTTPDraft() async throws {
        try await withFixture { model, control in
            let config = model.config
            model.wizard = WizardDraft(step: 3, runtime: config.runtime, endpoint: config.endpoints[0],
                                       route: config.routes[0], proxy: .init(fixedTarget: "db.test:5432"),
                                       probes: .init(connect: .init(url: "https://user:example@hidden.test/")))
            model.showWizard = true
            model.launchWizard(check: true)
            await model.operation?.value
            while model.probe.isRunning || model.isRefreshing { await Task.yield() }
            #expect(model.wizardCheckIsCurrent && model.probe.passed == true)
            #expect(control.calls.compactMap { $0.probe?.mode } == [.fixed])
            #expect(!model.showProbeOptions)
            #expect(!model.saveProbes(ProbeOptions(connect: .init(url: "https://other.test/"))))
            let saved = try model.store.load()
            #expect(saved.current.probes == config.probes)
            #expect(saved.wizard?.probes.connect.url.isEmpty == true)
            model.wizard.proxy.fixedTarget = "other.test:5432"
            #expect(!model.wizardCheckIsCurrent)
        }
    }

    @Test func fixedStatusSeparatesListenerTransportAndTarget() async throws {
        try await withFixture { model, control in
            var config = model.config
            config.proxy.fixedTarget = "127.0.0.1:8080"
            model.apply(config)
            model.start()
            await model.operation?.value
            let instance = try #require(model.snapshot.instance)
            for stage in [ProbeStage.target, .transport] {
                model.probe.startFixed { request, _ in
                    let result = ProbeProgress(probeID: request.probeID, caseID: "fixed", protocol: .tcp,
                                               stage: stage, outcome: .failed, code: "ECONNREFUSED")
                    return ProbeResponse(probeID: request.probeID, results: [result])
                }
                while model.probe.isRunning { await Task.yield() }
                #expect(model.probe.passed == false)
                #expect(model.snapshot.instance == instance)
                #expect(model.serviceTitle.contains("已监听"))
                #expect(model.checkedSummary(.transport).status == (stage == .target ? .passed : .failed))
            }
            model.probe.startFixed { request, update in
                update(ProbeProgress(probeID: request.probeID, caseID: "fixed", protocol: .tcp, stage: .target))
                return ProbeResponse(probeID: request.probeID, results: [])
            }
            while model.probe.isRunning { await Task.yield() }
            #expect(model.checkedSummary(.transport).status == .unknown)
            model.probe.invalidate()
            #expect(model.checkedSummary(.transport).text == "未检查")
            #expect(!control.actions.contains(.probe))
        }
    }

    @Test func deferredWizardCannotUndoCorrectionsOrRecreateRemovedRoutes() async throws {
        try await withFixture { model, _ in
            let original = model.config
            model.wizard = WizardDraft(step: 4, runtime: original.runtime, endpoint: original.endpoints[0],
                                       route: original.routes[0], proxy: original.proxy)
            model.showWizard = true
            model.deferWizard()
            var edited = original
            edited.routes[0].dialPort = "1234"
            edited.endpoints[0].tokenFile = "/fixture/other"
            edited.proxy.listenPort = "3456"
            model.apply(edited)
            #expect(model.wizard.route == edited.selectedRoute)
            #expect(model.wizard.endpoint == edited.selectedEndpoint)
            #expect(model.wizard.proxy == edited.proxy)
            model.deleteRoute(edited.routes[0])
            try await confirm(model)
            #expect(model.record.wizard == nil)
            #expect(model.config.selectedRoute == nil)
        }
    }

    @Test func copyingKeepsApplicationAndForwardPortsSeparate() async throws {
        try await withFixture { model, _ in
            #expect(model.address == "127.0.0.1:57724")
            var candidate = model.config
            candidate.proxy.listenPort = "0"
            model.apply(candidate)
            #expect(model.address == nil)
            model.start()
            await model.operation?.value
            #expect(model.address == "127.0.0.1:49178")
            var value = model.snapshot
            value.boundAddress = "::"
            model.ingest(value)
            let v6 = try #require(model.address)
            #expect(v6 == "[::1]:49178")
            let target = ProbeTarget(url: "https://example.test/a?'entry'")
            #expect(CopyKind.socks.text(address: v6, target: target) == "socks5h://[::1]:49178")
            #expect(CopyKind.environment.text(address: v6, target: target) ==
                    "export http_proxy='http://[::1]:49178' https_proxy='http://[::1]:49178'")
            #expect(CopyKind.curl.text(address: v6, target: target)?.contains("'\\''entry'\\''") == true)
            #expect(CopyKind.curl.text(address: v6, target: .init()) == nil)
        }
    }

    @Test func reflectingMenuVisibilityDoesNotWriteConfiguration() async throws {
        try await withFixture { model, _ in
            let version = model.record.version
            model.updatePreferences(model.config.preferences)
            let saved = try model.store.load()
            #expect(saved.version == version)
        }
    }

    @Test func menuCannotReplaceUnsavedFormWithWizard() async throws {
        try await withFixture { model, _ in
            model.page = .routes
            model.editor = .endpoint(Endpoint())
            model.dirty = true
            model.continueSetup()
            #expect(!model.showWizard && model.dirty && model.editor != nil)
            #expect(model.confirmation?.cancel == "继续编辑")
            model.confirmation = nil
            model.continueSetup()
            try await confirm(model)
            #expect(model.showWizard && !model.dirty && model.editor == nil)
        }
    }

    @Test func firstSetupPortFailureCanOnlyRetryTheCorrectedDraft() async throws {
        try await withFixture { model, control in
            let config = model.config
            model.apply(Configuration(runtime: config.runtime))
            model.wizard = WizardDraft(step: 3, runtime: config.runtime, endpoint: config.endpoints[0],
                                       route: config.routes[0], probes: .init(connect: .init(url: "https://old.test/")))
            model.showWizard = true
            control.failStart = true
            model.launchWizard(check: true)
            await model.operation?.value
            #expect(model.canEdit)
            #expect(model.record.pending == nil)
            #expect(model.formErrors["listenPort"] != nil)
            #expect(!control.actions.contains(.probe))
            model.wizard.proxy.listenPort = "0"
            model.wizard.probes.connect.url = "https://changed.test/"
            control.failStart = false
            model.launchWizard(check: true)
            await model.operation?.value
            while model.probe.isRunning || model.isRefreshing { await Task.yield() }
            #expect(model.snapshot.boundPort == 49178)
            #expect(model.wizardCheckIsCurrent)
            #expect(control.calls.compactMap { $0.probe?.cases.first?.url } == ["https://changed.test/"])
            model.wizard.route.dialPort = "34333"
            #expect(!model.wizardCheckIsCurrent)
        }
    }

    @Test func staleProbeTargetIsNotSentAfterReopen() async throws {
        try await withFixture { model, control in
            var candidate = model.config
            candidate.probes.connect.url = "https://previous.test/"
            model.wizard = WizardDraft(step: 3, runtime: candidate.runtime, endpoint: candidate.endpoints[0],
                                       route: candidate.selectedRoute, probes: candidate.probes)
            model.wizard.probes.connect.url = "https://edited.test/"
            model.record.pending = PendingChange(phase: .starting, config: candidate, wizardCheck: true)
            model.reconcile()
            model.retryCandidate(restore: false)
            await model.operation?.value
            #expect(!control.actions.contains(.start))
            #expect(!control.actions.contains(.probe))
            #expect(model.issue != nil)
        }
    }

    @Test func automaticallyRestartingProcessCanStopWithoutAnotherLaunch() async throws {
        try await withFixture { model, control in
            model.start()
            await model.operation?.value
            control.current.restartCount = 1
            control.current.state = .starting
            control.current.runID = "restarting"
            await model.syncStatus()
            #expect(!model.canCancelStart && !model.canEdit)
            model.requestStop()
            await model.operation?.value
            #expect(model.snapshot.state == .absent)
            #expect(control.actions.suffix(2) == [.snapshot, .stop])
        }
    }

    @Test func unsavedWizardCannotPreventExplicitQuitAfterConflictingWrite() async throws {
        try await withFixture { model, control in
            var other = try model.store.load()
            other.current.limits.maxConnections = "300"
            _ = try model.store.save(other)
            model.showWizard = true
            var hasQuit = false
            model.quitApplication = { hasQuit = true }
            model.requestQuit()
            #expect(!hasQuit && model.needsReload)
            #expect(model.confirmation?.destructive == true)
            try await confirm(model)
            #expect(hasQuit)
            #expect(control.actions == [.snapshot])
            #expect(try model.store.load().current.limits.maxConnections == "300")
        }
    }

    @Test func startOnOpenDoesNotDuplicateAnExistingInstanceOrRunAnyCheck() async throws {
        try await withFixture { model, control in
            var settings = model.record
            settings.current.preferences.startOnOpen = true
            settings.current.probes.connect.url = "https://example.test/"
            _ = try model.store.save(settings)
            let first = AppModel(store: model.store, control: control)
            await first.bootstrap()
            await first.operation?.value
            let same = AppModel(store: model.store, control: control)
            await same.bootstrap()
            #expect(same.snapshot.state == .listening)
            #expect(same.snapshot.instance == first.snapshot.instance)
            #expect(control.actions.filter { $0 == .start }.count == 1)
            #expect(!control.actions.contains(.probe))
        }
    }

    @Test func notificationTriggerExcludesExplicitStopAndRepeatedBackoff() async throws {
        try await withFixture { model, control in
            model.record.current.preferences.notifyOnUnexpectedExit = true
            var transitions = 0
            model.unexpectedExit = { transitions += 1 }
            model.start()
            await model.operation?.value
            model.requestStop()
            try await confirm(model)
            #expect(transitions == 0)
            model.start()
            await model.operation?.value
            control.current.state = .backoff
            await model.syncStatus()
            await model.syncStatus()
            #expect(transitions == 1)
        }
    }

    @Test func missingRuntimeAllowsInitialConfigurationButCannotTakeOverExistingState() async throws {
        let directory = FileManager.default.temporaryDirectory.appending(path: UUID().uuidString)
        defer { try? FileManager.default.removeItem(at: directory) }
        let store = ConfigStore(directory: directory)
        let missing = RuntimeConfig(nodePath: directory.appending(path: "absent").path, projectPath: directory.path)
        _ = try store.save(ConfigRecord(current: Configuration(runtime: missing), wizard: .init(runtime: missing)))
        let model = AppModel(store: store)
        await model.bootstrap()
        #expect(model.showWizard)
        #expect(model.canEdit)
        #expect(model.snapshot.state == .absent)
        try FileManager.default.createDirectory(at: store.stateDirectory, withIntermediateDirectories: true)
        let pid = store.stateDirectory.appending(path: "client.pid")
        try Data("123\n".utf8).write(to: pid)
        await model.syncStatus()
        #expect(model.snapshot.state == .unknown)
        #expect(!model.canEdit)
        #expect(FileManager.default.fileExists(atPath: pid.path))
    }
}
