import Foundation
import Testing
@testable import Wataru

@MainActor
@Suite(.timeLimit(.minutes(1)))
struct PeriodicProbeTests {
    private let quick = ProbeOptions(connect: ProbeTarget(url: "https://check.test/ok", expectedText: "fixture"))

    @Test func periodicChecksUseOnlyTheSavedConnectTargetAndFollowTheListener() async throws {
        try await LifecycleTests().withFixture { model, control in
            model.setPeriodicProbe(seconds: 60)
            #expect(model.record.periodicProbeSeconds == nil)
            var full = quick
            full.mode = .full
            full.socks.url = "https://socks.test/"
            full.http.url = "http://plain.test/"
            try #require(model.saveProbes(full))
            model.start()
            await model.operation?.value
            await model.syncStatus()
            #expect(!control.actions.contains(.probe))

            let original = try #require(model.snapshot.instance)
            model.setPeriodicProbe(seconds: 60)
            await model.periodicProbe.task?.value
            #expect(model.latestProbe.passed == true && model.probe.idle)
            #expect(model.canEdit && model.canProbe && model.page == .overview && !model.showProbeOptions)
            #expect(model.snapshot.instance == original && model.config.probes == full)
            #expect(try model.store.load().periodicProbeSeconds == 60)
            let check = try #require(control.calls.first { $0.action == .probe })
            #expect(check.expected == original)
            let request = try #require(check.probe)
            #expect(request.mode == .quick && request.cases.map(\.protocol) == [.connect])
            #expect(request.cases[0].url == full.connect.url && request.cases[0].expectedText == "fixture")
            #expect(!model.diagnosticReport.contains("check.test") && !model.diagnosticReport.contains("fixture"))
            await model.syncStatus()
            #expect(control.calls.compactMap(\.probe).count == 1)

            model.choose(.route(id: model.config.routes[1].id))
            await model.operation?.value
            #expect(model.confirmation == nil && model.snapshot.instance?.sharesListener(with: original) == true)
            await model.periodicProbe.task?.value
            let switched = try #require(model.snapshot.instance)
            #expect(switched.routeID != original.routeID)
            #expect(control.calls.last { $0.action == .probe }?.expected == switched)
            #expect(control.calls.compactMap(\.probe).count == 2)

            model.networkEnvironmentChanged(.wifi)
            #expect(model.periodicProbe.result == nil)
            await model.networkUpdate?.value
            await model.periodicProbe.task?.value
            #expect(control.calls.compactMap(\.probe).count == 3)
            let actions = control.actions.filter { $0 == .networkChanged || $0 == .probe }
            #expect(actions.suffix(2) == [.networkChanged, .probe])

            control.current.state = .backoff
            await model.syncStatus()
            #expect(model.periodicProbe.result == nil)
            control.current.state = .listening
            control.current.runID = "restarted"
            await model.syncStatus()
            await model.periodicProbe.task?.value
            #expect(control.calls.last { $0.action == .probe }?.expected?.runID == "restarted")
            #expect(Set(control.calls.compactMap { $0.probe?.probeID }).count == 4)
            model.requestStop()
            try await LifecycleTests().confirm(model)
            #expect(model.periodicProbe.result == nil && model.snapshot.state == .absent)
            model.start()
            await model.operation?.value
            await model.periodicProbe.task?.value
            #expect(control.calls.compactMap(\.probe).count == 5)
        }
    }

    @Test func aSuccessfulProbeIsNotItselfAReconnect() async throws {
        try await LifecycleTests().withFixture { model, control in
            try #require(model.saveProbes(quick))
            model.start()
            await model.operation?.value
            let route = try #require(model.config.selectedRoute)
            @MainActor func sample(_ stage: ProbeStage, healthy: Bool) async {
                let path = RouteHealth(id: route.id, endpointID: route.endpointID, kind: "tcp", state: "ready",
                                       generation: 1, stage: stage.rawValue, healthy: healthy)
                control.current.metrics = Metrics(seq: 1, sampleTimeMs: 1, upBytes: 0, downBytes: 0,
                                                  activeCount: 0, tunnels: [], routes: [path])
                await model.syncStatus()
                await model.periodicProbe.task?.value
            }
            await sample(.transport, healthy: false)
            model.setPeriodicProbe(seconds: 60)
            await model.periodicProbe.task?.value
            await sample(.target, healthy: true)
            #expect(control.calls.compactMap(\.probe).count == 1)
            await sample(.transport, healthy: false)
            await sample(.authentication, healthy: true)
            #expect(control.calls.compactMap(\.probe).count == 2)
        }
    }

    @Test func anotherConsoleCanRevokePeriodicChecksWithoutRestartingTheListener() async throws {
        try await LifecycleTests().withFixture { model, control in
            try #require(model.saveProbes(quick))
            model.start()
            await model.operation?.value
            model.setPeriodicProbe(seconds: 60)
            await model.periodicProbe.task?.value
            let owner = try #require(model.snapshot.instance)
            var other = try model.store.load()
            other.periodicProbeSeconds = nil
            _ = try model.store.save(other)
            model.networkEnvironmentChanged()
            await model.networkUpdate?.value
            await model.periodicProbe.task?.value
            #expect(model.needsReload && model.snapshot.instance == owner)
            #expect(model.periodicProbe.result == nil && control.calls.compactMap(\.probe).count == 1)
        }
    }

    @Test func newTargetsAndFixedMappingsRequireTheirOwnOptIn() async throws {
        try await LifecycleTests().withFixture { model, control in
            try #require(model.saveProbes(quick))
            model.setPeriodicProbe(seconds: 120)
            #expect(try model.store.load().periodicProbeSeconds == 120)
            var edited = quick
            edited.connect.url = "https://other.test/"
            try #require(model.saveProbes(edited))
            #expect(try model.store.load().periodicProbeSeconds == nil)
            model.setPeriodicProbe(seconds: 30)
            var fixed = model.config
            fixed.proxy.fixedTarget = "db.test:5432"
            model.apply(fixed)
            model.start()
            await model.operation?.value
            #expect(model.record.periodicProbeSeconds == nil && !control.actions.contains(.probe))
            model.setPeriodicProbe(seconds: 60)
            await model.periodicProbe.task?.value
            let request = try #require(model.latestProbe.request)
            #expect(request.mode == .fixed && request.cases.map(\.protocol) == [.tcp])
            #expect(request.cases[0].url == nil && request.cases[0].expectedStatus == nil)
            #expect(model.latestProbe.passed == true && model.latestProbe.selectedResult?.stage == .target)
            model.setPeriodicProbe(seconds: nil)
            #expect(model.periodicProbe.result == nil)
            let reopened = AppModel(store: model.store, control: control)
            await reopened.bootstrap()
            #expect(reopened.record.periodicProbeSeconds == nil)
            #expect(control.calls.compactMap(\.probe).count == 1)
        }
    }

    @Test func backoffOnlyAcceleratesTemporaryFailuresAndResetsOnRecovery() async throws {
        var time = ContinuousClock.now
        let periodic = PeriodicProbe(now: { time })
        let config = Configuration(probes: quick)
        var ids = Set<String>()
        @MainActor func sample(after delay: Int, failure: ProbeStage? = .transport) async {
            time += .seconds(delay)
            periodic.checkIfDue(every: 60, config: config) { request, _ in
                #expect(ids.insert(request.probeID).inserted)
                let item = try #require(request.cases.first)
                let result = ProbeProgress(probeID: request.probeID, caseID: item.caseID, protocol: item.protocol,
                                           stage: failure ?? .response, outcome: failure == nil ? .succeeded : .failed,
                                           httpStatus: failure == nil ? 200 : nil, retryable: failure != nil)
                return ProbeResponse(probeID: request.probeID, results: [result])
            }
            await periodic.task?.value
        }
        await sample(after: 0)
        #expect(ids.count == 1 && periodic.result?.passed == false)
        for delay in [2, 5, 10, 60] {
            let count = ids.count
            await sample(after: delay - 1)
            #expect(ids.count == count)
            await sample(after: 1)
            #expect(ids.count == count + 1)
        }
        await sample(after: 60, failure: nil)
        #expect(periodic.result?.passed == true)
        await sample(after: 59, failure: .uu)
        #expect(periodic.result?.passed == true)
        await sample(after: 1, failure: .uu)
        #expect(periodic.result?.failure?.stage == .uu)
        await sample(after: 2, failure: .authentication)
        #expect(periodic.result?.failure?.stage == .authentication)
        await sample(after: 59, failure: .response)
        #expect(periodic.result?.failure?.stage == .authentication)
        await sample(after: 1, failure: .response)
        #expect(periodic.result?.failure?.stage == .response)
    }

    @Test func slowRoundsNeverOverlapAndMeasureFromCompletion() async throws {
        var time = ContinuousClock.now
        let periodic = PeriodicProbe(now: { time })
        let config = Configuration(probes: quick)
        let (entered, signal) = AsyncStream<Void>.makeStream()
        let (gate, release) = AsyncStream<Void>.makeStream()
        var calls = 0
        let run: ProbeRunner = { request, _ in
            calls += 1
            signal.finish()
            for await _ in gate {}
            let result = ProbeProgress(probeID: request.probeID, caseID: "connect", protocol: .connect,
                                       stage: .response, outcome: .succeeded, httpStatus: 200)
            return ProbeResponse(probeID: request.probeID, results: [result])
        }
        periodic.checkIfDue(every: 30, config: config, run: run)
        for await _ in entered {}
        time += .seconds(90)
        periodic.checkIfDue(every: 30, config: config, run: run)
        release.finish()
        await periodic.task?.value
        time += .seconds(29)
        periodic.checkIfDue(every: 30, config: config, run: run)
        await periodic.task?.value
        #expect(calls == 1)
        time += .seconds(1)
        periodic.checkIfDue(every: 30, config: config, run: run)
        await periodic.task?.value
        #expect(calls == 2)
    }

    @Test func schedulingWaitsForCancelledManualRequestsToDrain() async throws {
        try await LifecycleTests().withFixture { model, control in
            try #require(model.saveProbes(quick))
            model.start()
            await model.operation?.value
            let (entered, signal) = AsyncStream<Void>.makeStream()
            var release: CheckedContinuation<Void, Never>?
            control.onProbe = {
                await withCheckedContinuation { wait in
                    release = wait
                    signal.finish()
                }
            }
            model.runCheck()
            for await _ in entered {}
            model.probe.cancel()
            control.onProbe = nil
            model.setPeriodicProbe(seconds: 60)
            await model.syncStatus()
            #expect(model.periodicProbe.task == nil && control.calls.compactMap(\.probe).count == 1)
            release?.resume()
            while model.probe.awaitingCompletion { await Task.yield() }
            await model.syncStatus()
            await model.periodicProbe.task?.value
            let automatic = try #require(model.periodicProbe.result)
            #expect(automatic.passed == true && model.probe.cancelled)
            model.runCheck()
            while model.probe.awaitingCompletion || model.isRefreshing { await Task.yield() }
            #expect(model.latestProbe === model.probe && model.probe.passed == true)
            #expect(model.periodicProbe.result === automatic)
            #expect(control.calls.compactMap(\.probe).count == 3)
        }
    }

    @Test(arguments: [ProbeStage.target, .response])
    func earlySuccessOrUnexpectedStatusCannotPass(_ stage: ProbeStage) async throws {
        let request = try #require(ProbeRequest(quick))
        let check = await ProbeController.measure(request) { request, _ in
            let item = ProbeProgress(probeID: request.probeID, caseID: "connect", protocol: .connect,
                                     stage: stage, outcome: .succeeded, httpStatus: stage == .response ? 404 : 200)
            return ProbeResponse(probeID: request.probeID, results: [item])
        }
        #expect(check.resultUnavailable && check.passed == false)
    }

    @Test(arguments: ["disable", "stop", "manual", "network", "target"])
    func aLateReplyCannotRestoreAnObsoleteResult(action: String) async throws {
        try await LifecycleTests().withFixture { model, control in
            try #require(model.saveProbes(quick))
            model.start()
            await model.operation?.value
            let (entered, signal) = AsyncStream<Void>.makeStream()
            var release: CheckedContinuation<Void, Never>?
            control.onProbe = {
                await withCheckedContinuation { wait in
                    release = wait
                    signal.finish()
                }
            }
            model.setPeriodicProbe(seconds: 60)
            for await _ in entered {}
            defer { release?.resume() }
            control.onProbe = nil
            let running = try #require(model.periodicProbe.task)
            let old = try #require(control.calls.last?.probe?.probeID)
            #expect(model.canProbe && model.probe.idle && model.periodicProbe.result == nil)
            switch action {
            case "stop":
                model.requestStop()
                try await LifecycleTests().confirm(model)
            case "manual":
                model.runCheck()
                #expect(model.probe.isRunning)
            case "network":
                model.networkEnvironmentChanged()
                await model.networkUpdate?.value
            case "target":
                var options = quick
                options.connect.url += "/new"
                try #require(model.saveProbes(options))
            default:
                model.setPeriodicProbe(seconds: nil)
            }
            #expect(running.isCancelled)
            release?.resume()
            release = nil
            await running.value
            while model.probe.isRunning || model.isRefreshing { await Task.yield() }
            await model.syncStatus()
            await model.periodicProbe.task?.value
            #expect(model.latestProbe.request?.probeID != old)
            if action == "manual" {
                #expect(model.probe.passed == true && model.periodicProbe.result == nil)
            } else if action == "network" {
                #expect(model.periodicProbe.result?.passed == true && model.probe.idle)
            } else {
                #expect(model.latestProbe.request == nil && control.calls.compactMap(\.probe).count == 1)
            }
        }
    }
}
