import Foundation
import Testing
@testable import Wataru

@MainActor
@Suite(.timeLimit(.minutes(1)))
struct UURouteTests {
    private func withFixture(_ body: (AppModel, SimulatedControl) async throws -> Void) async throws {
        let directory = FileManager.default.temporaryDirectory.appending(path: UUID().uuidString)
        defer { try? FileManager.default.removeItem(at: directory) }
        let store = ConfigStore(directory: directory)
        let endpoint = Endpoint(name: "出口", serverName: "exit.test", tokenFile: "/fixture/one")
        var config = Configuration(runtime: .init(corePath: "/fixture/wataru-core"))
        config.upsert(endpoint)
        config.upsert(Route(name: "书房", endpointID: endpoint.id, transport: .uu,
                            uu: UUDestination(deviceID: "device-0001", deviceName: "Linux")))
        config.upsert(Route(name: "直连", endpointID: endpoint.id, transport: .tcp, dialPort: "57725"))
        config.probes.connect.url = "https://target.test/"
        _ = try store.save(ConfigRecord(current: config))
        let control = SimulatedControl()
        let model = AppModel(store: store, control: control)
        defer {
            model.toastTimer?.cancel()
            model.probe.cancel()
        }
        await model.bootstrap()
        try await body(model, control)
    }

    private func confirm(_ model: AppModel) async throws {
        let dialog = try #require(model.confirmation)
        model.confirmation = nil
        dialog.perform()
        await model.operation?.value
    }

    private let mismatch = DesktopError(code: "ERR_PROJECT", message: "内置 UU 与控制组件不配套，请重新安装 Wataru。",
                                        field: "corePath", capability: "uu")

    private func settle(_ model: AppModel) async {
        while model.probe.isRunning || model.isRefreshing { await Task.yield() }
    }

    private func status(_ session: UUStatus.Session, generation: Int = 1, route: UUStatus.Path = .p2p,
                        problem: UUProblem? = nil) -> UUStatus {
        UUStatus(session: session, identity: .authorized, generation: generation, route: route, problem: problem?.rawValue)
    }

    @Test func changingTheDeviceNeedsConfirmationAndANewRevision() async throws {
        try await withFixture { model, control in
            model.start()
            await model.operation?.value
            #expect(control.calls.last?.config?.route?.uu == .init(deviceID: "device-0001", exitHost: "127.0.0.1", exitPort: 57723))
            let original = try #require(model.snapshot.instance)
            let saved = model.record

            var renamed = model.config
            renamed.routes[0].uu?.deviceName = "新名称"
            model.apply(renamed)
            #expect(model.confirmation == nil && model.snapshot.instance == original)

            // 同一个登录不能同时连接两台设备，内核要求先断开。
            control.restartReasons = ["uu"]
            var candidate = model.config
            candidate.routes[0].uu = UUDestination(deviceID: "device-0002")
            model.apply(candidate)
            await model.operation?.value
            #expect(model.confirmation?.detail.contains("UU 设备：新名称 → 未命名设备 · 0002") == true)
            #expect(model.confirmation?.detail.contains("同时只能连接一台设备") == true)
            model.confirmation = nil
            #expect(model.config.routes[0].uu?.deviceID == "device-0001")
            #expect(model.snapshot.instance == original && model.record.configRevision == saved.configRevision)
            #expect(!control.actions.contains(.stop))

            candidate.routes[0].uu?.port = "4443"
            model.apply(candidate)
            await model.operation?.value
            #expect(model.confirmation?.detail.contains("出口端点：127.0.0.1:57723 → 127.0.0.1:4443") == true)
            try await confirm(model)
            #expect(model.snapshot.configRevision != original.configRevision)
            let started = control.calls.last { $0.action == .start }
            #expect(started?.config?.route?.uu?.deviceID == "device-0002")
        }
    }

    @Test func failedOrUnconfirmedUUPreflightCannotReplaceTheRunningRoute() async throws {
        try await withFixture { model, control in
            model.choose(.route(id: model.config.routes[1].id))
            model.start()
            await model.operation?.value
            let running = try #require(model.snapshot.instance)
            for error in [mismatch, DesktopError(code: "ERR_CONTROL", message: "预检失败")] {
                control.preflightError = error
                model.choose(.route(id: model.config.routes[0].id))
                await model.operation?.value
                #expect(model.issue == error.message)
                #expect(model.formErrors == (error.field.map { [$0: error.message] } ?? [:]))
                #expect(model.failedOutbound == .route(id: model.config.routes[0].id))
                #expect(model.confirmation == nil && !control.actions.contains(.stop))
                #expect(model.snapshot.instance == running)
                #expect(model.config.selectedRouteID == model.config.routes[1].id)
                model.formErrors = [:]
            }
        }
    }

    @Test func anUnsupportedComponentIsNotRetiredByUnrelatedEdits() async throws {
        try await withFixture { model, control in
            model.choose(.route(id: model.config.routes[1].id))
            model.start()
            await model.operation?.value
            let original = try #require(model.snapshot.instance)
            let managed = model.config.routes[0]
            control.preflightError = mismatch
            model.choose(.route(id: managed.id))
            await model.operation?.value
            #expect(model.snapshot.instance == original && !control.actions.contains(.stop))
            let failure = try #require(model.rejectedField)
            model.repairConfiguration()
            var revised = model.config
            revised.limits.connectSeconds = "20"
            model.draftChanged(to: revised)
            model.acceptFileCheck(failure, runtime: revised.runtime, endpoint: nil)
            model.acceptPreflight(revised)
            #expect(model.formErrors["corePath"] != nil)
            model.reselectRuntime()
            #expect(model.formErrors.isEmpty)
            control.preflightError = nil
            model.choose(.route(id: managed.id))
            await model.operation?.value
            #expect(model.snapshot.instance?.sharesListener(with: original) == true && model.usesUU)
        }
    }

    @Test func routeErrorsTrackOnlyTheActiveTransportAndRejectedField() async throws {
        try await withFixture { model, _ in
            let saved = model.config
            for field in ["device", "exitHost", "exitPort", "dialPort"] {
                var candidate = saved
                if field == "dialPort" { candidate.selectedRouteID = candidate.routes[1].id }
                let index = field == "dialPort" ? 1 : 0
                model.showError(DesktopError(code: "ERR_CONFIG", message: "无效", field: field), candidate: candidate)
                model.repairConfiguration()
                #expect(model.editor == .route(candidate.routes[index]))
                candidate.routes[index].name += " 2"
                model.draftChanged(to: candidate)
                #expect(model.formErrors[field] != nil)
                var switched = candidate
                switched.routes[index].transport = field == "dialPort" ? .uu : .tcp
                #expect(model.rejectedField?.matches(switched) == false)
                switch field {
                case "device": candidate.routes[index].uu?.deviceID = "another"
                case "exitHost": candidate.routes[index].uu?.host = "::1"
                case "exitPort": candidate.routes[index].uu?.port = "443"
                default: candidate.routes[index].dialPort = "443"
                }
                model.draftChanged(to: candidate)
                #expect(model.formErrors.isEmpty)
                model.editor = nil
            }
        }
    }

    @Test func resumedSetupMergesDeviceAndExitChangesWithoutReplacingIndependentEdits() async throws {
        try await withFixture { model, _ in
            let saved = model.config
            var manual = saved
            manual.routes[0].transport = .tcp
            manual.routes[0].uu = nil
            var draft = WizardDraft(route: manual.routes[0])
            draft = try #require(draft.mergingChanges(from: manual, to: saved))
            #expect(draft.route == saved.routes[0])
            draft.route.uu?.host = "draft.test"
            var updated = saved
            updated.routes[0].uu = UUDestination(deviceID: "2", deviceName: "新设备", port: "443")
            draft = try #require(draft.mergingChanges(from: saved, to: updated))
            #expect(draft.route.uu == UUDestination(deviceID: "2", deviceName: "新设备", host: "draft.test", port: "443"))
            draft.route.uu?.deviceID = "3"
            draft.route.uu?.deviceName = "独立编辑"
            var renamed = updated
            renamed.routes[0].uu?.deviceName = "已重命名"
            draft = try #require(draft.mergingChanges(from: updated, to: renamed))
            #expect(draft.route.uu?.deviceName == "独立编辑")
        }
    }

    @Test func resumingSamplingDuringPostProbeRefreshCannotRestoreAnOldSession() async throws {
        try await withFixture { model, control in
            model.start()
            await model.operation?.value
            control.current.transport = status(.connected)
            await model.syncStatus()
            let (entered, gate) = AsyncStream<Void>.makeStream()
            var resume: CheckedContinuation<Void, Never>?
            control.onSnapshot = {
                await withCheckedContinuation { wait in
                    resume = wait
                    gate.finish()
                }
            }
            model.runCheck()
            for await _ in entered {}
            control.onSnapshot = nil
            control.current.transport = status(.reconnecting, problem: .sessionLost)
            model.resumeConnectionSampling()
            while model.snapshot.transport?.session != .reconnecting { await Task.yield() }
            resume?.resume()
            await settle(model)
            #expect(model.uuStatus == control.current.transport)
            #expect(model.probe.passed != true)
            #expect(control.actions.filter { $0 == .probe }.count == 1)
        }
    }

    @Test func listeningConnectedAndReachableAreSeparateStatements() async throws {
        try await withFixture { model, control in
            #expect(model.uuSummary.text == "未启动")
            model.start()
            await model.operation?.value
            #expect(model.serviceTitle.contains("运行中"))
            // 组件刚被拉起或正在重启，不沿用此前的会话。
            #expect(model.uuSummary.status == .checking && model.uuSummary.text == "组件正在启动")

            let cases: [(UUStatus, ProbeStepStatus, String, tls: String)] = [
                (status(.connecting, generation: 0, route: .unknown, problem: .connecting), .checking, "正在连接", "未检查"),
                (status(.connected), .passed, "已连接 · P2P 直连", "未检查"),
                (status(.connected, route: .relay), .passed, "已连接 · TURN 中继", "未检查"),
                (status(.connected, problem: .targetRefused), .passed, "已连接 · P2P 直连", "出口设备拒绝连接隧道服务"),
                (status(.reconnecting, route: .unknown, problem: .deviceOffline), .checking, "正在重连 · UU 设备离线", "未检查"),
                (status(.reconnecting, route: .unknown, problem: .deviceMissing), .failed, "正在重连 · 找不到所选 UU 设备", "未检查"),
                (status(.waitingLogin, route: .unknown, problem: .loginExpired), .failed, "UU 授权已失效", "未检查"),
            ]
            for (live, expected, text, tls) in cases {
                control.current.transport = live
                await model.syncStatus()
                #expect(model.uuSummary.status == expected && model.uuSummary.text == text)
                #expect(model.checkedSummary(.transport).text == tls)
                #expect(model.uuNeedsAttention == (expected == .failed || tls != "未检查"))
            }

            // 只有客户端在重启时，会话仍占用这台设备。
            control.current.transport = status(.connected)
            control.current.state = .backoff
            await model.syncStatus()
            #expect(model.uuSummary.text == "已连接 · P2P 直连")
            control.current.transport = nil
            await model.syncStatus()
            #expect(model.uuSummary.text == "等待组件重启")
            control.current.state = .listening

            // 读不到后台状态时，不能说成已经停止。
            model.ingest(ServiceSnapshot(state: .unknown))
            #expect(model.uuSummary.status == .unknown && model.uuSummary.text == "状态未知")
            await model.syncStatus()

            // 切到其他线路后不显示遗留的会话。
            control.current.transport = status(.connected)
            model.choose(.route(id: model.config.routes[1].id))
            await model.operation?.value
            #expect(!model.usesUU && model.uuStatus == nil && !model.uuNeedsAttention)
        }
    }

    @Test func anOnlineDeviceCanFailNegotiationBeforeAnyProbe() async throws {
        try await withFixture { model, control in
            model.start()
            await model.operation?.value
            var pending = status(.connecting, generation: 0, route: .unknown, problem: .negotiationFailed)
            pending.deviceOnline = true
            control.current.transport = pending
            await model.syncStatus()
            let ui = MountedConsole(model, content: DiagnosticsView())
            defer { ui.unmount() }
            let hint = UUProblem.negotiationFailed.suggestion
            try await ui.waitUntil { ui.labels.contains(hint) }
            #expect(model.uuSummary.status == .checking && model.probe.request == nil)
            #expect(model.uuTargetProblem == nil)
            control.current.transport = status(.connected)
            await model.syncStatus()
            try await ui.waitUntil { !ui.labels.contains(hint) }
            #expect(model.uuSummary.status == .passed && model.probe.request == nil)
        }
    }

    @Test func sessionChangesNeverTouchConfigurationOrTheRunningInstance() async throws {
        try await withFixture { model, control in
            model.start()
            await model.operation?.value
            let saved = model.record
            let instance = model.snapshot.instance
            for next in [status(.connected), status(.connected, route: .relay), status(.reconnecting, route: .unknown),
                         status(.connected, generation: 2)] {
                control.current.transport = next
                await model.syncStatus()
                #expect(model.record == saved && model.snapshot.instance == instance)
                #expect(model.canEdit && model.recovery == nil)
            }
            let stored = try model.store.load()
            #expect(stored == saved)
        }
    }

    @Test func periodicCheckFollowsTheSessionAndNotTheCarrierPath() async throws {
        try await withFixture { model, control in
            model.setPeriodicProbe(seconds: 60)
            control.onStart = { [weak control] in control?.current.transport = status(.connecting, generation: 0) }
            model.start()
            await model.operation?.value
            #expect(!control.actions.contains(.probe))
            @MainActor func sample(_ value: UUStatus) async {
                control.current.transport = value
                await model.syncStatus()
                await model.periodicProbe.task?.value
            }
            await sample(status(.connected))
            try #require(model.latestProbe.passed == true)
            await sample(status(.connected, route: .relay))
            #expect(control.calls.compactMap(\.probe).count == 1)
            await sample(status(.reconnecting, problem: .sessionLost))
            #expect(model.latestProbe.passed == nil)
            await sample(status(.connected, generation: 2))
            #expect(model.latestProbe.passed == true)
            await sample(status(.connected, generation: 3))
            #expect(control.calls.compactMap(\.probe).count == 3 && model.probe.idle)
        }
    }

    @Test func aCheckBelongsToTheSessionItFinishedIn() async throws {
        try await withFixture { model, control in
            model.start()
            await model.operation?.value
            control.current.transport = status(.connecting, generation: 0, route: .unknown, problem: .connecting)
            await model.syncStatus()
            // 启动后的首次检查会等到会话建立，轮询这时还没有读到新会话。
            model.runCheck()
            control.current.transport = status(.connected)
            await settle(model)
            #expect(model.probe.passed == true)
            await model.syncStatus()
            #expect(model.probe.passed == true)

            control.current.transport = status(.connected, route: .relay)
            await model.syncStatus()
            #expect(model.probe.passed == true)
            control.current.transport = status(.reconnecting, route: .unknown, problem: .sessionLost)
            await model.syncStatus()
            #expect(model.probe.passed == nil && model.probe.summary == "需重新检查")

            model.runCheck()
            control.current.transport = status(.connected, generation: 2)
            await model.syncStatus()
            await settle(model)
            #expect(model.probe.passed == true)
            // 两次轮询之间断开又恢复，也是另一个会话。
            control.current.transport = status(.connected, generation: 3)
            await model.syncStatus()
            #expect(model.probe.passed == nil)
        }
    }

    @Test func snapshotsFromOtherVersionsStayReadable() throws {
        func decode(_ transport: String) throws -> ServiceSnapshot {
            let json = #"{"state":"listening","seq":1,"restartCount":0,"events":[],"gap":false\#(transport)}"#
            return try JSONDecoder().decode(ServiceSnapshot.self, from: Data(json.utf8))
        }
        let snapshot = try decode(#","transport":{"session":"parked","identity":"suspended","generation":4,"route":"quic","#
            + #""problem":"ERR_UU_SOMETHING","connections":2,"extra":true}"#)
        #expect(snapshot.transport?.session == .unknown)
        #expect(snapshot.transport?.identity == .unknown)
        #expect(snapshot.transport?.route == .unknown)
        #expect(try decode("").transport == nil)
    }

    @Test func lateAcknowledgementsDoNotProveTheNewTargetOpened() async throws {
        let json = """
        {
          "session":"connected","identity":"authorized","generation":4,"route":"relay",
          "targetState":"timeout","targetFailure":"ack_timeout","problem":"ERR_UU_TARGET_TIMEOUT",
          "channels":{"stage":"ready","controlAck":true,"fileAck":true,"synWritten":2,"ackReceived":1,
                      "ignored":0,"invalid":0,"raw":"private-test-field"},
          "mapping":{"ackMatched":3,"ackTimeouts":2,"ackUnmatched":1,"firstFailure":"remote_timeout",
                     "lastFailure":"ack_timeout","active":0,"opened":3,"failed":2}
        }
        """
        var live = try JSONDecoder().decode(UUStatus.self, from: Data(json.utf8))
        try await withFixture { model, control in
            model.start()
            await model.operation?.value
            control.current.transport = live
            await model.syncStatus()
            let ui = MountedConsole(model, content: DiagnosticsView())
            defer { ui.unmount() }
            try await ui.waitUntil { ui.labels.contains("TCP 映射：请求已入队，未按时取得匹配应答") }
            #expect(model.uuSummary.status == .passed && model.uuNeedsAttention)
            let report = model.diagnosticReport
            #expect(report.contains("写入建连请求 2") && report.contains("收到确认帧 1"))
            #expect(report.contains("未关联应答 1") && report.contains("首次失败：被控端报告超时"))
            #expect(!report.contains("private-test-field") && !report.contains("device-0001"))
            live.session = .reconnecting
            control.current.transport = live
            await model.syncStatus()
            #expect(model.uuStatus?.mappingHeadline == nil && model.uuStatus?.mappingAdvice == nil)
            live.session = .connected
            live.generation += 1
            live.targetState = .unknown
            live.problem = nil
            control.current.transport = live
            await model.syncStatus()
            try await ui.waitUntil { ui.labels.contains("TCP 映射：尚未确认") }
            #expect(model.uuStatus?.mappingAdvice == nil)
            live.targetState = .accepted
            control.current.transport = live
            await model.syncStatus()
            try await ui.waitUntil { ui.labels.contains("TCP 映射：最近一次已开通") }
            #expect(!model.uuNeedsAttention && model.uuStatus?.mappingAdvice == nil)
            #expect(model.checkedSummary(.transport).text == "未检查")
            #expect(model.diagnosticReport.contains("最近失败：未按时取得匹配应答"))
        }
    }

    @Test func mappingFailuresRemainDistinctAndMissingCountersStayUnknown() {
        var live = status(.connected)
        #expect(live.mappingLines.isEmpty && live.mappingHeadline == nil)
        let cases: [(UUStatus.Target, UUStatus.Failure, String)] = [
            (.timeout, .waitingTimeout, "入队前超时"),
            (.timeout, .remoteTimeout, "被控端报告连接出口超时"),
            (.timeout, .ackTimeout, "未按时取得匹配应答"),
            (.failed, .malformed, "应答格式无效"),
            (.failed, .unexpectedReply, "建连步骤不符"),
            (.refused, .remoteRejected, "拒绝连接出口"),
        ]
        for (state, failure, expected) in cases {
            live.targetState = state
            live.targetFailure = failure
            #expect(live.mappingHeadline?.contains(expected) == true)
            #expect(live.mappingAdvice != nil)
        }
        live.targetState = .timeout
        live.targetFailure = .malformed
        #expect(live.mappingHeadline == "未能按时确认" && live.mappingAdvice == nil)
    }

    @Test func reportsNameTheSessionButNeverTheDevice() async throws {
        try await withFixture { model, control in
            model.start()
            await model.operation?.value
            control.current.transport = status(.reconnecting, generation: 3, route: .unknown, problem: .deviceOffline)
            await model.syncStatus()
            let report = model.diagnosticReport
            #expect(report.contains("UU · reconnecting · unknown · 会话 3 · ERR_UU_DEVICE_OFFLINE"))
            #expect(!report.contains("Linux") && !report.contains("device-0001"))
        }
    }

    @Test func signingOutIsExplainedAndConfirmed() async throws {
        try await withFixture { model, control in
            model.signOutUU(using: model.config.runtime)
            #expect(model.confirmation?.detail.contains("1 条 UU 线路") == true)
            #expect(model.confirmation?.detail.contains("不影响 UU 官方客户端") == true)
            #expect(!control.actions.contains(.uu))
            model.confirmation = nil
            #expect(!control.actions.contains(.uu))
        }
    }
}

@MainActor
@Suite(.timeLimit(.minutes(1)))
struct UUAccountTests {
    private let runtime = RuntimeConfig(corePath: "/fixture/wataru-core")
    private let code = UULoginCode(width: 1, modules: [true])

    private func attempt(_ number: Int, on control: AccountControl) async -> AccountControl.Attempt {
        while control.attempts.count < number { await Task.yield() }
        return control.attempts[number - 1]
    }

    private func settle(_ account: UUAccount) async {
        while account.isSigningIn || account.isLoading { await Task.yield() }
    }

    @Test func signingInEndsWithTheDeviceListAndKeepsNoCode() async throws {
        let control = AccountControl()
        let account = UUAccount(control: control)
        await account.load(using: runtime)
        #expect(account.identity == .loginRequired)
        #expect(control.commands == [.status])

        account.signIn(using: runtime)
        #expect(account.login == .preparing)
        let login = await attempt(1, on: control)
        login.progress(.login(.code(code)))
        #expect(account.login == .code(code))
        login.progress(.login(.progress(.scanned)))
        #expect(account.login == .scanned)
        // 手机上退出确认后，同一张二维码仍然有效。
        login.progress(.login(.progress(.waiting)))
        #expect(account.login == .code(code))
        login.progress(.login(.progress(.expired)))
        #expect(account.login == .preparing)
        let next = UULoginCode(width: 1, modules: [false])
        login.progress(.login(.code(next)))
        #expect(account.login == .code(next))
        login.progress(.login(.progress(.confirmed)))
        control.identity = .authorized
        login.end.resume(returning: UULoginStatus(state: .authorized))
        await settle(account)
        #expect(account.identity == .authorized && account.login == .idle)
        #expect(account.devices.map(\.label) == ["书房 Linux", "未命名设备 · -two"])
        #expect(control.commands == [.status, .login, .status, .devices])
    }

    @Test func aNewCodeWaitsForThePreviousAttemptAndIgnoresItsLateFrames() async throws {
        let control = AccountControl()
        let account = UUAccount(control: control)
        account.signIn(using: runtime)
        let first = await attempt(1, on: control)
        first.progress(.login(.code(code)))
        account.signIn(using: runtime)
        #expect(account.login == .preparing)
        for _ in 0..<20 { await Task.yield() }
        // 组件释放登录锁之前不能开始下一次。
        #expect(control.attempts.count == 1)
        first.progress(.login(.code(code)))
        #expect(account.login == .preparing)
        first.end.resume(throwing: CancellationError())
        let second = await attempt(2, on: control)
        first.progress(.login(.progress(.scanned)))
        #expect(account.login == .preparing)
        second.progress(.login(.code(code)))
        #expect(account.login == .code(code))

        account.cancelSignIn()
        #expect(account.login == .idle)
        second.progress(.login(.code(code)))
        second.end.resume(throwing: CancellationError())
        for _ in 0..<20 { await Task.yield() }
        #expect(account.login == .idle)
    }

    @Test func failuresExplainWhatToDoAndKeepTheExistingLogin() async throws {
        let control = AccountControl()
        control.identity = .authorized
        let account = UUAccount(control: control)
        await account.load(using: runtime)
        account.signIn(using: runtime)
        let login = await attempt(1, on: control)
        login.end.resume(throwing: DesktopError(code: UUProblem.loginTimeout.rawValue, message: "login timed out"))
        await settle(account)
        #expect(account.login == .failed("扫码登录已超时。请重新获取二维码。"))
        #expect(account.identity == .authorized)

        control.failure = DesktopError(code: UUProblem.serviceUnreachable.rawValue, message: "unreachable")
        await account.load(using: runtime)
        #expect(account.login == .idle)
        #expect(account.failure?.hasPrefix("无法连接 UU 服务") == true)
        #expect(account.identity == .authorized && account.devices.count == 2)
        // 没有授权时不能把空列表说成“账号下没有设备”。
        control.failure = DesktopError(code: UUProblem.loginRequired.rawValue, message: "sign in")
        await account.load(using: runtime)
        #expect(account.identity == .expired && account.failure == nil)
        #expect(account.devices.isEmpty && account.loadedAt == nil)
        control.failure = DesktopError(code: "ERR_CONTROL", message: "设备查询失败")
        await account.load(using: runtime)
        #expect(account.failure == "设备查询失败")
    }

    @Test func returningWhileACancelledReadIsStillEndingReadsAgain() async throws {
        let control = AccountControl()
        control.identity = .authorized
        let account = UUAccount(control: control)
        control.holdDevices = true
        let first = Task { await account.load(using: runtime) }
        while control.held == nil { await Task.yield() }
        first.cancel()
        control.holdDevices = false
        let second = Task { await account.load(using: runtime) }
        for _ in 0..<20 { await Task.yield() }
        // 组件还没有退出。
        #expect(account.isLoading && account.devices.isEmpty)
        control.held?.resume(throwing: CancellationError())
        await second.value
        await first.value
        #expect(!account.isLoading && account.devices.count == 2)
    }

    @Test func signingOutDiscardsAReadThatWasUnderWay() async throws {
        let control = AccountControl()
        control.identity = .authorized
        control.holdDevices = true
        let account = UUAccount(control: control)
        let read = Task { await account.load(using: runtime) }
        while control.held == nil { await Task.yield() }
        try await account.signOut(using: runtime)
        control.held?.resume()
        await read.value
        #expect(account.identity == .loginRequired)
        #expect(account.devices.isEmpty && account.loadedAt == nil && account.failure == nil)
    }

    @Test func liveReportsUpdateTheLoginWithoutUndoingALocalChange() async throws {
        let control = AccountControl()
        control.identity = .authorized
        let account = UUAccount(control: control)
        await account.load(using: runtime)
        func report(_ identity: UUStatus.Identity) -> UUStatus {
            UUStatus(session: .connected, identity: identity, generation: 1, route: .p2p)
        }
        account.follow(report(.authorized))
        try await account.signOut(using: runtime)
        #expect(account.identity == .loginRequired && account.devices.isEmpty)
        account.follow(report(.authorized))
        #expect(account.identity == .loginRequired)
        account.follow(report(.expired))
        #expect(account.identity == .expired)
        account.follow(report(.unknown))
        account.follow(nil)
        #expect(account.identity == .expired)
    }
}

@MainActor
private final class AccountControl: DesktopControlling {
    struct Attempt {
        let progress: ProgressHandler
        let end: CheckedContinuation<UULoginStatus, Error>
    }

    var identity = UUStatus.Identity.loginRequired
    var failure: DesktopError?
    var commands: [UUCommand.Name] = []
    var attempts: [Attempt] = []
    var holdDevices = false
    var held: CheckedContinuation<Void, Error>?

    func call<T: Decodable & Sendable>(
        _ request: ControlRequest, using runtime: RuntimeConfig, progress: ProgressHandler?
    ) async throws -> T {
        let command = try #require(request.uu?.command)
        commands.append(command)
        let result: Any
        switch command {
        case .login:
            let progress = try #require(progress)
            result = try await withCheckedThrowingContinuation { attempts.append(Attempt(progress: progress, end: $0)) }
        case .status:
            if let failure { throw failure }
            result = UUClientStatus(identity: identity)
        case .devices:
            if holdDevices { try await withCheckedThrowingContinuation { held = $0 } }
            result = UUDeviceList(devices: [UUDevice(id: "device-one", name: "书房 Linux", online: true),
                                            UUDevice(id: "device-two", online: false)])
        case .logout:
            identity = .loginRequired
            result = UULoginStatus(state: .loginRequired)
        }
        return try #require(result as? T)
    }
}
