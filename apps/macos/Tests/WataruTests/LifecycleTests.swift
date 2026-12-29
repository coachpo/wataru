import Foundation
import SwiftUI
import Testing
@testable import Wataru

@MainActor
final class SimulatedControl: DesktopControlling {
    var current = ServiceSnapshot(state: .absent)
    var calls: [ControlRequest] = []
    var preflightError: DesktopError?
    var onPreflight: (() async -> Void)?
    var onProbe: (() async throws -> Void)?
    var onAccess: (() async throws -> Void)?
    var acceptsFixed = true
    var acceptsRoute = true
    var failStart = false
    var failStop = false
    /// 内核认为这次更改必须重新监听的原因，默认按设置项判断。
    var restartReasons: [String]?
    var applyError: DesktopError?
    /// 1.x 的监管者不认识切换。
    var unknownApply = false
    private var running: KernelConfiguration?
    var onStart: (() async throws -> Void)?
    /// 入口已经改用新配置，回执还没有送达。
    var onApply: (() async throws -> Void)?
    /// 入口正在准备候选配置。
    var onPrepare: (() async throws -> Void)?
    var onStop: (() throws -> Void)?
    var onSnapshot: (() async throws -> Void)?
    var fileCheck: ((ControlRequest) async throws -> Void)?
    var actions: [ControlRequest.Action] { calls.map(\.action) }

    func call<T: Decodable & Sendable>(
        _ request: ControlRequest, using runtime: RuntimeConfig, progress: ProgressHandler?
    ) async throws -> T {
        calls.append(request)
        switch request.action {
        case .identity, .runtime:
            guard let fileCheck else { throw DesktopError.offline }
            try await fileCheck(request)
            if request.action == .runtime { return try #require(RuntimeInfo(version: "1.0.0") as? T) }
            return try #require(EmptyResponse() as? T)
        case .cloudflareLogin:
            guard let onAccess else { throw DesktopError.offline }
            try await onAccess()
            return try #require(EmptyResponse() as? T)
        case .networkChanged:
            guard request.expected == current.instance else { throw DesktopError.conflict }
            return try #require(EmptyResponse() as? T)
        case .preflight:
            await onPreflight?()
            if let preflightError { throw preflightError }
            var plan = RunPlan(for: try #require(request.config).configuration)
            if !acceptsFixed { plan.fixedTarget = nil }
            if !acceptsRoute { plan.routeID = "unrelated" }
            return try #require(plan as? T)
        case .apply:
            guard request.expected == current.instance, current.state == .listening else { throw DesktopError.conflict }
            if unknownApply { throw DesktopError(code: "ERR_ACTION", message: "未知监管操作") }
            let next = try #require(request.config).configuration
            if request.compare == true { return try #require(cost(of: next) as? T) }
            current.switching = .init(requestID: request.requestID, routeID: request.routeID ?? "")
            defer { current.switching = nil }
            try await onPrepare?()
            if let applyError { throw applyError }
            running = next
            current.requestID = request.requestID
            current.routeID = request.routeID
            current.configRevision = request.configRevision
            current.routeIDs = RunPlan(for: next).routes
            current.generation = (current.generation ?? 1) + 1
            current.switching = nil
            try await onApply?()
        case .checkRoute:
            guard request.expected == current.instance else { throw DesktopError.conflict }
            let route = try #require(request.config?.route(request.routeID))
            return try #require(RouteHealth(id: route.id, endpointID: route.endpointID, kind: route.kind.rawValue,
                                            state: "ready", checkedAt: "2026-12-29T00:00:00.000Z", latencyMs: 12,
                                            healthy: true) as? T)
        case .snapshot:
            let snapshot = current
            try await onSnapshot?()
            return try #require(snapshot as? T)
        case .stop:
            try onStop?()
            guard !failStop && current.instance == request.expected else { throw DesktopError.conflict }
            current = ServiceSnapshot(state: .absent)
        case .start:
            if failStart { throw DesktopError(code: "EADDRINUSE", message: "端口占用", field: "listenPort") }
            current = ServiceSnapshot(state: .listening, supervisorID: UUID().uuidString,
                                      runID: UUID().uuidString, requestID: request.requestID, routeID: request.routeID,
                                      configRevision: request.configRevision, boundAddress: "127.0.0.1",
                                      boundPort: request.config?.inbound.listenPort == 0 ? 49178 : request.config?.inbound.listenPort)
            running = request.config?.configuration
            current.routeIDs = running.map { RunPlan(for: $0).routes }
            current.generation = 1
            try await onStart?()
        case .probe:
            try await onProbe?()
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

    private func cost(of next: KernelConfiguration) -> ChangeCost {
        if let restartReasons { return ChangeCost(change: .restart, reasons: restartReasons) }
        guard let running else { return ChangeCost(change: .live) }
        let (old, new) = (running.inbound, next.inbound)
        var reasons: [String] = []
        if old.listenHost != new.listenHost { reasons.append("listenHost") }
        if old.listenPort != new.listenPort { reasons.append("listenPort") }
        if old.fixedTarget != new.fixedTarget { reasons.append("fixedTarget") }
        if old.maxConnections != new.maxConnections { reasons.append("maxConnections") }
        let extended = { (capture: KernelConfiguration.Capture) in capture.mode.usesNetworkExtension ? capture : nil }
        if extended(running.capture) != extended(next.capture) { reasons.append("capture") }
        guard reasons.isEmpty else { return ChangeCost(change: .restart, reasons: reasons) }
        return ChangeCost(change: running == next ? .none : .live)
    }
}

@MainActor
@Suite(.timeLimit(.minutes(1)))
struct LifecycleTests {
    func withFixture(_ body: (AppModel, SimulatedControl) async throws -> Void) async throws {
        let directory = FileManager.default.temporaryDirectory.appending(path: UUID().uuidString)
        defer { try? FileManager.default.removeItem(at: directory) }
        let store = ConfigStore(directory: directory)
        let endpoint = Endpoint(name: "出口", serverName: "exit.test", tokenFile: "/fixture/one")
        var config = Configuration(runtime: .init(corePath: "/fixture/wataru-core"))
        config.upsert(endpoint)
        config.upsert(Route(name: "同名线路", endpointID: endpoint.id, dialPort: "57725"))
        config.upsert(Route(name: "同名线路", endpointID: endpoint.id, dialPort: "40512"))
        _ = try store.save(ConfigRecord(current: config))
        let control = SimulatedControl()
        let model = AppModel(store: store, control: control)
        defer {
            control.onPreflight = nil
            control.onStart = nil
            control.onStop = nil
            control.onApply = nil
            control.onPrepare = nil
            control.onSnapshot = nil
            control.fileCheck = nil
            model.draftSave?.cancel()
            model.toastTimer?.cancel()
            model.probe.cancel()
            model.confirmation = nil
        }
        await model.bootstrap()
        try await body(model, control)
    }

    func confirm(_ model: AppModel, alternative: Bool = false) async throws {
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
            model.choose(.route(id: model.config.routes[1].id))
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

    @Test(arguments: [ServiceState.backoff, .starting, .listening])
    func cancellingAnUnclaimedStartRechecksItsRestartedOwner(state: ServiceState) async throws {
        try await withFixture { model, control in
            let saved = model.config
            var candidate = saved
            candidate.proxy.listenPort = "0"
            var restarted: Instance?
            control.onStart = {
                model.cancelStart()
                // 首轮成功回执已经发出，取消方的 stop 到达时监管者已进入退避或下一代。
                control.onStop = {
                    control.onStop = nil
                    control.current.state = state
                    control.current.restartCount = 1
                    if state != .backoff { control.current.runID = "restarted" }
                    restarted = control.current.instance
                }
            }
            model.submit(candidate, launch: true) { Issue.record("取消的启动不应提交") }
            await model.operation?.value
            if control.current.restarting {
                control.current.runID = "restarted"
                control.current.state = .listening
                await model.syncStatus()
            }
            let stops = control.calls.filter { $0.action == .stop }.compactMap(\.expected)
            #expect(stops.count == 2 && stops.last == restarted)
            #expect(control.current.state == .absent)
            #expect(model.snapshot.state == .absent && model.issue == nil)
            let stored = try model.store.load()
            #expect(stored.current == saved)
            #expect(stored.pending == nil)
        }
    }

    @Test func cancellingCannotStopAnUnrelatedSupervisor() async throws {
        try await withFixture { model, control in
            control.onStart = {
                model.cancelStart()
                control.onStop = {
                    control.onStop = nil
                    control.current.supervisorID = "unrelated"
                    control.current.requestID = "other"
                    control.current.runID = "different"
                }
            }
            model.start()
            await model.operation?.value
            #expect(control.actions.filter { $0 == .stop }.count == 1)
            #expect(control.current.state == .listening)
            #expect(model.snapshot.state == .unknown)
            let stored = try model.store.load()
            #expect(stored.configRevision == nil)
        }
    }

    @Test(arguments: [false, true], [false, true])
    func cancelledLaunchRetainsCleanupFailureAfterListenerDisappears(compensatingStop: Bool, lateExit: Bool) async throws {
        try await withFixture { model, control in
            let saved = model.config
            var candidate = saved
            candidate.proxy.listenPort = "0"
            let failure = DesktopError(code: "ERR_CLOUDFLARE_CLEANUP", message: "无法确认内置 cloudflared 已全部退出。")
            let failCleanup: () throws -> Void = {
                if !lateExit { control.current = ServiceSnapshot(state: .absent) }
                throw failure
            }
            control.onStart = {
                model.cancelStart()
                if !compensatingStop { try failCleanup() }
            }
            control.onStop = failCleanup
            model.submit(candidate, launch: true) { Issue.record("取消的启动不应提交") }
            await model.operation?.value
            #expect(model.feedbackMessage.contains(failure.message))
            if lateExit {
                try #require(model.recovery == .cancelledStart)
                control.current = ServiceSnapshot(state: .absent)
            }
            await model.syncStatus()
            #expect(model.snapshot.state == .absent && model.recovery == nil)
            #expect(model.issue?.contains(failure.message) == true && model.feedbackMessage.contains(failure.message))
            let stored = try model.store.load()
            #expect(stored.current == saved && stored.pending == nil)
            #expect(control.actions.filter { $0 == .stop }.count == (compensatingStop ? 1 : 0))
        }
    }

    @Test(arguments: [false, true])
    func cancellingDuringTheStatusRecheckPreservesTheLaunchFailure(failMark: Bool) async throws {
        try await withFixture { model, control in
            let failure = DesktopError(code: "ERR_CLOUDFLARE_CLEANUP", message: "无法确认内置 cloudflared 已全部退出。")
            let lock = model.store.directory.appending(path: "config.lock")
            control.onStart = {
                control.current = ServiceSnapshot(state: .absent)
                throw failure
            }
            control.onSnapshot = {
                control.onSnapshot = nil
                try #require(model.canCancelStart && model.issue == failure.message)
                if failMark {
                    try FileManager.default.removeItem(at: lock)
                    try FileManager.default.createDirectory(at: lock, withIntermediateDirectories: false)
                }
                model.cancelStart()
            }
            model.start()
            await model.operation?.value
            if failMark {
                #expect(model.feedbackMessage.contains("重试保存") && model.feedbackMessage.contains(failure.message))
                try FileManager.default.removeItem(at: lock)
                try #require(model.saveCancellationIfNeeded())
                await model.syncStatus()
            }
            #expect(model.snapshot.state == .absent && model.recovery == nil)
            #expect(model.issue == failure.message && model.feedbackMessage == failure.message)
            #expect(try model.store.load().pending == nil)
            #expect(control.actions.filter { $0 == .start }.count == 1 && !control.actions.contains(.stop))
        }
    }

    @Test(arguments: [false, true])
    func retryingCancellationStorageDoesNotDismissTheCleanupFailure(failMark: Bool) async throws {
        try await withFixture { model, control in
            let files = FileManager.default
            let lock = model.store.directory.appending(path: "config.lock")
            let failure = DesktopError(code: "ERR_CLOUDFLARE_CLEANUP", message: "无法确认内置 cloudflared 已全部退出。")
            control.onStart = {
                if !failMark { model.cancelStart() }
                try files.removeItem(at: lock)
                try files.createDirectory(at: lock, withIntermediateDirectories: false)
                if failMark { model.cancelStart() }
                control.current = ServiceSnapshot(state: .absent)
                throw failure
            }
            model.start()
            await model.operation?.value
            try #require(model.saveFailed && model.snapshot.state == .absent && model.recovery == .cancelledStart)
            #expect(model.feedbackMessage.contains("重试保存") && model.feedbackMessage.contains(failure.message))
            if failMark { #expect(!model.saveCancellationIfNeeded()) } else { model.abandonChange() }
            #expect(model.feedbackMessage.contains("重试保存") && model.feedbackMessage.contains(failure.message))
            try files.removeItem(at: lock)
            if failMark {
                try #require(model.saveCancellationIfNeeded())
                await model.syncStatus()
            } else {
                model.abandonChange()
            }
            #expect(!model.saveFailed && model.recovery == nil)
            #expect(try model.store.load().pending == nil)
            #expect(!model.feedbackMessage.contains("重试保存") && model.feedbackMessage.contains(failure.message))
            #expect(!control.actions.contains(.stop))
        }
    }

    @Test(arguments: ["preferences", "replacement", "failedReload"])
    func reloadingAfterCancellationConflictPreservesCleanupFailureAndConcurrentSave(path: String) async throws {
        try await withFixture { model, control in
            let failure = DesktopError(code: "ERR_CLOUDFLARE_CLEANUP", message: "无法确认内置 cloudflared 已全部退出。")
            var other = model.config
            other.preferences.showMenuBar.toggle()
            let replaced = path == "replacement"
            let replacement = PendingChange(phase: .starting, config: other)
            control.onStart = { model.cancelStart() }
            control.onStop = {
                var concurrent = try model.store.load()
                try #require(concurrent.pending?.phase == .cancelling)
                concurrent.current = other
                if replaced { concurrent.pending = replacement }
                _ = try model.store.save(concurrent)
                control.current = ServiceSnapshot(state: .absent)
                throw failure
            }
            model.start()
            await model.operation?.value
            try #require(model.snapshot.state == .absent && model.recovery == .cancelledStart && model.needsReload)
            #expect(model.feedbackMessage.contains("重新载入") && model.feedbackMessage.contains(failure.message))
            let beforeReload = try model.store.load()
            #expect(beforeReload.current == other && beforeReload.pending?.phase == (replaced ? .starting : .cancelling))

            if path == "failedReload" {
                let file = model.store.directory.appending(path: "config.json")
                let saved = try Data(contentsOf: file)
                try Data("{".utf8).write(to: file)
                model.reload()
                #expect(model.loadFailed && model.feedbackMessage.contains(failure.message))
                try saved.write(to: file)
            }
            model.reload()
            while model.snapshot.state == .loading || model.isRefreshing { await Task.yield() }
            #expect(!model.needsReload && !model.saveFailed && !model.loadFailed && model.snapshot.state == .absent)
            #expect(model.feedbackMessage.contains(failure.message) && !model.feedbackMessage.contains("重新载入"))
            let saved = try model.store.load()
            #expect(saved.current == other && saved.pending == (replaced ? replacement : nil))
            if replaced { #expect(saved == beforeReload) }
            #expect(control.actions.filter { $0 == .start }.count == 1)
            #expect(control.actions.filter { $0 == .stop }.count == 1)
        }
    }

    @Test func unknownCancellationIsNotReplayedOrCommittedOnReopen() async throws {
        try await withFixture { model, control in
            let saved = model.config
            var candidate = saved
            candidate.proxy.listenPort = "0"
            control.onStart = {
                model.cancelStart()
                control.onStop = { throw DesktopError.offline }
            }
            model.submit(candidate, launch: true) { Issue.record("取消的启动不应提交") }
            await model.operation?.value
            control.onStop = nil
            let reopened = AppModel(store: model.store, control: control)
            await reopened.bootstrap()
            #expect(reopened.snapshot.state == .listening)
            #expect(!reopened.canProbe && !reopened.canEdit)
            #expect(reopened.config == candidate)
            #expect(reopened.feedbackMessage.contains("取消") && reopened.feedbackMessage.contains("未写回"))
            #expect(control.actions.filter { $0 == .stop }.count == 1)
            #expect(try model.store.load().current == saved)
            reopened.requestStop()
            try await confirm(reopened)
            #expect(control.current.state == .absent)
            #expect(try model.store.load().pending == nil)
            #expect(try model.store.load().current == saved)
        }
    }

    @Test func cancellationSurvivesAConcurrentSaveOfTheSameRequest() async throws {
        try await withFixture { model, control in
            let original = model.config
            var candidate = original
            candidate.proxy.listenPort = "0"
            control.onStart = {
                var other = try model.store.load()
                other.current.preferences.keepRunningOnQuit = false
                other.pending?.config.preferences.keepRunningOnQuit = false
                _ = try model.store.save(other)
                model.cancelStart()
                control.onStop = { throw DesktopError.offline }
            }
            model.submit(candidate, launch: true) { Issue.record("取消的启动不应提交") }
            await model.operation?.value
            control.onStop = nil
            let reopened = AppModel(store: model.store, control: control)
            await reopened.bootstrap()
            let stored = try model.store.load()
            #expect(stored.pending?.phase == .cancelling)
            #expect(stored.current.proxy == original.proxy)
            #expect(!stored.current.preferences.keepRunningOnQuit)
            #expect(reopened.snapshot.state == .listening && !reopened.canProbe)
            #expect(reopened.recovery == .cancelledStart)
            #expect(control.actions.filter { $0 == .stop }.count == 1)
            reopened.requestStop()
            try await confirm(reopened)
            #expect(try model.store.load().pending == nil)
            #expect(try model.store.load().current.proxy == original.proxy)
        }
    }

    @Test(arguments: ["quit", "stopAndQuit", "reload", "refresh", "unknown"])
    func failedCancellationWriteCannotReviveTheLaunch(action: String) async throws {
        try await withFixture { model, control in
            let original = model.config
            var candidate = original
            candidate.proxy.listenPort = "0"
            let lock = model.store.directory.appending(path: "config.lock")
            var quit = false
            model.quitApplication = { quit = true }
            control.onStart = {
                // 不改变配置版本，只让记录取消的写入失败。之后停止结果也无法确认。
                try FileManager.default.removeItem(at: lock)
                try FileManager.default.createDirectory(at: lock, withIntermediateDirectories: false)
                model.cancelStart()
                control.onStop = { throw DesktopError.offline }
                if action == "unknown" { control.onSnapshot = { throw DesktopError.conflict } }
            }
            model.submit(candidate, launch: true) { Issue.record("取消的启动不应提交") }
            await model.operation?.value
            control.onStop = nil
            try #require(try model.store.load().pending?.phase == .starting)
            try #require(model.snapshot.state == (action == "unknown" ? .unknown : .listening))
            #expect(model.saveFailed && !model.canProbe)
            #expect(model.feedbackMessage.contains("取消") && model.feedbackMessage.contains("重试保存"))

            // 重载不能用磁盘上的 starting 覆盖尚未写入的取消；保持服务退出也不能丢失它。
            model.reload()
            #expect(model.record.pending?.phase == .cancelling)
            model.requestQuit()
            try await confirm(model)
            #expect(!quit)
            #expect(control.actions.filter { $0 == .stop }.count == 1)

            try FileManager.default.removeItem(at: lock)
            var other = try model.store.load()
            other.current.preferences.showMenuBar = false
            other.pending?.config.preferences.showMenuBar = false
            _ = try model.store.save(other)
            switch action {
            case "reload":
                model.reload()
            case "refresh":
                model.refresh()
            default:
                model.requestQuit()
                try await confirm(model, alternative: action == "stopAndQuit")
                #expect(quit)
            }
            control.onSnapshot = nil
            let reopened = AppModel(store: model.store, control: control)
            await reopened.bootstrap()
            let disk = try model.store.load()
            #expect(disk.current.proxy == original.proxy)
            #expect(!disk.current.preferences.showMenuBar)
            #expect(!reopened.canProbe)
            #expect(control.actions.filter { $0 == .start }.count == 1)
            if action == "stopAndQuit" {
                #expect(control.actions.filter { $0 == .stop }.count == 2)
                #expect(reopened.snapshot.state == .absent && disk.pending == nil)
            } else {
                #expect(control.actions.filter { $0 == .stop }.count == 1)
                #expect(disk.pending?.phase == .cancelling)
                #expect(reopened.recovery == .cancelledStart)
                #expect(reopened.snapshot.state == .listening)
            }
        }
    }

    @Test func delayedCancellationWriteDoesNotReplaceANewerLaunch() async throws {
        try await withFixture { model, control in
            let lock = model.store.directory.appending(path: "config.lock")
            control.onStart = {
                try FileManager.default.removeItem(at: lock)
                try FileManager.default.createDirectory(at: lock, withIntermediateDirectories: false)
                model.cancelStart()
                control.onStop = { throw DesktopError.offline }
            }
            model.start()
            await model.operation?.value
            try FileManager.default.removeItem(at: lock)
            var other = try model.store.load()
            other.pending = PendingChange(phase: .starting, config: other.current)
            let saved = try model.store.save(other)
            model.refresh()
            #expect(model.needsReload)
            model.reload()
            #expect(model.record == saved)
            #expect(!model.needsReload)
            #expect(try model.store.load() == saved)
            #expect(control.actions.filter { $0 == .stop }.count == 1)
        }
    }

    @Test func cancellationNeverOverwritesADifferentPendingLaunch() async throws {
        try await withFixture { model, control in
            let other = PendingChange(phase: .starting, config: model.config)
            control.onStart = {
                var next = try model.store.load()
                next.pending = other
                _ = try model.store.save(next)
                model.cancelStart()
            }
            model.start()
            await model.operation?.value
            let stored = try model.store.load()
            #expect(stored.pending == other)
            #expect(model.needsReload)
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

    @Test func reloadRetiresTheOldProbeAndResamplesEvenWithAReadInFlight() async throws {
        try await withFixture { model, control in
            var options = model.config.probes
            options.connect.url = "https://old.test/"
            #expect(model.saveProbes(options))
            model.start()
            await model.operation?.value
            model.runCheck()
            while model.probe.isRunning || model.isRefreshing { await Task.yield() }
            #expect(model.probe.passed == true)

            var updated = try model.store.load()
            updated.current.probes.connect.url = "https://new.test/"
            _ = try model.store.save(updated)
            #expect(!model.persist(model.record))
            #expect(model.needsReload)

            let (reads, gate) = AsyncStream<CheckedContinuation<Void, Never>>.makeStream()
            var requests = reads.makeAsyncIterator()
            control.onSnapshot = {
                await withCheckedContinuation { wait in gate.yield(wait) }
            }
            let old = Task { await model.syncStatus() }
            let previous = await requests.next()
            control.current.seq += 1
            model.reload()
            #expect(model.config.probes == updated.current.probes)
            #expect(model.probe.request == nil && model.probe.passed == nil)
            #expect(model.snapshot.state == .loading)
            #expect(!model.canProbe && !model.canEdit && model.address == nil)

            let current = await requests.next()
            control.onSnapshot = nil
            previous?.resume()
            await old.value
            #expect(model.isRefreshing && model.snapshot.state == .loading)
            current?.resume()
            while model.isRefreshing { await Task.yield() }
            #expect(model.snapshot == control.current)
            #expect(model.probe.passed == nil)
            #expect(control.actions.filter { $0 == .probe }.count == 1)
        }
    }

    @Test(arguments: [false, true])
    func samplingBreakRejectsPendingRatesAndDoesNotRepeatTheCheck(networkChanged: Bool) async throws {
        try await withFixture { model, control in
            func sample(_ seq: Int) -> Metrics {
                Metrics(seq: seq, sampleTimeMs: seq * 1_000, upBytes: seq * 10, downBytes: seq * 20,
                        activeCount: 0, tunnels: [])
            }
            var config = model.config
            config.proxy.fixedTarget = "db.test:5432"
            model.apply(config)
            model.start()
            await model.operation?.value
            control.current.metrics = sample(1)
            model.runCheck()
            // 等检查结束触发的异步刷新真正交付，下一次门控才只会命中暂停前的采样。
            while model.probe.isRunning || model.activity.frame.metrics != sample(1) { await Task.yield() }
            #expect(model.probe.passed == true)
            control.current.metrics = sample(2)
            await model.syncStatus()
            #expect(model.activity.frame.rates.last?.upload == 10)
            let probeID = try #require(model.probe.request?.probeID)
            let (reads, gate) = AsyncStream<CheckedContinuation<Void, Never>>.makeStream()
            var requests = reads.makeAsyncIterator()
            control.onSnapshot = {
                await withCheckedContinuation { wait in gate.yield(wait) }
            }
            control.current.metrics = sample(3)
            let old = Task { await model.syncStatus() }
            let previous = await requests.next()
            control.onSnapshot = nil
            if networkChanged {
                model.networkEnvironmentChanged()
                #expect(model.probe.passed == nil)
            } else {
                model.resumeConnectionSampling()
                #expect(model.probe.passed == true)
                #expect(model.probe.request?.probeID == probeID)
            }
            #expect(model.activity.frame.metrics == sample(2))
            control.current.metrics = sample(4)
            previous?.resume()
            await old.value
            await model.syncStatus()
            while model.isRefreshing { await Task.yield() }
            #expect(model.activity.frame.metrics == sample(4))
            #expect(model.activity.frame.rates.last?.upload == nil)
            #expect(model.activity.frame.rates.last?.download == nil)
            control.current.metrics = sample(5)
            await model.syncStatus()
            #expect(model.activity.frame.rates.last?.download == 20)
            #expect(control.actions.filter { $0 == .probe }.count == 1)
        }
    }

    @Test(arguments: [false, true])
    func repairingFailedSwitchTargetsTheRejectedRouteAndIdentity(openEditor: Bool) async throws {
        try await withFixture { model, control in
            var config = model.config
            let other = Endpoint(name: "另一出口", serverName: "other.test", tokenFile: "/fixture/removed")
            config.upsert(other)
            config.routes[1].endpointID = other.id
            let route = config.routes[1]
            model.apply(config)
            model.start()
            await model.operation?.value
            let owner = try #require(model.snapshot.instance)
            for field in ["tokenFile", "dialPort"] {
                model.navigate(.overview)
                if openEditor {
                    model.navigate(.routes)
                    model.editor = .route(config.routes[0])
                }
                control.preflightError = DesktopError(code: "ERR_CONFIG", message: "预检失败", field: field)
                model.choose(.route(id: route.id))
                await model.operation?.value
                #expect(model.offersConfigurationRepair)
                #expect(model.failedRouteID == route.id)
                #expect(model.formErrors[field] == "预检失败")
                model.repairConfiguration()
                #expect(model.editor == (field == "tokenFile" ? .endpoint(other) : .route(route)))
                #expect(model.browsedEndpointID == other.id)
                #expect(model.formErrors[field] == "预检失败")
                model.editor = nil
                model.editor = .endpoint(config.endpoints[0])
                #expect(model.formErrors.isEmpty)
                #expect(model.issue == nil)
                #expect(model.snapshot.instance == owner)
                #expect(model.config == config)
                #expect(!control.actions.contains(.stop))
            }
        }
    }

    @Test func externalPreflightFailureDoesNotLockAnUnrelatedDraft() async throws {
        try await withFixture { model, control in
            model.start()
            await model.operation?.value
            let original = try #require(model.snapshot.instance)
            model.page = .settings
            model.settingsTab = .proxy
            model.dirty = true
            var candidate = model.config
            candidate.proxy.listenPort = "0"
            for field in ["corePath", "tokenFile"] {
                control.preflightError = nil
                model.apply(candidate)
                await model.operation?.value
                control.preflightError = DesktopError(code: "ERR_CONFIG", message: "文件不可用", field: field)
                try await confirm(model)
                #expect(model.issue == "文件不可用")
                #expect(model.formErrors.isEmpty)
                #expect(model.dirty && model.snapshot.instance == original)
                #expect(!control.actions.contains(.stop))
            }
            control.preflightError = nil
            model.apply(candidate)
            await model.operation?.value
            try await confirm(model)
            #expect(model.config.proxy.listenPort == "0")
            #expect(!model.dirty && model.issue == nil)
            #expect(control.actions.filter { $0 == .stop }.count == 1)
        }
    }

    @Test(arguments: [true, false])
    func savedStartFailureDoesNotInvalidateAnIndependentEdit(listener: Bool) async throws {
        try await withFixture { model, control in
            let saved = model.config
            if listener {
                model.page = .settings
                model.settingsTab = .proxy
                control.failStart = true
            } else {
                model.page = .routes
                model.editor = .endpoint(try #require(saved.selectedEndpoint))
                control.preflightError = DesktopError(code: "ERR_CONFIG", message: "凭据不可用", field: "tokenFile")
            }
            model.dirty = true
            model.formErrors = listener ? [:] : ["name": "出口名称未填完"]
            let errors = model.formErrors
            model.start()
            await model.operation?.value
            #expect(model.snapshot.state == .absent && model.canEdit)
            #expect(model.dirty && model.formErrors == errors)
            #expect(model.issue?.contains(listener ? "端口占用" : "凭据不可用") == true)
            #expect(model.issue?.contains("已保存") == true)
            #expect(try model.store.load().current == saved)
            model.navigate(.logs)
            #expect(model.confirmation?.destructive == true)
        }
    }

    @Test func windowCloseCannotDiscardAnInFlightEdit() async throws {
        try await withFixture { model, control in
            model.start()
            await model.operation?.value
            var candidate = model.config
            candidate.proxy.listenPort = "0"
            model.dirty = true
            model.page = .settings
            model.settingsTab = .proxy
            var closed = false
            model.apply(candidate)
            model.guardChanges { closed = true }
            #expect(model.confirmation == nil && !closed)
            await model.operation?.value
            try #require(model.confirmation?.action == "保存并重启")
            control.onStart = {
                model.guardChanges { closed = true }
                #expect(model.confirmation == nil && !closed)
                #expect(model.dirty)
            }
            try await confirm(model)
            #expect(model.confirmation == nil && !closed)
            #expect(model.config == candidate && !model.dirty)
            model.guardChanges { closed = true }
            #expect(closed)
        }
    }

    @Test(arguments: [ServiceState.unknown, .backoff, .starting], ["close", "navigate", "quit", "reload"])
    func submittedEditWithLostReceiptCannotBeOfferedForDiscard(state: ServiceState, action: String) async throws {
        try await withFixture { model, control in
            model.start()
            await model.operation?.value
            let original = model.config
            var candidate = original
            candidate.proxy.fixedTarget = "localhost:8080"
            model.page = .settings
            model.settingsTab = .proxy
            model.dirty = true
            control.onStart = {
                // 监管者已认领这次启动，但回执未送达。重新查询也暂时不能确认监听。
                if state == .unknown {
                    control.onSnapshot = { throw DesktopError.conflict }
                } else {
                    control.current.state = state
                    control.current.restartCount = 1
                }
                throw DesktopError.offline
            }
            model.apply(candidate)
            await model.operation?.value
            try await confirm(model)
            try #require(!model.busy && model.snapshot.state == state)
            let pending = try #require(model.record.pending)
            try #require(pending.phase == .starting && pending.requestID == control.current.requestID)
            var left = false
            switch action {
            case "close":
                model.guardChanges { left = true }
                #expect(left && model.confirmation == nil)
            case "navigate":
                model.navigate(.logs)
                #expect(model.page == .logs && model.confirmation == nil)
            case "reload":
                model.reload()
                #expect(model.confirmation == nil)
            default:
                model.quitApplication = { left = true }
                model.requestQuit()
                try #require(model.confirmation?.title == "退出控制台？")
                try await confirm(model)
                #expect(left)
            }
            let stored = try model.store.load()
            #expect(stored.current == original && stored.pending == pending)
            control.onSnapshot = nil
            control.current.state = .listening
            let next = action == "quit" ? AppModel(store: model.store, control: control) : model
            if action == "quit" { await next.bootstrap() } else { await next.syncStatus() }
            let recovered = try model.store.load()
            #expect(recovered.pending == nil && recovered.current == candidate)
            #expect(!next.dirty && next.canProbe)
            #expect(control.actions.filter { $0 == .start }.count == 2)
            #expect(control.actions.filter { $0 == .stop }.count == 1)
        }
    }

    @Test(arguments: [false, true])
    func lostReceiptKeepsUnsubmittedInputProtected(savedStart: Bool) async throws {
        try await withFixture { model, control in
            if !savedStart {
                model.start()
                await model.operation?.value
            }
            model.page = .settings
            model.settingsTab = .proxy
            model.dirty = true
            control.onStart = {
                if savedStart { control.onSnapshot = { throw DesktopError.conflict } }
                else { control.current = ServiceSnapshot(state: .absent) }
                throw DesktopError.offline
            }
            if savedStart { model.start() }
            else {
                var candidate = model.config
                candidate.proxy.listenPort = "0"
                model.apply(candidate)
            }
            await model.operation?.value
            if !savedStart { try await confirm(model) }
            try #require(model.snapshot.state == (savedStart ? .unknown : .absent))
            model.navigate(.logs)
            #expect(model.confirmation?.destructive == true)
            model.confirmation = nil
            if !savedStart {
                try #require(model.recovery == .candidate)
                model.editCandidate()
                #expect(model.record.pending == nil && model.config.proxy.listenPort == "57724")
            }
            #expect(model.page == .settings && model.dirty)
        }
    }

    @Test func restartingRevalidatesAndAbortsBeforeStopping() async throws {
        try await withFixture { model, control in
            model.start()
            await model.operation?.value
            let live = try #require(model.snapshot.instance)
            var candidate = model.config
            candidate.proxy.listenPort = "40600"
            model.apply(candidate)
            await model.operation?.value
            let prompt = try #require(model.confirmation)
            #expect(prompt.detail.contains("57724") && prompt.detail.contains("40600"))
            control.preflightError = DesktopError(code: "ERR_CONFIG", message: "凭据已被移走", field: "tokenFile")
            try await confirm(model)
            #expect(!control.actions.contains(.stop))
            #expect(model.issue == "凭据已被移走")
            #expect(model.snapshot.instance == live)
            #expect(try model.store.load().pending == nil)
            control.preflightError = nil
            model.apply(candidate)
            await model.operation?.value
            control.failStop = true
            try await confirm(model)
            #expect(model.recovery == .previousRunning)
            #expect(control.actions.filter { $0 == .start }.count == 1)
            #expect(model.snapshot.instance == live)
        }
    }

    @Test(arguments: [true, false], [true, false])
    func pendingListenerProtectsOnlyTheEditorItWillReplace(endpoint: Bool, submitted: Bool) async throws {
        try await withFixture { model, control in
            if submitted {
                model.start()
                await model.operation?.value
            }
            let route = try #require(model.config.selectedRoute)
            let identity = try #require(model.config.selectedEndpoint)
            model.page = .routes
            model.editor = endpoint ? .endpoint(identity) : .route(route)
            model.dirty = true
            let lock = model.store.directory.appending(path: "config.lock")
            control.onStart = {
                try FileManager.default.removeItem(at: lock)
                try FileManager.default.createDirectory(at: lock, withIntermediateDirectories: false)
            }
            control.onApply = control.onStart
            var candidate = model.config
            if submitted {
                if endpoint { candidate.endpoints[0].serverName = "new.test" }
                else { candidate.routes[0].dialPort = "40005" }
                model.apply(candidate) { model.editor = nil }
                await model.operation?.value
                #expect(model.confirmation == nil)
            } else {
                model.start()
                await model.operation?.value
            }
            try #require(model.recovery == .writeBack && model.saveFailed)
            var closed = false
            model.guardChanges { closed = true }
            #expect(closed == submitted)
            #expect((model.confirmation?.destructive == true) == !submitted)
            model.confirmation = nil
            try FileManager.default.removeItem(at: lock)
            control.onStart = nil
            control.current.state = .backoff
            await model.syncStatus()

            _ = NSApplication.shared
            let view = NSHostingView(rootView: ConsoleRoot().environment(model))
            let window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 960, height: 680),
                                  styleMask: .borderless, backing: .buffered, defer: false)
            window.contentView = view
            defer { window.contentView = nil }
            view.layoutSubtreeIfNeeded()
            @MainActor func inputs(_ node: NSView) -> [NSTextField] {
                if let field = node as? NSTextField, field.isEditable { return [field] }
                return node.subviews.flatMap { inputs($0) }
            }
            let fields = inputs(view)
            try #require(!fields.isEmpty)
            #expect(fields.allSatisfy { $0.isEnabled == !submitted })
            if !submitted {
                let name = try #require(fields.first { $0.stringValue == (endpoint ? identity.name : route.name) })
                name.stringValue = "独立编辑"
                NotificationCenter.default.post(name: NSControl.textDidChangeNotification, object: name)
                view.layoutSubtreeIfNeeded()
            }
            control.current.state = .listening
            control.current.runID = "restarted"
            await model.syncStatus()
            try #require(model.recovery == .writeBack)
            try #require(model.commitCandidate())
            view.layoutSubtreeIfNeeded()
            #expect(try model.store.load().current == candidate)
            #expect((model.editor == nil) == submitted)
            #expect(model.dirty == !submitted)
            if !submitted { #expect(inputs(view).contains { $0.stringValue == "独立编辑" }) }
        }
    }

    @Test(arguments: [true, false])
    func routeSwitchProgressUsesTheRequestedEntryWithoutPromotingIt(fixed: Bool) async throws {
        try await withFixture { model, control in
            var original = model.config
            if !fixed { original.proxy.fixedTarget = "localhost:8080" }
            model.apply(original)
            model.start()
            await model.operation?.value
            var candidate = original
            candidate.proxy.fixedTarget = fixed ? "localhost:8080" : nil
            control.onStop = { #expect(model.serviceTitle.contains(original.proxy.entryName)) }
            control.onStart = {
                #expect(model.serviceTitle.contains(candidate.proxy.entryName))
                #expect(model.config == original)
                let saved = try model.store.load()
                #expect(saved.current == original)
                #expect(!model.canProbe && model.address == nil)
            }
            model.apply(candidate)
            await model.operation?.value
            try await confirm(model)
            #expect(model.snapshot.state == .listening)
            #expect(model.config == candidate)
        }
    }

    @Test(arguments: ["?filter[name]=a", "?id[1-3]=1", "?q={a,b}"])
    func copiedCheckCommandRequestsOnlyTheLiteralURL(query: String) throws {
        let target = ProbeTarget(url: "https://target.test/" + query)
        let command = try #require(CopyKind.curl.text(address: "[::1]:57724", target: target))
        #expect(command.contains(" --globoff "))
        #expect(command.hasSuffix(" -- '" + target.url + "'"))
    }

    @Test(arguments: [true, false])
    func discardingAnAppliedCandidateResetsItsMountedEditor(endpoint: Bool) async throws {
        try await withFixture { model, control in
            model.start()
            await model.operation?.value
            let current = model.config
            model.page = .routes
            model.editor = endpoint ? .endpoint(current.endpoints[0]) : .route(current.routes[0])
            _ = NSApplication.shared
            let view = NSHostingView(rootView: ConsoleRoot().environment(model))
            let window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 960, height: 680),
                                  styleMask: .borderless, backing: .buffered, defer: false)
            window.contentView = view
            defer { window.contentView = nil }
            @MainActor func values(_ node: NSView) -> [NSTextField] {
                if let field = node as? NSTextField, field.isEditable { return [field] }
                return node.subviews.flatMap { values($0) }
            }
            view.layoutSubtreeIfNeeded()
            let old = endpoint ? current.endpoints[0].serverName : current.routes[0].dialPort
            let changed = endpoint ? "new.test" : "40005"
            let input = try #require(values(view).first { $0.stringValue == old })
            input.stringValue = changed
            NotificationCenter.default.post(name: NSControl.textDidChangeNotification, object: input)
            view.layoutSubtreeIfNeeded()
            try #require(model.dirty)
            var candidate = current
            if endpoint { candidate.endpoints[0].serverName = changed }
            else { candidate.routes[0].dialPort = changed }
            let lock = model.store.directory.appending(path: "config.lock")
            control.onApply = {
                try FileManager.default.removeItem(at: lock)
                try FileManager.default.createDirectory(at: lock, withIntermediateDirectories: false)
            }
            model.apply(candidate) { model.editor = nil }
            await model.operation?.value
            try #require(model.recovery == .writeBack && !model.dirty)
            try FileManager.default.removeItem(at: lock)
            model.requestStop()
            try await confirm(model)
            try #require(model.recovery == .candidate)
            model.abandonChange()
            view.layoutSubtreeIfNeeded()
            #expect(try model.store.load().current == current)
            #expect(model.recovery == nil && !model.dirty)
            #expect(values(view).contains { $0.isEnabled && $0.stringValue == old })
            #expect(!values(view).contains { $0.stringValue == changed })
        }
    }

    @Test(arguments: [true, false])
    func cancellationKeepsConcurrentWizardEdits(quit: Bool) async throws {
        try await withFixture { model, control in
            model.showWizard = true
            model.wizard = WizardDraft(step: 3, runtime: model.config.runtime, endpoint: model.config.endpoints[0],
                                       route: model.config.routes[0], proxy: ProxyConfig(fixedTarget: "localhost:8080"))
            control.onStart = {
                var other = try model.store.load()
                other.wizard?.endpoint.name = "别处已保存"
                _ = try model.store.save(other)
                model.cancelStart()
            }
            model.launchWizard(check: true)
            await model.operation?.value
            try #require(model.snapshot.state == .absent && model.record.pending == nil)
            try #require(try model.store.load().wizard?.endpoint.name == "别处已保存")
            #expect(model.wizard.endpoint.name == "别处已保存")
            if quit { model.requestQuit() } else { model.deferWizard() }
            #expect(try model.store.load().wizard?.endpoint.name == "别处已保存")
            #expect(control.actions.filter { $0 == .stop }.count == 1)
        }
    }

    @Test func delayedCancellationDoesNotAcceptAConcurrentDraftAsItsOwnBaseline() async throws {
        try await withFixture { model, control in
            let lock = model.store.directory.appending(path: "config.lock")
            model.showWizard = true
            model.wizard = WizardDraft(step: 3, runtime: model.config.runtime, endpoint: model.config.endpoints[0],
                                       route: model.config.routes[0], proxy: ProxyConfig(fixedTarget: "localhost:8080"))
            control.onStart = {
                try FileManager.default.removeItem(at: lock)
                try FileManager.default.createDirectory(at: lock, withIntermediateDirectories: false)
                model.cancelStart()
                control.onStop = { throw DesktopError.offline }
                control.onSnapshot = { throw DesktopError.conflict }
            }
            model.launchWizard(check: true)
            await model.operation?.value
            try #require(model.snapshot.state == .unknown)
            model.wizard.endpoint.name = "本机尚未保存"
            try FileManager.default.removeItem(at: lock)
            var other = try model.store.load()
            other.wizard?.endpoint.name = "其他窗口"
            _ = try model.store.save(other)
            model.refresh()
            #expect(!model.persistWizard() && model.needsReload)
            #expect(model.wizard.endpoint.name == "本机尚未保存")
            let disk = try model.store.load()
            #expect(disk.pending?.phase == .cancelling)
            #expect(disk.wizard?.endpoint.name == "其他窗口")
        }
    }

    @Test(arguments: [false, true])
    func quitWaitFeedbackEndsWithTheOperation(loading: Bool) async throws {
        try await withFixture { model, control in
            var quit = false
            model.quitApplication = { quit = true }
            @MainActor func tryQuit() {
                model.requestQuit()
                #expect(!quit && model.confirmation == nil)
                #expect(model.toast != nil || model.issue != nil)
            }
            if loading {
                model.snapshot = ServiceSnapshot(state: .loading)
                tryQuit()
                await model.syncStatus()
            } else {
                model.start()
                await model.operation?.value
                control.onStop = { tryQuit() }
                model.requestStop()
                try await confirm(model)
            }
            #expect(!model.busy && model.snapshot.state == .absent)
            #expect(!quit && model.issue == nil && model.toast == nil)
            model.requestQuit()
            #expect(quit)
        }
    }

    @Test func copiedURLPreservesPercentEscapesAndEncodesNonASCIIOnce() throws {
        for (resource, expected) in [
            ("/é?v=红&k[1-3]=%23", "/%C3%A9?v=%E7%BA%A2&k[1-3]=%23"),
            ("/e\u{301}?字段=测试", "/e%CC%81?%E5%AD%97%E6%AE%B5=%E6%B5%8B%E8%AF%95"),
            ("/%C3%A9?色=蓝", "/%C3%A9?%E8%89%B2=%E8%93%9D")
        ] {
            let origin = "https://[::1]:8080"
            let target = ProbeTarget(url: origin + resource)
            let command = try #require(CopyKind.curl.text(address: "127.0.0.1:49178", target: target))
            #expect(command.contains(" --globoff "))
            #expect(command.hasSuffix(" -- '" + origin + expected + "'"))
        }
    }

    @Test func failedRestartRetainsAllOtherEditsOnExplicitRecovery() async throws {
        try await withFixture { model, control in
            var locked = model.config
            locked.routePolicy = .locked
            model.apply(locked)
            model.start()
            await model.operation?.value
            var latest = model.config
            latest.routes.removeLast()
            latest.upsert(Route(name: "新增", endpointID: latest.endpoints[0].id, dialPort: "40519"))
            latest.routes[0].name = "已改名"
            latest.preferences.showMenuBar = false
            latest.probes.connect.url = "https://example.test/a"
            model.apply(latest)
            await model.operation?.value
            #expect(model.confirmation == nil && model.config == latest && !model.busy)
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

    @Test(arguments: [true, false])
    func retryingWriteBackFinishesOnlyTheSubmittedEditor(submitted: Bool) async throws {
        try await withFixture { model, control in
            if submitted {
                model.start()
                await model.operation?.value
            }
            let route = try #require(model.config.selectedRoute)
            model.page = .routes
            model.editor = .route(route)
            model.dirty = true
            let lock = model.store.directory.appending(path: "config.lock")
            control.onStart = {
                // 就绪回执到达前让这份临时配置不可写，不改变版本。
                try FileManager.default.removeItem(at: lock)
                try FileManager.default.createDirectory(at: lock, withIntermediateDirectories: false)
            }
            control.onApply = control.onStart
            var candidate = model.config
            if submitted {
                candidate.routes[0].dialPort = "40005"
                model.apply(candidate) { model.editor = nil }
                await model.operation?.value
                #expect(model.confirmation == nil)
            } else {
                model.start()
                await model.operation?.value
            }
            control.onStart = nil
            try #require(model.recovery == .writeBack && !model.needsReload)
            let live = try #require(model.snapshot.instance)
            let calls = control.actions
            try FileManager.default.removeItem(at: lock)
            #expect(model.commitCandidate())
            #expect(model.recovery == nil && model.issue == nil)
            #expect(try model.store.load().current == candidate)
            #expect(model.snapshot.instance == live && control.actions == calls)
            #expect(model.editor == (submitted ? nil : .route(route)))
            #expect(model.dirty == !submitted)
            model.navigate(.logs)
            #expect((model.confirmation == nil) == submitted)
        }
    }

    @Test func retryOfSavedStartAfterStopDoesNotDiscardOpenDraft() async throws {
        try await withFixture { model, control in
            let route = try #require(model.config.selectedRoute)
            model.page = .routes
            model.editor = .route(route)
            model.dirty = true
            let lock = model.store.directory.appending(path: "config.lock")
            control.onStart = {
                try FileManager.default.removeItem(at: lock)
                try FileManager.default.createDirectory(at: lock, withIntermediateDirectories: false)
            }
            model.start()
            await model.operation?.value
            try #require(model.recovery == .writeBack)
            control.onStart = nil
            try FileManager.default.removeItem(at: lock)
            model.requestStop()
            try await confirm(model)
            try #require(model.recovery == .candidate)
            model.retryCandidate(restore: false)
            await model.operation?.value
            #expect(model.snapshot.state == .listening)
            #expect(model.page == .routes && model.editor == .route(route))
            #expect(model.dirty)
            model.navigate(.logs)
            #expect(model.confirmation?.destructive == true)
        }
    }

    @Test func reloadingAfterWizardConflictRequiresExplicitDiscard() async throws {
        try await withFixture { model, _ in
            model.showWizard = true
            model.wizard.endpoint.name = "磁盘草稿"
            try #require(model.persistWizard())
            var other = try model.store.load()
            other.current.preferences.showMenuBar = false
            _ = try model.store.save(other)
            model.wizard.endpoint.name = "未保存输入"
            try #require(!model.persistWizard() && model.needsReload)
            model.reload()
            #expect(model.confirmation?.destructive == true)
            model.confirmation = nil
            #expect(model.wizard.endpoint.name == "未保存输入")
            #expect(model.needsReload)
            model.reload()
            try await confirm(model)
            #expect(model.wizard.endpoint.name == "磁盘草稿")
            #expect(!model.needsReload && !model.config.preferences.showMenuBar)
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
            #expect(model.feedbackMessage.contains("重新载入"))
            #expect(!model.feedbackMessage.contains("重试保存"))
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

    @Test(arguments: [ServiceState.backoff, .starting, .unknown], [true, false])
    func deferredWizardWaitsForItsNewListenerBaseline(state: ServiceState, accepted: Bool) async throws {
        try await withFixture { model, control in
            var candidate = model.config
            candidate.proxy.listenPort = "51562"
            let change = PendingChange(phase: .starting, config: candidate)
            var draft = WizardDraft(step: 3, proxy: .init(fixedTarget: "localhost:8080"))
            draft.route.dialPort = "47000"
            draft.probes.connect.url = "https://target.test/independent"
            var next = model.record
            next.pending = change
            next.wizard = draft
            try #require(model.persist(next))
            control.current = ServiceSnapshot(state: state, restartCount: 1, supervisorID: "test",
                                              runID: "old", requestID: change.requestID,
                                              routeID: candidate.selectedRouteID, configRevision: change.configRevision)
            if state == .unknown { control.onSnapshot = { throw DesktopError.conflict } }
            await model.syncStatus()
            model.continueSetup()
            #expect(!model.showWizard && model.record.wizard == draft)
            control.onSnapshot = nil
            if accepted {
                control.current.state = .listening
                control.current.runID = "new"
                draft.proxy.listenPort = "51562"
            } else {
                control.current = ServiceSnapshot(state: .absent)
            }
            await model.syncStatus()
            if !accepted { model.abandonChange() }
            model.continueSetup()
            #expect(model.showWizard && model.wizard == draft)
            #expect(try model.store.load().wizard == draft)
            #expect(model.config.proxy.listenPort == draft.proxy.listenPort)
            #expect(control.actions.allSatisfy { $0 == .snapshot })
        }
    }

    @Test func startingTheSavedListenerDoesNotBlockAnIndependentWizardDuringBackoff() async throws {
        try await withFixture { model, control in
            let change = PendingChange(phase: .starting, config: model.config)
            var next = model.record
            next.pending = change
            next.wizard = WizardDraft(step: 2, endpoint: Endpoint(name: "独立出口"))
            try #require(model.persist(next))
            control.current = ServiceSnapshot(state: .backoff, restartCount: 1, supervisorID: "test",
                                              runID: "old", requestID: change.requestID,
                                              routeID: model.config.selectedRouteID, configRevision: change.configRevision)
            await model.syncStatus()
            model.continueSetup()
            #expect(model.showWizard && model.wizard == next.wizard)
        }
    }

    @Test(arguments: ["tokenFile", "caFile", "corePath", "dialHost", "dialPort"], [true, false])
    func restartRetiresOnlyErrorsInTheVerifiedScope(field: String, shared: Bool) async throws {
        try await withFixture { model, control in
            if !shared {
                var other = model.config
                let endpoint = Endpoint(name: "独立", serverName: "second.test", tokenFile: "/fixture/two")
                other.upsert(endpoint)
                other.routes[1].endpointID = endpoint.id
                model.apply(other)
            }
            let saved = model.config
            let candidate = saved.routes[1]
            model.start()
            await model.operation?.value
            let first = try #require(model.snapshot.runID)
            control.preflightError = DesktopError(code: "ERR_CONFIG", message: "预检失败", field: field)
            model.choose(.route(id: candidate.id))
            await model.operation?.value
            try #require(model.failedRouteID == candidate.id && model.formErrors[field] != nil)
            control.preflightError = nil
            model.repairConfiguration()
            let editor = model.editor
            // 断开又接回同一代，不表示重新验证过刚才失败的文件。
            model.ingest(ServiceSnapshot(state: .unknown))
            await model.syncStatus()
            #expect(model.snapshot.runID == first && model.formErrors[field] != nil)
            model.requestStop()
            try await confirm(model)
            try #require(model.snapshot.state == .absent)
            model.start()
            await model.operation?.value
            try #require(model.snapshot.state == .listening && model.snapshot.runID != first)
            let covered = field == "corePath" || (shared && (field == "tokenFile" || field == "caFile"))
            #expect(model.formErrors[field] == (covered ? nil : "预检失败"))
            #expect(model.failedRouteID == (covered ? nil : candidate.id))
            #expect(model.editor == editor && !model.dirty && model.config == saved)
        }
    }

    @Test(arguments: ["menu", "wizard", "advanced"])
    func failureToStopTheOldRuntimeNeverRejectsNewInputs(source: String) async throws {
        try await withFixture { model, control in
            model.start()
            await model.operation?.value
            let owner = try #require(model.snapshot.instance)
            var replacement = model.config
            replacement.runtime.corePath = "/fixture/replacement"
            control.onStop = { throw DesktopError(code: "ERR_CORE", message: "旧环境不可用", field: "corePath") }
            control.restartReasons = ["listenPort"]
            if source == "advanced" {
                model.page = .settings
                model.settingsTab = .advanced
                model.dirty = true
                model.apply(replacement)
            } else {
                model.wizard = WizardDraft(step: 3, runtime: replacement.runtime,
                                           endpoint: try #require(replacement.selectedEndpoint),
                                           route: replacement.routes[1], proxy: replacement.proxy)
                model.wizard.probes.connect.url = "https://target.test/"
                model.continueSetup()
                try #require(model.persistWizard())
                if source == "menu" { model.requestStop() }
                else { model.launchWizard(check: true) }
            }
            let draft = model.wizard
            await model.operation?.value
            try await confirm(model)
            #expect(model.issue?.contains("旧环境不可用") == true)
            #expect(model.formErrors.isEmpty && model.failedRouteID == nil)
            #expect(model.snapshot.instance == owner && control.actions.filter { $0 == .start }.count == 1)
            if source != "menu" {
                try #require(model.recovery == .previousRunning)
                model.abandonChange()
            }
            #expect(model.formErrors.isEmpty)
            if source == "advanced" {
                #expect(model.dirty && model.settingsTab == .advanced)
            } else {
                #expect(model.showWizard && model.wizard == draft)
                var restored = draft
                restored.runtime = model.store.runtime
                let stored = try model.store.load()
                #expect(stored.wizard == restored)
                #expect(stored.wizard?.runtime != replacement.runtime)
            }
        }
    }

    @Test func aLaterIOErrorCannotMakeAnOldVersionCurrent() async throws {
        try await withFixture { model, _ in
            model.continueSetup()
            model.wizard.endpoint.name = "已保存"
            try #require(model.persistWizard())
            let original = model.wizard
            var other = try model.store.load()
            other.current.preferences.keepRunningOnQuit.toggle()
            let changed = try model.store.save(other)
            model.wizard.endpoint.name = "本机输入"
            try #require(!model.persistWizard() && model.needsReload)
            let lock = model.store.directory.appending(path: "config.lock")
            try FileManager.default.removeItem(at: lock)
            try FileManager.default.createDirectory(at: lock, withIntermediateDirectories: false)
            model.wizard.endpoint.name = "再次输入"
            try #require(!model.persistWizard())
            #expect(model.needsReload)
            try FileManager.default.removeItem(at: lock)
            model.wizard = original
            model.deferWizard()
            #expect(model.needsReload && model.saveFailed && !model.canEdit)
            #expect(try model.store.load() == changed)
            model.reload()
            #expect(model.record == changed && !model.needsReload && !model.saveFailed)
        }
    }

    @Test func stopUsesTheRunningEnvironmentNotAnIndependentDraft() async throws {
        try await withFixture { model, control in
            model.start()
            await model.operation?.value
            model.page = .settings
            model.settingsTab = .advanced
            model.dirty = true
            control.onStop = { throw DesktopError(code: "ERR_CORE", message: "原路径不可用", field: "corePath") }
            model.requestStop()
            try await confirm(model)
            #expect(model.snapshot.state == .listening && model.dirty)
            #expect(model.issue?.contains("原路径不可用") == true)
            #expect(model.formErrors.isEmpty)
            control.onStop = nil
            model.requestStop()
            try await confirm(model)
            #expect(model.snapshot.state == .absent && model.dirty)
            #expect(model.formErrors.isEmpty)
        }
    }

    @Test(arguments: [true, false], [true, false])
    func mountedFileChecksFollowConfirmedLaunches(identity: Bool, late: Bool) async throws {
        _ = NSApplication.shared
        try await withFixture { model, control in
            let runtime = model.config.runtime
            let endpoint = identity ? model.config.selectedEndpoint : nil
            let field = identity ? "tokenFile" : "corePath"
            var unavailable = true
            var held: CheckedContinuation<Void, Never>?
            var delivered = false
            defer { held?.resume() }
            control.fileCheck = { request in
                #expect(request.identity == endpoint)
                if unavailable {
                    if late { await withCheckedContinuation { held = $0 } }
                    delivered = true
                    throw DesktopError(code: "ERR_CONFIG", message: "文件不可用", field: field)
                }
            }
            var check = FileCheck()
            let binding = Binding(get: { check }, set: { check = $0 })
            let view = NSHostingView(rootView: Color.clear
                .checkFiles(runtime: runtime, endpoint: endpoint, revision: 0, state: binding)
                .environment(model))
            let window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 120, height: 100),
                                  styleMask: .borderless, backing: .buffered, defer: false)
            window.contentView = view
            defer { window.contentView = nil }
            @MainActor func waitUntil(_ done: () -> Bool) async throws {
                let deadline = ContinuousClock.now + .seconds(3)
                while !done(), ContinuousClock.now < deadline {
                    view.layoutSubtreeIfNeeded()
                    try await Task.sleep(for: .milliseconds(10))
                }
                try #require(done())
            }
            try await waitUntil { late ? held != nil : check.errors[field] != nil }
            unavailable = false
            // 只改显示名或连接参数也会使表单变脏，但不改变文件校验输入。
            model.dirty = true
            model.start()
            await model.operation?.value
            try #require(model.snapshot.state == .listening && model.dirty)
            try await waitUntil { check.ready(runtime: runtime, endpoint: endpoint, revision: 0) }
            held?.resume()
            held = nil
            try await waitUntil { delivered }
            #expect(check.ready(runtime: runtime, endpoint: endpoint, revision: 0))
            #expect(check.errors.isEmpty)
            #expect(check.version == (identity ? nil : "v1.0.0"))
            await model.syncStatus()
            view.layoutSubtreeIfNeeded()
            #expect(control.actions.filter { $0 == .identity || $0 == .runtime }.count == 2)
        }
    }

    @Test(arguments: ["port", "identity", "writeBack", "lostReceipt"])
    func successfulSavedStartRetiresItsFieldError(path: String) async throws {
        try await withFixture { model, control in
            let saved = model.config
            let field = path == "identity" ? "tokenFile" : "listenPort"
            if path == "identity" {
                control.preflightError = DesktopError(code: "ERR_CONFIG", message: "凭据不可用", field: field)
            } else {
                model.page = .settings
                model.settingsTab = .proxy
                control.failStart = true
            }
            model.start()
            await model.operation?.value
            try #require(model.formErrors[field] != nil && model.failedRouteID == saved.selectedRouteID)
            if path == "identity" { model.repairConfiguration() }
            let editor = model.editor
            let lock = model.store.directory.appending(path: "config.lock")
            control.failStart = false
            control.preflightError = nil
            if path == "writeBack" {
                control.onStart = {
                    try FileManager.default.removeItem(at: lock)
                    try FileManager.default.createDirectory(at: lock, withIntermediateDirectories: false)
                }
            } else if path == "lostReceipt" {
                control.onStart = { throw DesktopError.offline }
            }
            model.start()
            await model.operation?.value
            try #require(model.snapshot.state == .listening)
            #expect(model.formErrors.isEmpty && model.failedRouteID == nil)
            if path == "writeBack" {
                try #require(model.recovery == .writeBack && model.saveFailed)
                try FileManager.default.removeItem(at: lock)
                try #require(model.commitCandidate())
            }
            #expect(model.editor == editor && model.issue == nil)
            #expect(model.config == saved)
        }
    }

    @Test(arguments: [true, false])
    func savedStartDoesNotClearAnotherFormsErrors(dirty: Bool) async throws {
        try await withFixture { model, _ in
            let id = dirty ? model.config.selectedRouteID : model.config.routes[1].id
            model.page = .routes
            model.showError(DesktopError(code: "ERR_CONFIG", message: "其他输入无效", field: "dialPort"), routeID: id)
            model.dirty = dirty
            model.start()
            await model.operation?.value
            #expect(model.snapshot.state == .listening)
            #expect(model.formErrors["dialPort"] == "其他输入无效")
            #expect(model.failedRouteID == id && model.dirty == dirty)
        }
    }

    @Test(arguments: ["same", "replacement", "deferred"])
    func wizardFileReloadIntentFollowsTheChosenListener(path: String) async throws {
        try await withFixture { model, control in
            var saved = model.config
            saved.probes.connect.url = "https://target.test/"
            model.apply(saved)
            model.start()
            await model.operation?.value
            try #require(model.snapshot.state == .listening)
            model.wizard = WizardDraft(step: 2, runtime: saved.runtime,
                                       endpoint: try #require(saved.selectedEndpoint),
                                       route: saved.selectedRoute, proxy: saved.proxy, probes: saved.probes)
            model.continueSetup()
            model.reloadWizardIdentity = true
            model.wizard.step = 3
            try #require(model.persistWizard() && model.reloadWizardIdentity)
            model.ingest(ServiceSnapshot(state: .unknown))
            #expect(!model.canEdit)
            if path == "replacement" { control.current.runID = "replacement" }
            await model.syncStatus()
            if path == "deferred" {
                model.deferWizard()
                model.continueSetup()
            }
            #expect(model.reloadWizardIdentity == (path == "same"))
            model.launchWizard(check: true)
            await model.operation?.value
            while model.probe.isRunning || model.isRefreshing { await Task.yield() }
            #expect(control.actions.filter { $0 == .start }.count == 1)
            #expect(!control.actions.contains(.stop) && model.confirmation == nil)
            // 只有针对这一代监听的意图才要求重读，且只用一次。
            let applied = control.calls.filter { $0.action == .apply && $0.compare != true }
            #expect(applied.map(\.reload) == (path == "same" ? [true] : []))
            #expect(!model.reloadWizardIdentity)
            #expect(control.actions.filter { $0 == .probe }.count == 1)
        }
    }

    @Test(arguments: ["wizard", "probes", "editor"], [false, true])
    func cancellingAnUnsavedEditRetiresOnlyItsOwnWriteError(scope: String, anotherIssue: Bool) async throws {
        try await withFixture { model, _ in
            if scope == "wizard" {
                model.continueSetup()
                model.wizard.endpoint.name = "原名"
                try #require(model.persistWizard())
            } else if scope == "probes" {
                try #require(model.saveProbes(ProbeOptions(connect: ProbeTarget(url: "https://old.test/"))))
            }
            let saved = try model.store.load()
            let lock = model.store.directory.appending(path: "config.lock")
            let fs = FileManager.default
            try fs.removeItem(at: lock)
            try fs.createDirectory(at: lock, withIntermediateDirectories: false)
            switch scope {
            case "wizard":
                model.wizard.endpoint.name = "修改"
                try #require(!model.persistWizard())
            case "probes":
                try #require(!model.saveProbes(ProbeOptions(connect: ProbeTarget(url: "https://new.test/"))))
            default:
                model.repairProxy()
                model.dirty = true
                var next = model.config
                next.proxy.listenPort = "0"
                model.apply(next)
            }
            try #require(model.saveFailed && !model.needsReload && model.issue != nil)
            try fs.removeItem(at: lock)
            if anotherIssue { model.issue = "其他错误" }
            switch scope {
            case "wizard":
                model.wizard.endpoint.name = "原名"
                model.deferWizard()
                #expect(!model.showWizard)
            case "probes":
                #expect(model.saveProbes(saved.current.probes))
            default:
                model.navigate(.overview)
                try await confirm(model)
                #expect(!model.dirty && model.page == .overview)
            }
            #expect(!model.saveFailed)
            #expect(model.issue == (anotherIssue ? "其他错误" : nil))
            #expect(try model.store.load() == saved)
        }
    }

    @Test(arguments: [true, false])
    func unchangedWizardCannotResolveAnUnrelatedWriteOrConflict(conflict: Bool) async throws {
        try await withFixture { model, _ in
            model.continueSetup()
            try #require(model.persistWizard())
            if conflict {
                var other = try model.store.load()
                other.current.preferences.showMenuBar.toggle()
                _ = try model.store.save(other)
                let original = model.wizard
                model.wizard.endpoint.name = "冲突"
                try #require(!model.persistWizard())
                model.wizard = original
            } else {
                model.reportSaveFailure(ConfigStoreError.write)
            }
            let message = try #require(model.issue)
            model.deferWizard()
            #expect(model.saveFailed && model.needsReload == conflict)
            #expect(model.issue == message)
        }
    }

    @Test(arguments: ["wizard", "probe", "preference"], [false, true])
    func successfulConfigurationRetryRetiresOnlyItsOwnError(source: String, anotherIssue: Bool) async throws {
        try await withFixture { model, _ in
            let lock = model.store.directory.appending(path: "config.lock")
            let fs = FileManager.default
            try fs.removeItem(at: lock)
            try fs.createDirectory(at: lock, withIntermediateDirectories: false)
            if source == "wizard" {
                model.showWizard = true
                model.wizard.endpoint.name = "草稿"
            }
            var preferences = model.config.preferences
            preferences.keepRunningOnQuit.toggle()
            @MainActor func submit() {
                switch source {
                case "wizard": model.deferWizard()
                case "probe": model.saveProbes(ProbeOptions(connect: ProbeTarget(url: "https://target.test/")))
                default: model.updatePreferences(preferences)
                }
            }
            submit()
            try #require(model.saveFailed && !model.needsReload && model.issue != nil)
            if anotherIssue { model.issue = "其他错误" }
            try fs.removeItem(at: lock)
            submit()
            #expect(!model.saveFailed)
            #expect(model.issue == (anotherIssue ? "其他错误" : nil))
            #expect(try model.store.load() == model.record)
        }
    }

    @Test func preferencesSavedDuringBackoffSurvivePendingWriteBack() async throws {
        try await withFixture { model, control in
            var candidate = model.config
            candidate.proxy.fixedTarget = "db.test:5432"
            let change = PendingChange(phase: .starting, config: candidate)
            var staged = model.record
            staged.pending = change
            _ = try model.store.save(staged)
            control.current = ServiceSnapshot(state: .backoff, restartCount: 1, supervisorID: "supervisor",
                                              runID: "exited", requestID: change.requestID,
                                              routeID: candidate.selectedRouteID, configRevision: change.configRevision)
            let reopened = AppModel(store: model.store, control: control)
            await reopened.bootstrap()
            #expect(reopened.snapshot.state == .backoff)

            var preferences = reopened.config.preferences
            preferences.keepRunningOnQuit.toggle()
            reopened.updatePreferences(preferences)
            let pending = try model.store.load()
            #expect(pending.current.preferences == preferences)
            #expect(pending.pending?.config.preferences == preferences)
            #expect(reopened.config.preferences == preferences)
            #expect(pending.current.proxy == model.config.proxy)
            #expect(pending.pending?.config.proxy == candidate.proxy)

            control.current.state = .listening
            control.current.runID = "restarted"
            await reopened.syncStatus()
            let committed = try model.store.load()
            #expect(committed.pending == nil)
            #expect(committed.current.preferences == preferences)
            #expect(committed.current.proxy == candidate.proxy)
            #expect(committed.configRevision == change.configRevision)
            #expect(control.actions.allSatisfy { $0 == .snapshot })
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
            model.choose(.route(id: model.config.routes[1].id))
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

    @Test(arguments: [false, true])
    func backoffRecoveryAsksAgainWithoutLosingRequestedQuit(refreshed: Bool) async throws {
        try await withFixture { model, control in
            var exited = false
            model.quitApplication = { exited = true }
            model.start()
            await model.operation?.value
            control.current.state = .backoff
            await model.syncStatus()
            model.requestQuit()
            control.current.state = .listening
            control.current.runID = "restarted"
            if refreshed { await model.syncStatus() }
            try await confirm(model, alternative: true)
            #expect(!exited && control.current.state == .listening)
            try #require(model.confirmation?.alternative == "停止代理并退出")
            try await confirm(model, alternative: true)
            #expect(exited && control.current.state == .absent)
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

    /// 首次读取应用包要等用户回答系统询问。在此之前仍能退出，等待确认时也不自动启动。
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

    @Test func samePathReloadRereadsFilesWithoutRestarting() async throws {
        try await withFixture { model, control in
            model.start()
            await model.operation?.value
            let old = try #require(model.snapshot.instance)
            model.apply(model.config, reloadIdentity: true)
            await model.operation?.value
            // 配置没有变化，只有明确标出重读，内核才会换用新的文件内容。
            #expect(control.calls.last { $0.action == .apply }?.reload == true)
            #expect(model.confirmation == nil && !control.actions.contains(.stop))
            let live = try #require(model.snapshot.instance)
            #expect(live.sharesListener(with: old) && live.configRevision != old.configRevision)
            #expect(model.record.configRevision == live.configRevision)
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
            #expect(model.formErrors["corePath"] != nil)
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
            let mapped = try #require(model.snapshot.instance)
            model.choose(.route(id: candidate.routes[1].id))
            await model.operation?.value
            #expect(model.confirmation == nil && model.snapshot.instance?.sharesListener(with: mapped) == true)
            #expect(model.config.remoteRoute == candidate.routes[1])
            candidate = model.config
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
            #expect(model.config.outbound == .automatic(endpointID: edited.endpoints[0].id))
            #expect(model.config.selectedRoute == edited.routes[1])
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

    @Test(arguments: [false, true])
    func startOnOpenUsesOnlySavedConfigurationUnlessSelectedRouteIsInSetup(selected: Bool) async throws {
        try await withFixture { model, control in
            var settings = model.record
            settings.current.preferences.startOnOpen = true
            let route = settings.current.routes[selected ? 0 : 1]
            let draft = WizardDraft(step: 3, runtime: settings.current.runtime, endpoint: settings.current.endpoints[0],
                                    route: route, proxy: .init(fixedTarget: "draft.test:8080"))
            settings.wizard = draft
            _ = try model.store.save(settings)
            let reopened = AppModel(store: model.store, control: control)
            await reopened.bootstrap()
            await reopened.operation?.value
            if selected {
                #expect(control.actions.allSatisfy { $0 == .snapshot })
                #expect(reopened.snapshot.state == .absent)
            } else {
                #expect(reopened.snapshot.state == .listening)
                let launches = control.calls.filter { $0.action == .start }
                #expect(launches.count == 1)
                #expect(launches.first?.routeID == settings.current.selectedRouteID)
                var expected = try #require(settings.current.launchConfig)
                expected.networkID = reopened.networkID
                #expect(launches.first?.config == expected)
                #expect(!control.actions.contains(.probe))
            }
            let saved = try model.store.load()
            #expect(saved.current == settings.current)
            #expect(saved.wizard == draft)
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
            model.unexpectedExit = { _ in transitions += 1 }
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
        let missing = RuntimeConfig(corePath: directory.appending(path: "absent").path)
        let store = ConfigStore(directory: directory, runtime: missing)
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

extension LifecycleTests {
    @Test(arguments: [false, true])
    func explicitMenuExitKeepsOrStopsItsOwnService(keepRunning: Bool) async throws {
        try await withFixture { model, control in
            var finished = false
            model.quitApplication = { finished = true }
            model.start()
            await model.operation?.value
            let owner = try #require(model.snapshot.instance)
            model.requestQuit(keepRunning: keepRunning)
            if keepRunning {
                #expect(finished && model.confirmation == nil)
                #expect(control.current.instance == owner)
                #expect(!control.actions.contains(.stop))
            } else {
                #expect(!finished && control.current.instance == owner)
                try await confirm(model)
                #expect(finished && control.current.state == .absent)
                #expect(control.calls.first { $0.action == .stop }?.expected == owner)
            }
        }
    }

    @Test func editingAStandbyRouteKeepsTheListener() async throws {
        try await withFixture { model, control in
            model.start()
            await model.operation?.value
            let original = try #require(model.snapshot.instance)
            var replacement = model.config
            replacement.routes[1].dialPort = "40311"
            model.apply(replacement)
            #expect(model.config != replacement, "收到回执之前不更换当前配置")
            await model.operation?.value
            #expect(model.confirmation == nil && !control.actions.contains(.stop))
            let live = try #require(model.snapshot.instance)
            #expect(model.config == replacement && live.sharesListener(with: original) && live != original)
            let sent = try #require(control.calls.last { $0.action == .apply }?.config)
            #expect(sent.configuration.routes[1].dialPort == 40311)
        }
    }

    @Test func networkEpochsAreScopedToTheCurrentOwnerAndNotSaved() async throws {
        try await withFixture { model, control in
            var configured = model.config
            configured.routePolicies = ["wifi": .preferUU, "metered": .preferCloudflare]
            model.apply(configured)
            model.networkEnvironmentChanged(.wifi)
            model.start()
            await model.operation?.value
            let started = try #require(control.calls.last { $0.action == .start }?.config)
            #expect(started.configuration.routePolicies == configured.routePolicies)
            let first = try #require(started.networkID)
            #expect(first.hasPrefix("wifi/"))
            let owner = try #require(model.snapshot.instance)
            for category in [NetworkCategory.wifi, .metered, .wired] {
                model.networkEnvironmentChanged(category)
                await model.networkUpdate?.value
                let update = try #require(control.calls.last { $0.action == .networkChanged })
                #expect(update.expected == owner)
                #expect(update.networkID?.hasPrefix(category.rawValue + "/") == true)
                #expect(update.networkID != first)
            }
            #expect(control.actions.filter { $0 == .start }.count == 1 && !control.actions.contains(.stop))
            let restored = try model.store.load()
            #expect(restored.current.routePolicies == configured.routePolicies)
            #expect(restored.current.launchConfig?.networkID == nil)
        }
    }

    @Test func aPlanForAnotherRouteLeavesTheOriginalServiceUntouched() async throws {
        try await withFixture { model, control in
            model.start()
            await model.operation?.value
            let owner = try #require(model.snapshot.instance)
            control.acceptsRoute = false
            model.choose(.route(id: model.config.routes[1].id))
            await model.operation?.value
            #expect(model.formErrors["corePath"] != nil)
            #expect(model.confirmation == nil && !control.actions.contains(.apply) && !control.actions.contains(.stop))
            #expect(model.snapshot.instance == owner && model.config.outbound != .route(id: model.config.routes[1].id))
        }
    }

    @Test func linkedRoutesAndEndpointsMustBeDetachedFromRulesBeforeDeletion() async throws {
        try await withFixture { model, _ in
            var linked = model.config
            let unused = Endpoint(name: "备用出口", serverName: "second.test", tokenFile: "/fixture/second")
            linked.upsert(unused)
            linked.policy.rules = [
                PolicyRule(value: "route.test", routeID: linked.routes[1].id),
                PolicyRule(value: "endpoint.test", endpointID: unused.id),
            ]
            model.apply(linked)
            model.deleteRoute(linked.routes[1])
            #expect(model.confirmation == nil && model.issue?.contains("分流规则") == true)
            model.issue = nil
            model.deleteEndpoint(unused)
            #expect(model.confirmation == nil && model.issue?.contains("分流规则") == true)
            let persisted = try model.store.load()
            #expect(persisted.current == linked)
        }
    }
}

extension LifecycleTests {
    @Test func secondaryIdentityFailureOpensTheCorrectEditorWithoutSwitchingRoutes() async throws {
        try await withFixture { model, control in
            var candidate = model.config
            let other = Endpoint(name: "备用", serverName: "second.example.test", tokenFile: "/fixture/backup")
            candidate.upsert(other)
            candidate.routes[1].endpointID = other.id
            let second = candidate.routes[1]
            candidate.policy.rules = [.init(value: "example.test", action: .proxy, routeID: second.id)]
            model.apply(candidate)
            control.preflightError = DesktopError(code: "ERR_CONFIG", message: "备用凭据已更换", field: "tokenFile",
                                                  routeID: second.id)
            model.start()
            await model.operation?.value
            #expect(model.issue == "备用凭据已更换")
            #expect(!control.actions.contains(.start))
            model.repairConfiguration()
            #expect(model.browsedEndpointID == other.id && model.editor == .endpoint(other))
            #expect(model.config.selectedRouteID == candidate.routes[0].id)
            var replacement = candidate
            replacement.endpoints[0].tokenFile = "/other/primary"
            model.draftChanged(to: replacement)
            #expect(model.formErrors["tokenFile"] != nil)
            replacement.endpoints[1].tokenFile = "/other/secondary"
            model.draftChanged(to: replacement)
            #expect(model.formErrors.isEmpty)
            model.editor = nil
            model.wizard = WizardDraft(step: 3, endpoint: candidate.endpoints[0], route: candidate.routes[0])
            model.showWizard = true
            model.showError(try #require(control.preflightError), candidate: candidate)
            #expect(model.wizard.step == 3 && model.formErrors.isEmpty)
            #expect(model.issue?.contains("出口与线路") == true)
        }
    }

    @Test func policyAndRoutingErrorsOfferTheRelevantPage() async throws {
        try await withFixture { model, _ in
            for (field, page) in [("policy", Page.policy), ("selection", .routes), ("routes", .routes)] {
                model.page = .overview
                model.showError(DesktopError(code: "ERR_CONFIG", message: "不适用", field: field), candidate: model.config)
                model.repairConfiguration()
                #expect(model.page == page && model.showingFailedForm)
            }
            for (field, tab) in [("listenPort", SettingsTab.proxy), ("bypass", .capture), ("capture", .capture),
                                 ("dnsServers", .dns), ("fixedTarget", .advanced), ("connectSeconds", .advanced)] {
                model.page = .overview
                model.showError(DesktopError(code: "ERR_CONFIG", message: "不适用", field: field), candidate: model.config)
                model.repairConfiguration()
                #expect(model.page == .settings && model.settingsTab == tab && model.showingFailedForm)
            }
        }
    }
}

extension LifecycleTests {
    @Test func firstNetworkUpdateCannotConsumeTheBootstrapSnapshot() async throws {
        try await withFixture { model, _ in
            var saved = model.record
            saved.current.preferences.startOnOpen = true
            _ = try model.store.save(saved)
            let control = SimulatedControl()
            let reopened = AppModel(store: model.store, control: control)
            reopened.networkEnvironmentChanged(.wired)
            await reopened.bootstrap()
            await reopened.operation?.value
            #expect(reopened.snapshot.state == .listening)
            #expect(control.actions == [.snapshot, .preflight, .start])
            #expect(control.calls.last?.config?.networkID?.hasPrefix("wired/") == true)
        }
    }
}
