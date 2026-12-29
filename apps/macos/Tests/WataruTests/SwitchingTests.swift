import Foundation
import Testing
@testable import Wataru

/// 更换默认出口：监听、进程和已有连接不变，只有收到入口的回执才更换当前配置。
extension LifecycleTests {
    /// 两个身份不同的出口，当前锁定在第一个出口的第一条线路。
    private func withExits(_ body: (AppModel, SimulatedControl, [Route]) async throws -> Void) async throws {
        try await withFixture { model, control in
            var config = model.config
            config.endpoints[0].name = "Linux"
            let mac = Endpoint(name: "书房 Mac", serverName: "mac.test", tokenFile: "/fixture/mac")
            config.upsert(mac)
            config.upsert(Route(name: "局域网", endpointID: mac.id, dialHost: "192.0.2.20", dialPort: "57723"))
            config.choose(.route(id: config.routes[0].id))
            model.apply(config)
            model.start()
            await model.operation?.value
            try #require(model.snapshot.state == .listening && model.config == config)
            try await body(model, control, config.routes)
        }
    }

    private func applied(_ control: SimulatedControl) -> [ControlRequest] {
        control.calls.filter { $0.action == .apply && $0.compare != true }
    }

    @Test func oneListenerServesLocalAndEveryExitInTurn() async throws {
        try await withExits { model, control, routes in
            let original = try #require(model.snapshot.instance)
            let address = model.address
            let mac = routes[2].endpointID
            for outbound in [Outbound.route(id: routes[2].id), .automatic(endpointID: routes[0].endpointID), .local,
                             .automatic(endpointID: mac), .route(id: routes[1].id)] {
                model.choose(outbound)
                await model.operation?.value
                try #require(model.issue == nil && model.confirmation == nil)
                let live = try #require(model.snapshot.instance)
                #expect(live.sharesListener(with: original) && live.routeID == model.config.activeRouteID)
                #expect(model.config.outbound == outbound && model.address == address)
                let saved = try model.store.load()
                #expect(saved.current == model.config && saved.pending == nil && saved.previous == model.config)
                #expect(saved.configRevision == live.configRevision)
                let sent = try #require(applied(control).last?.config)
                #expect(sent.selection.direct == (outbound == .local) && sent.networkID == model.networkID)
                #expect(model.switchTarget == nil && model.requestedOutbound == outbound)
            }
            #expect(applied(control).count == 5)
            #expect(!control.actions.contains(.stop) && control.actions.filter { $0 == .start }.count == 1)
            // 选过的去向再点一次没有动作。
            model.choose(.route(id: routes[1].id))
            #expect(!model.busy && applied(control).count == 5)
        }
    }

    @Test func theOldExitStaysInUseUntilTheEntryConfirms() async throws {
        try await withExits { model, control, routes in
            let before = model.config
            let target = Outbound.route(id: routes[2].id)
            control.onPrepare = {
                #expect(model.phase == .switching && model.switchTarget == target)
                #expect(model.config == before && model.serviceConfig == before && model.visibleState == .listening)
                #expect(model.address != nil, "监听没有变化，地址仍可复制")
                #expect(model.outboundStatus?.level == .progress)
                #expect(model.outboundStatus?.text.contains("书房 Mac · 局域网") == true)
                let saved = try model.store.load()
                #expect(saved.current == before && saved.pending?.phase == .applying)
            }
            model.choose(target)
            await model.operation?.value
            #expect(model.config.outbound == target)
        }
    }

    @Test func onlyTheLastOfSeveralQuickChoicesTakesEffect() async throws {
        try await withExits { model, control, routes in
            let (entered, signal) = AsyncStream<Void>.makeStream()
            var first = true
            control.onPrepare = {
                guard first else { return }
                first = false
                signal.finish()
                // 准备期间被撤销，内核以取消结束这一次请求。
                while !Task.isCancelled { await Task.yield() }
                throw CancellationError()
            }
            model.choose(.route(id: routes[1].id))
            for await _ in entered {}
            model.choose(.local)
            model.choose(.route(id: routes[2].id))
            #expect(model.requestedOutbound == .route(id: routes[2].id) && model.config.outbound == .route(id: routes[0].id))
            while model.busy { await model.operation?.value }
            #expect(model.config.outbound == .route(id: routes[2].id) && model.issue == nil)
            #expect(applied(control).compactMap(\.routeID) == [routes[1].id, routes[2].id], "中间的选择没有执行")
            let saved = try model.store.load()
            #expect(saved.pending == nil && saved.current == model.config)
        }
    }

    @Test func anAppliedSwitchCannotBeUndoneByALateCancellation() async throws {
        try await withExits { model, control, routes in
            control.onApply = {
                control.onApply = nil
                model.choose(.local)
            }
            model.choose(.route(id: routes[2].id))
            while model.busy { await model.operation?.value }
            // 前一次已经生效，先如实记下，再执行后一次。
            #expect(applied(control).compactMap(\.routeID) == [routes[2].id, ""])
            #expect(model.config.outbound == .local && model.config.selectedRouteID == routes[2].id)
        }
    }

    @Test func aRefusedSwitchKeepsTheOldExitAndSaysWhy() async throws {
        try await withExits { model, control, routes in
            let original = try #require(model.snapshot.instance)
            let before = model.config
            control.applyError = DesktopError(code: "ERR_TUNNEL_AUTH", message: "出口拒绝了客户端凭据")
            model.choose(.route(id: routes[2].id))
            await model.operation?.value
            #expect(model.snapshot.instance == original && model.config == before && model.recovery == nil)
            #expect(try model.store.load().pending == nil && model.canEdit)
            #expect(model.failedOutbound == .route(id: routes[2].id))
            #expect(model.feedbackMessage.contains("未能切换到 书房 Mac · 局域网"))
            #expect(model.feedbackMessage.contains("仍使用 Linux") && model.feedbackMessage.contains("拒绝了客户端凭据"))
            #expect(!control.actions.contains(.stop))
            model.issue = nil
            #expect(model.failedOutbound == nil)
        }
    }

    @Test(arguments: ["applied", "refused", "undecided"])
    func aLostReceiptIsSettledByTheRunningEntry(outcome: String) async throws {
        try await withExits { model, control, routes in
            let before = model.config
            if outcome == "applied" { control.onApply = { throw DesktopError.offline } }
            else { control.applyError = .offline }
            if outcome == "undecided" {
                // 丢失回执后第一次复查无法核实状态，再次查询才看到入口正在准备。
                control.onSnapshot = { throw DesktopError.conflict }
            }
            model.choose(.route(id: routes[2].id))
            await model.operation?.value
            if outcome == "applied" {
                #expect(model.config.outbound == .route(id: routes[2].id) && model.issue == nil)
                #expect(try model.store.load().pending == nil)
                return
            }
            #expect(model.config == before)
            guard outcome == "undecided" else {
                #expect(try model.store.load().pending == nil && model.recovery == nil && model.issue != nil)
                return
            }
            let pending = try #require(model.record.pending)
            #expect(model.snapshot.state == .unknown)
            control.onSnapshot = nil
            control.current.switching = .init(requestID: pending.requestID, routeID: routes[2].id)
            await model.syncStatus()
            #expect(model.snapshot.switching?.requestID == pending.requestID)
            #expect(model.record.pending?.phase == .applying && model.recovery == nil)
            control.current.switching = nil
            control.current.requestID = pending.requestID
            control.current.routeID = routes[2].id
            control.current.configRevision = pending.configRevision
            await model.syncStatus()
            #expect(model.config.outbound == .route(id: routes[2].id) && model.record.pending == nil)
        }
    }

    @Test(arguments: [true, false])
    func reopeningShowsWhatTheEntryActuallyUses(effective: Bool) async throws {
        try await withExits { model, control, routes in
            var record = model.record
            var candidate = record.current
            candidate.choose(.route(id: routes[2].id))
            let change = PendingChange(supervisorID: model.snapshot.supervisorID, phase: .applying, config: candidate)
            record.pending = change
            _ = try model.store.save(record)
            if effective {
                control.current.requestID = change.requestID
                control.current.routeID = routes[2].id
                control.current.configRevision = change.configRevision
            }
            let reopened = AppModel(store: model.store, control: control)
            await reopened.bootstrap()
            #expect(reopened.snapshot.state == .listening && reopened.canEdit && reopened.record.pending == nil)
            #expect(reopened.config.outbound == .route(id: routes[effective ? 2 : 0].id))
            #expect((reopened.issue != nil) == !effective)
            #expect(try model.store.load().current == reopened.config)
        }
    }

    @Test func aFailedWriteBackIsRetriedWithoutSwitchingAgain() async throws {
        try await withExits { model, control, routes in
            let lock = model.store.directory.appending(path: "config.lock")
            control.onApply = {
                try FileManager.default.removeItem(at: lock)
                try FileManager.default.createDirectory(at: lock, withIntermediateDirectories: false)
            }
            model.choose(.route(id: routes[2].id))
            await model.operation?.value
            try #require(model.recovery == .writeBack && model.saveFailed)
            // 磁盘上仍是旧选择，界面以正在运行的为准。
            #expect(model.config.outbound == .route(id: routes[2].id))
            #expect(try model.store.load().current.outbound == .route(id: routes[0].id))
            try FileManager.default.removeItem(at: lock)
            let calls = control.actions
            #expect(model.commitCandidate() && control.actions == calls)
            #expect(try model.store.load().current.outbound == .route(id: routes[2].id))
        }
    }

    @Test func anEntryStartedByTheOldVersionAsksBeforeRestarting() async throws {
        try await withExits { model, control, routes in
            let original = try #require(model.snapshot.instance)
            control.unknownApply = true
            model.choose(.route(id: routes[2].id))
            await model.operation?.value
            #expect(model.snapshot.instance == original && !control.actions.contains(.stop))
            #expect(model.confirmation?.detail.contains("默认出口：") == true)
            try await confirm(model)
            #expect(model.config.outbound == .route(id: routes[2].id))
            #expect(model.snapshot.instance?.supervisorID != original.supervisorID)
        }
    }

    @Test func anotherConsolesChangeIsNotOverwritten() async throws {
        try await withExits { model, control, routes in
            let before = model.config
            control.onPreflight = { control.current.configRevision = "elsewhere" }
            model.choose(.route(id: routes[2].id))
            await model.operation?.value
            #expect(applied(control).isEmpty && control.current.configRevision == "elsewhere")
            #expect(model.config == before && model.snapshot.state == .unknown && !model.canEdit)
        }
    }

    @Test func theLineInUseCannotBeDeletedButAnIdleExitCan() async throws {
        try await withExits { model, _, routes in
            model.deleteRoute(routes[0])
            #expect(model.confirmation == nil && model.issue?.contains("默认出口") == true)
            model.issue = nil
            model.deleteEndpoint(model.config.endpoints[0])
            #expect(model.confirmation == nil && model.issue != nil)
            model.issue = nil
            model.deleteEndpoint(model.config.endpoints[1])
            #expect(model.confirmation?.detail.contains("1 条线路") == true)
            try await confirm(model)
            #expect(model.config.endpoints.count == 1 && model.config.routes == Array(routes.prefix(2)))
            // 使用本机直连时，保留的远端选择可以删除，不会因此失去去向。
            model.choose(.local)
            await model.operation?.value
            model.deleteEndpoint(model.config.endpoints[0])
            try await confirm(model)
            #expect(model.config.routes.isEmpty && model.config.outbound == .local && model.issue == nil)
        }
    }

    @Test func checkingALineNeitherSwitchesNorTouchesTheConfiguration() async throws {
        try await withExits { model, control, routes in
            let saved = model.record
            #expect(model.status(of: routes[2]) == .unknown)
            model.checkRoute(routes[2])
            #expect(model.status(of: routes[2]).level == .progress)
            while model.routeChecks[routes[2].id]?.outcome == .running { await Task.yield() }
            #expect(model.status(of: routes[2]) == .init(level: .good, text: "可用", latencyMs: 12))
            #expect(model.record == saved && applied(control).isEmpty)
            #expect(control.calls.last { $0.action == .checkRoute }?.expected == model.snapshot.instance)
            // 线路改动后，旧结果不再说明新的线路。
            var changed = model.config
            changed.routes[2].dialPort = "40999"
            model.apply(changed)
            await model.operation?.value
            #expect(model.status(of: changed.routes[2]) == .unknown)
        }
    }

    @Test func listeningIsNeverReportedAsAReachableExit() async throws {
        try await withExits { model, control, routes in
            func sample(_ health: RouteHealth...) -> Metrics {
                Metrics(seq: 1, sampleTimeMs: 1, upBytes: 0, downBytes: 0, activeCount: 0, tunnels: [], routes: health,
                        activeRouteID: health.first?.id)
            }
            func line(_ healthy: Bool?, state: String = "ready", code: String? = nil) -> RouteHealth {
                RouteHealth(id: routes[0].id, endpointID: routes[0].endpointID, kind: "tcp", state: state, code: code,
                            latencyMs: healthy == true ? 9 : nil, healthy: healthy)
            }
            #expect(model.outboundStatus == .init(level: .progress, text: "正在连接出口"))
            for (health, level) in [(line(nil), OutboundStatus.Level.progress), (line(true), .good), (line(false), .bad),
                                    (line(nil, state: "backoff", code: "ERR_CLOUDFLARE_LOGIN_REQUIRED"), .attention)] {
                control.current.metrics = sample(health)
                await model.syncStatus()
                #expect(model.outboundStatus?.level == level, "\(health)")
            }
            model.choose(.local)
            await model.operation?.value
            #expect(model.outboundStatus?.text.contains("这台 Mac") == true)
            model.requestStop()
            try await confirm(model)
            #expect(model.outboundStatus == nil)
        }
    }
}

extension LifecycleTests {
    @Test func aFreshInstallationCanStartWithoutAnyExit() async throws {
        let directory = FileManager.default.temporaryDirectory.appending(path: UUID().uuidString)
        defer { try? FileManager.default.removeItem(at: directory) }
        let control = SimulatedControl()
        let store = ConfigStore(directory: directory)
        let model = AppModel(store: store, control: control)
        await model.bootstrap()
        try #require(model.showWizard && model.config.outbound == nil && !model.canStart)
        model.startLocally()
        await model.operation?.value
        #expect(model.snapshot.state == .listening && !model.showWizard && model.issue == nil)
        #expect(model.address == "127.0.0.1:57724" && model.config.outbound == .local)
        let sent = try #require(control.calls.last { $0.action == .start })
        #expect(sent.routeID == "" && sent.config?.configuration.endpoints.isEmpty == true)
        #expect(!control.actions.contains(.uu) && !control.actions.contains(.identity))

        // 重开后仍是本机直连，不再要求先配置出口。
        let reopened = AppModel(store: store, control: control)
        await reopened.bootstrap()
        #expect(!reopened.showWizard && reopened.config.outbound == .local && reopened.snapshot.state == .listening)
        #expect(try store.load().wizard == nil)
        // 之后添加出口不改变当前去向，由用户自己切换。
        let exit = Endpoint(name: "出口", serverName: "exit.test", tokenFile: "/fixture/token")
        var config = reopened.config
        config.upsert(exit)
        config.upsert(Route(name: "线路", endpointID: exit.id, dialPort: "57725"))
        reopened.apply(config)
        await reopened.operation?.value
        #expect(reopened.config.outbound == .local && reopened.confirmation == nil)
        reopened.choose(.automatic(endpointID: exit.id))
        await reopened.operation?.value
        #expect(reopened.config.outbound == .automatic(endpointID: exit.id))
        #expect(control.actions.filter { $0 == .start }.count == 1 && !control.actions.contains(.stop))
    }

    @Test func aPartlyFilledSetupSurvivesStartingLocally() async throws {
        let directory = FileManager.default.temporaryDirectory.appending(path: UUID().uuidString)
        defer { try? FileManager.default.removeItem(at: directory) }
        let model = AppModel(store: ConfigStore(directory: directory), control: SimulatedControl())
        await model.bootstrap()
        model.wizard.endpoint.name = "还没填完"
        model.startLocally()
        await model.operation?.value
        #expect(model.snapshot.state == .listening && !model.showWizard)
        #expect(try model.store.load().wizard?.endpoint.name == "还没填完")
        model.draftSave?.cancel()
    }
}

extension CaptureTests {
    /// 系统代理始终指向同一个监听。更换出口不改系统设置，改回手动也不重启入口。
    @Test func switchingExitsLeavesTheSystemProxyAlone() async throws {
        let directory = FileManager.default.temporaryDirectory.appending(path: "switch-\(UUID())")
        try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: false)
        defer { try? FileManager.default.removeItem(at: directory) }
        let proxy = ProxyFixture()
        let original = proxy.all
        let store = ConfigStore(directory: directory)
        let endpoint = Endpoint(name: "测试出口", serverName: "exit.test", tokenFile: "/fixture/one")
        var config = Configuration(proxy: ProxyConfig(listenPort: "0"),
                                   capture: CaptureProfile(mode: .system, serviceIDs: ["wifi", "wired"]))
        config.upsert(endpoint)
        config.upsert(Route(name: "A", endpointID: endpoint.id, dialPort: "57725"))
        config.upsert(Route(name: "B", endpointID: endpoint.id, dialPort: "57726"))
        _ = try store.save(ConfigRecord(current: config))
        let control = SimulatedControl()
        let capture = CaptureController(directory: directory,
                                        system: SystemProxyDriver(preferences: proxy, verify: { _ in }),
                                        extensions: ExtensionFixture())
        let model = AppModel(store: store, control: control, capture: capture)
        defer { model.toastTimer?.cancel(); model.probe.cancel() }
        await model.bootstrap()
        model.start()
        await model.operation?.value
        await capture.finishReconciliation()
        let owner = try #require(model.snapshot.instance)
        let lease = try #require(try capture.activeLease())
        let taken = proxy.all
        for outbound in [Outbound.route(id: config.routes[1].id), .local] {
            model.choose(outbound)
            await model.operation?.value
            await capture.finishReconciliation()
            #expect(model.config.outbound == outbound && model.issue == nil && capture.issue == nil)
            #expect((proxy.all as NSDictionary).isEqual(taken))
            #expect(try capture.activeLease()?.owner == lease.owner)
        }
        // 只更换网络服务，内核没有变化，系统设置照样更新。
        var narrower = model.config
        narrower.capture.serviceIDs = ["wifi"]
        model.apply(narrower)
        await model.operation?.value
        await capture.finishReconciliation()
        #expect((proxy.all["wired"]! as NSDictionary).isEqual(original["wired"]!))
        #expect(proxy.all["wifi"]?["HTTPPort"] as? Int == 49178)
        var manual = model.config
        manual.capture = CaptureProfile()
        model.apply(manual)
        await model.operation?.value
        #expect((proxy.all as NSDictionary).isEqual(original) && model.confirmation == nil)
        #expect(try capture.activeLease() == nil)
        #expect(model.snapshot.instance?.sharesListener(with: owner) == true && !control.actions.contains(.stop))
        // 切换过出口的入口仍能正常停止。
        model.requestStop()
        try await LifecycleTests().confirm(model)
        #expect(control.current.state == .absent && model.issue == nil)
    }
}
