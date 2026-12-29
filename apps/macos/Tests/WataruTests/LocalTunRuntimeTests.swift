import Darwin
import Foundation
import SwiftUI
import Testing
@testable import Wataru

private let helpers = ProcessInfo.processInfo.environment["WATARU_TEST_LOCAL_TUN"] ?? ""

/// 只交付测试持有的 Unix 数据报 socket。没有 utun 控制接口、XPC 或系统网络操作。
final class FixtureLease: LocalTunLease, @unchecked Sendable {
    let interface = "fixture"
    let device: FileHandle
    let driver: FileHandle
    private let lock = NSLock()
    private var running = false
    private var released = false
    private var changed = false
    var closed: Bool { lock.withLock { released } }
    var active: Bool { lock.withLock { running } }
    var network: LocalTunUplink {
        lock.withLock { LocalTunUplink(v4: changed ? 3 : 1, v6: 1, dns: []) }
    }
    func changeNetwork() { lock.withLock { changed = true } }
    let reject: Bool

    init(reject: Bool = false) throws {
        self.reject = reject
        var fds: [Int32] = [-1, -1]
        guard socketpair(AF_UNIX, SOCK_DGRAM, 0, &fds) == 0 else { throw POSIXError(.ENOTSOCK) }
        device = FileHandle(fileDescriptor: fds[0], closeOnDealloc: true)
        driver = FileHandle(fileDescriptor: fds[1], closeOnDealloc: true)
    }

    func activate() throws {
        if reject { throw CaptureFailure("模拟路由冲突") }
        lock.withLock { running = true }
    }
    func heartbeat() throws {
        guard active else { throw CaptureFailure.changed }
    }
    func stop() throws {
        lock.withLock {
            running = false
            released = true
        }
        try? device.close()
    }
}

@MainActor
@Suite(.timeLimit(.minutes(1)))
struct LocalTunRuntimeTests {
    @Test(arguments: [ColorScheme.light, .dark])
    func firstPanelIsInertUntilAnExplicitInstall(_ scheme: ColorScheme) async throws {
        let directory = FileManager.default.temporaryDirectory.appending(path: UUID().uuidString)
        defer { try? FileManager.default.removeItem(at: directory) }
        let runtime = LocalTunRuntime(
            readUplink: { throw CaptureFailure("未授权读取上联") },
            servicePresent: { false },
            leaseFactory: { _, _ in throw CaptureFailure("未安装") }
        )
        let collection = EntryCollection(store: ConfigStore(directory: directory), localTun: runtime) {
            AppModel(store: $0, control: SimulatedControl())
        }
        defer { collection.endMonitoring() }
        let view = MountedConsole(collection.primary, content:
            LocalTunPanel(collection: collection).environment(\.colorScheme, scheme).font(.system(size: 17)))
        defer { view.unmount() }
        try await wait("显示系统授权提示") { !runtime.busy && view.enabled("安装系统服务…") }
        #expect(view.selectedSegment(containing: "推荐方案") == "接管与入口")
        #expect(view.selectedSegment(containing: "全局直连") == "按规则分流")
        #expect(!runtime.ownsCapture && !runtime.installed && !runtime.isRunning)
        #expect(view.button("启动本地 TUN…") == nil)
        #expect(try LocalTunSettings.load(from: collection.primary.store) == LocalTunSettings())
        #expect(collection.subscriptions.sources.isEmpty && !collection.recommended.isEnabled)
    }

    @Test func passiveHealthNeverConflatesARequestFailureWithAnUnreachableTransport() {
        let now = Date()
        var route = RouteHealth(id: "route", endpointID: "endpoint", kind: "tcp", state: "ready")
        route.stage = "TCP/TLS"
        route.checkedAt = now.ISO8601Format(.init(includingFractionalSeconds: true))
        route.healthy = false
        func usable(_ state: RouteHealth, after seconds: Double = 0, active: Bool = false) -> Bool {
            let snapshot = ServiceSnapshot(state: .listening, routeID: state.id,
                metrics: Metrics(seq: 1, sampleTimeMs: 1, upBytes: 0, downBytes: 0, activeCount: 0,
                                 tunnels: [], routes: [state]))
            return LocalTunRuntime.usable(snapshot, probePolicy: active ? LocalTunHealthPolicy() : nil,
                                         now: now.addingTimeInterval(seconds))
        }
        #expect(!usable(route, after: 1))
        #expect(usable(route, after: 17))
        #expect(usable(route, after: 1, active: true))
        route.stage = "RESPONSE"
        #expect(usable(route, after: 1))
        route.stage = "OPEN/RESULT"
        #expect(usable(route, after: 1))
        #expect(!usable(RouteHealth(id: "route", endpointID: "endpoint", kind: "uu", state: "backoff")))
    }

    @Test func directConfirmationIsAvailableOnlyForEligibleExactIPCapture() async throws {
        let directory = FileManager.default.temporaryDirectory.appending(path: UUID().uuidString)
        defer { try? FileManager.default.removeItem(at: directory) }
        let store = ConfigStore(directory: directory)
        let runtime = LocalTunRuntime(servicePresent: { false })
        let endpoint = Endpoint(name: "测试", serverName: "exit.test", tokenFile: "/unused/credential")
        let route = Route(name: "地址", endpointID: endpoint.id, dialHost: "192.0.2.9", dialPort: "57723")
        let config = Configuration(proxy: .init(listenPort: "0"), endpoints: [endpoint], routes: [route],
                                   selectedRouteID: route.id, policy: .init(mode: .proxy), routePolicy: .locked)
        _ = try store.save(ConfigRecord(current: config, configRevision: "rev"))
        let exact = LocalTunSettings(defaultEntry: "primary", networks: ["1.1.1.1/32"])
        try exact.save(to: store)
        let collection = EntryCollection(store: store, localTun: runtime) {
            AppModel(store: $0, control: SimulatedControl())
        }
        defer { collection.endMonitoring() }
        let model = collection.primary
        model.snapshot = ServiceSnapshot(state: .listening, supervisorID: "sup", runID: "run", routeID: route.id,
                                         configRevision: "rev", boundAddress: "127.0.0.1", boundPort: 37001)
        let view = MountedConsole(model, content: LocalTunPanel(collection: collection))
        defer { view.unmount() }
        try await view.waitUntil { view.enabled("确认直连出口…") }
        #expect(!runtime.ownsCapture && !runtime.installed)
        model.record.current.routes[0].dialHost = "127.0.0.1"
        try await view.waitUntil { view.button("确认直连出口…") == nil }
        #expect(!runtime.ownsCapture && !runtime.installed)
        #expect(try store.load().current == config)
    }

    private func wait(_ message: String, _ predicate: () -> Bool) async throws {
        let until = ContinuousClock.now + .seconds(16)
        while !predicate() {
            try #require(ContinuousClock.now < until, "\(message)")
            try await Task.sleep(for: .milliseconds(30))
        }
    }

    private func withRuntime(_ lease: FixtureLease, managedProbes: Bool = false,
                             run: (EntryCollection, LocalTunSettings, Process) async throws -> Void) async throws {
        let dir = FileManager.default.temporaryDirectory.appending(path: UUID().uuidString)
        let fs = FileManager.default
        try fs.createDirectory(at: dir, withIntermediateDirectories: false)
        defer { try? fs.removeItem(at: dir) }
        let tools = URL(fileURLWithPath: helpers, isDirectory: true)
        let core = dir.appending(path: "wataru-core")
        try fs.createSymbolicLink(at: core, withDestinationURL: tools.appending(path: "wataru-core"))
        // Never run the installed application or enumerate host processes in packet tests.
        let owner = """
        #!/bin/sh
        while IFS= read -r line; do
          case "$line" in
          *verifyPID*) echo '{"verified":true}' ;;
          *) echo '{"originStatus":"socket","pid":21001,"process":"Fixture"}' ;;
          esac
        done
        """
        try #require(fs.createFile(atPath: dir.appending(path: "LocalTunOwner").path,
                                   contents: Data(owner.utf8), attributes: [.posixPermissions: 0o700]))
        // 系统在首次运行新文件前先检查它，这段时间不应占用助手的期限。
        let first = Process()
        first.executableURL = dir.appending(path: "LocalTunOwner")
        first.standardInput = FileHandle.nullDevice
        try first.run()
        first.waitUntilExit()
        let test = Process()
        test.executableURL = URL(fileURLWithPath: "/usr/bin/python3")
        test.arguments = ["-IB", tools.appending(path: "local-tun-session.py").path]
        test.currentDirectoryURL = dir
        test.standardInput = lease.driver
        try test.run()
        defer {
            if test.isRunning { test.terminate() }
            test.waitUntilExit()
            try? lease.driver.close()
        }
        let marker = dir.appending(path: "ports")
        try await wait("合成代理启动") { fs.fileExists(atPath: marker.path) || !test.isRunning }
        let ports = try JSONDecoder().decode([Int].self, from: Data(contentsOf: marker))
        let launch = RuntimeConfig(corePath: core.path)
        let base = ConfigStore(directory: dir, runtime: launch)
        for (i, store) in [base, base.child(id: UUID())].enumerated() {
            let identity = Endpoint(name: "测试", serverName: "tls.test", tokenFile: "/unused/credential")
            let route = managedProbes
                ? Route(name: "合成组件", endpointID: identity.id, transport: .cloudflare, hostname: "edge\(i).test")
                : Route(name: "已有映射", endpointID: identity.id, dialPort: String(31000 + i))
            var config = Configuration(runtime: launch, proxy: .init(listenPort: "0"), endpoints: [identity],
                                       routes: [route], selectedRouteID: route.id)
            config.policy.mode = .proxy
            config.routePolicy = .locked
            _ = try store.save(ConfigRecord(current: config, configRevision: UUID().uuidString))
        }
        let tun = LocalTunRuntime(readUplink: { lease.network },
                                  servicePresent: { true }, leaseFactory: { _, _ in lease })
        let rules = SubscriptionStore(tools: .bundled(runtime: launch))
        let collection = EntryCollection(store: base, localTun: tun, subscriptions: rules) {
            if managedProbes { return AppModel(store: $0, control: GroupProbeControl()) }
            return AppModel(store: $0, control: SimulatedControl())
        }
        defer { collection.endMonitoring() }
        for (index, entry) in collection.entries.enumerated() {
            let model = entry.model
            model.snapshot = ServiceSnapshot(state: .listening, childPID: Int32(22000 + index),
                outside: ["127.0.0.1"], supervisorID: UUID().uuidString, runID: UUID().uuidString,
                routeID: model.config.selectedRouteID, configRevision: model.record.configRevision,
                boundAddress: "127.0.0.1", boundPort: ports[index],
                listeningSince: Date().ISO8601Format(.init(includingFractionalSeconds: true)))
        }
        let original = LocalTunSettings(defaultEntry: "primary", fakeIP: true, domains: ["app.test"])
        try original.save(to: base, replacing: LocalTunSettings())
        do {
            try await run(collection, original, test)
        } catch {
            tun.stop()
            try? await wait("测试失败后清理") { !tun.ownsCapture }
            throw error
        }
    }

    @Test(.enabled(if: !helpers.isEmpty))
    func switchingBetweenLockedLinesKeepsTheTunnel() async throws {
        let lease = try FixtureLease()
        try await withRuntime(lease) { collection, original, _ in
            let tun = collection.localTun
            let primary = collection.primary
            let control = try #require(primary.control as? SimulatedControl)
            var config = primary.config
            let other = Endpoint(name: "另一出口", serverName: "other.test", tokenFile: "/unused/other")
            let spare = Route(name: "备用", endpointID: other.id, dialHost: "192.0.2.9", dialPort: "31009")
            let captured = Route(name: "会被接管", endpointID: other.id, dialHost: "exit.app.test", dialPort: "31010")
            config.upsert(other)
            config.upsert(spare)
            config.upsert(captured)
            primary.record.current = config
            // 与入口实际回执一致，只报告锁定的线路，未选中的线路不参与当前接管。
            primary.snapshot.routeIDs = Participant(planned: config).routes.map(\.id)
            control.current = primary.snapshot
            let listener = try #require(primary.snapshot.instance)
            tun.start(original, in: collection)
            try await wait("启动状态回执") { !tun.busy }
            try #require(tun.isRunning && lease.active, "\(tun.status)")

            primary.choose(.route(id: spare.id))
            await primary.operation?.value
            try #require(primary.issue == nil && primary.config.outbound == .route(id: spare.id))
            #expect(primary.snapshot.instance?.sharesListener(with: listener) == true)
            tun.checkBindings()
            #expect(tun.isRunning && lease.active && !tun.status.contains("无可用代理入口"))

            // 自动选路、本机直连和落入接管范围的线路都会破坏规则与实际路径的对应关系，拒绝切换而不是停掉接管。
            for outbound in [Outbound.local, .automatic(endpointID: other.id), .route(id: captured.id)] {
                primary.choose(outbound)
                await primary.operation?.value
                #expect(primary.issue != nil && primary.config.outbound == .route(id: spare.id))
                #expect(control.calls.last?.compare == true, "没有向入口提交")
                tun.checkBindings()
                #expect(tun.isRunning && lease.active, "\(tun.status)")
                primary.issue = nil
            }
            // 需要重启入口的更改必须先停止接管。
            var moved = primary.config
            moved.proxy.listenPort = "40900"
            primary.apply(moved)
            await primary.operation?.value
            #expect(primary.confirmation == nil && primary.issue?.contains("本地 TUN") == true)
            #expect(!control.actions.contains(.stop) && tun.isRunning)
            tun.stop()
            try await wait("停止接管") { !tun.ownsCapture }
        }
    }

    @Test(.enabled(if: !helpers.isEmpty))
    func stackHandlesRealPacketsAfterSwiftSelectionAndHotOverride() async throws {
        let lease = try FixtureLease()
        try await withRuntime(lease) { collection, original, driver in
            let tun = collection.localTun
            let store = collection.primary.store
            let second = collection.entries[1].localTunID
            let initial = try await tun.preview(original, in: collection, host: "app.test", port: 443, process: nil, bundle: nil)
            #expect(initial.entryID == "primary")
            let before = collection.entries.map { $0.model.snapshot.instance }
            tun.start(original, in: collection)
            try await wait("启动状态回执") { !tun.busy }
            try #require(tun.isRunning && lease.active, "\(tun.status)")
            let known = collection.primary.snapshot
            collection.primary.snapshot = ServiceSnapshot(state: .unknown)
            tun.checkBindings()
            #expect(tun.isRunning && lease.active)
            collection.primary.snapshot = known
            tun.checkBindings()
            #expect(throws: DesktopError.self) {
                try collection.reserve(collection.primary.config, for: collection.primary)
            }
            var saved = original
            for index in 0..<3 {
                if index > 0 {
                    var next = saved
                    next.insertOrReplace(LocalTunRule(type: .suffix, value: "app.test",
                                                     entry: index == 1 ? second : "reject"))
                    try await tun.applyRules(next, replacing: saved, in: collection)
                    saved = next
                }
                try Data().write(to: store.directory.appending(path: "start-\(index)"))
                let done = store.directory.appending(path: "done-\(index)")
                try await wait("转发或拒绝 \(index)") {
                    FileManager.default.fileExists(atPath: done.path) || !driver.isRunning
                }
                try #require(driver.isRunning, "\(tun.status)")
                try await wait("分流决定") {
                    // 界面可能还停在上一条连接的结果上。
                    let result = tun.recentDecisions.first
                    if index == 2 { return result?.action == "reject" }
                    return result?.success == true && result?.entryID == (index == 0 ? "primary" : second)
                }
                #expect(try LocalTunSettings.load(from: store) == saved)
                #expect(try store.load().current.capture.mode == .manual)
            }
            try Data().write(to: store.directory.appending(path: "finished"))
            try await wait("测试目标正常退出") { !driver.isRunning }
            #expect(driver.terminationStatus == 0)
            tun.stop()
            try await wait("控制面和栈释放") { !tun.ownsCapture }
            #expect(lease.closed && !tun.isRunning)
            #expect(collection.entries.map { $0.model.snapshot.instance } == before)
            #expect(collection.subscriptions.activeTargetsConstraint == nil)
        }
    }

    @Test(.enabled(if: !helpers.isEmpty))
    func replacingComponentsWithoutChangingListenersWithdrawsGroupCandidatesFromTheStack() async throws {
        let lease = try FixtureLease()
        try await withRuntime(lease, managedProbes: true) { collection, original, driver in
            let tun = collection.localTun
            let store = collection.primary.store
            let group = LocalTunGroup(name: "顺序", mode: .fallback, members: collection.entries.map(\.localTunID))
            var settings = original
            settings.groups = [group]
            settings.defaultEntry = group.target
            try settings.save(to: store, replacing: original)
            let checks = LocalTunHealthConfig(enabled: true, target: ProbeTarget(url: "https://probe.test/ok"))
            try checks.save(to: store, replacing: .init())
            for entry in collection.entries {
                let route = try #require(entry.model.config.selectedRoute)
                let status = RouteHealth(id: route.id, endpointID: route.endpointID, kind: "cloudflare",
                                         state: "ready", generation: 1)
                entry.model.snapshot.metrics = Metrics(seq: 1, sampleTimeMs: 1, upBytes: 0, downBytes: 0,
                                                       activeCount: 0, tunnels: [], routes: [status])
            }
            let owners = collection.entries.map { $0.model.snapshot.instance }
            tun.start(settings, in: collection)
            try await wait("启用组员检查") { !tun.busy }
            try #require(tun.isRunning && lease.active, "\(tun.status)")
            await tun.health.round?.value
            try #require(tun.health.samples.count == 2 && tun.health.samples.values.allSatisfy { $0.available })

            // 驱动依次核对第一入口、第二入口、拒绝三个落点。两处原监听都保持可拨。
            for index in 0..<3 {
                if index > 0 {
                    collection.entries[index - 1].model.snapshot.metrics?.routes?[0].generation = 2
                    tun.checkBindings()
                }
                #expect(Set(tun.health.samples.keys) == Set(group.members.dropFirst(index)))
                try Data().write(to: store.directory.appending(path: "start-\(index)"))
                let done = store.directory.appending(path: "done-\(index)")
                try await wait("核对本轮实际代理落点") { FileManager.default.fileExists(atPath: done.path) || !driver.isRunning }
                try #require(driver.isRunning, "\(tun.status)")
            }
            try Data().write(to: store.directory.appending(path: "finished"))
            try await wait("驱动完成检查") { !driver.isRunning }
            #expect(driver.terminationStatus == 0)
            #expect(collection.entries.map { $0.model.snapshot.instance } == owners)
            #expect(await tun.stopForExit())
            #expect(lease.closed)
        }
    }

    @Test(.enabled(if: !helpers.isEmpty))
    func exactIPNeedsConfirmedUpstreamsAtStartAndWhileRunning() async throws {
        let lease = try FixtureLease()
        try await withRuntime(lease) { collection, original, _ in
            let runtime = collection.localTun
            var exact = original
            exact.networks = ["1.1.1.1/32"]
            try exact.save(to: collection.primary.store, replacing: original)
            for (index, entry) in collection.entries.enumerated() {
                entry.model.record.current.routes[0].dialHost = "192.0.2.\(10 + index)"
            }
            runtime.start(exact, in: collection)
            #expect(!runtime.ownsCapture && !lease.active && !lease.closed)
            #expect(runtime.status.contains("直连出口"))
            let review = collection.exactIPReview
            try #require(collection.exactIPReview.confirmDirect(matching: review))
            let plan = try LocalTunConfig(exact, in: collection, preview: false)
            #expect(Set(["192.0.2.10", "192.0.2.11"]).isSubset(of: plan.exclude))
            runtime.start(exact, in: collection)
            try await wait("核实精确 IP 接管范围") { !runtime.busy }
            try #require(runtime.isRunning && lease.active, "\(runtime.status)")
            collection.entries[1].model.record.current.routes[0].dialPort = "39000"
            runtime.checkBindings()
            try await wait("拨号点改变后释放租约") { !runtime.ownsCapture }
            #expect(lease.closed && !runtime.isRunning)
            #expect(try LocalTunSettings.load(from: collection.primary.store) == exact)
        }
    }

    @Test(.enabled(if: !helpers.isEmpty))
    func yamlMappingAndLiveReplacementUseTheIntendedListener() async throws {
        let lease = try FixtureLease()
        try await withRuntime(lease) { collection, original, driver in
            let tun = collection.localTun
            let store = collection.primary.store
            let file = store.directory.appending(path: "test.yaml")
            let live = SubscriptionStore.snapshotURL(store)
            let source = SubscriptionDraft(name: "合成订阅", file: file, intervalMinutes: 0)
            let second = collection.entries[1].localTunID
            let mapping = ["RouteA": "primary", "RouteB": second]
            let library = collection.subscriptions
            let order = ["  - DOMAIN,app.test,RouteA", "  - DOMAIN-SUFFIX,app.test,RouteB"]
            @MainActor func replace(_ rules: [String]) async throws {
                try Data((["rules:"] + rules).joined(separator: "\n").utf8).write(to: file, options: .atomic)
                await library.prepare(source)
                let previewIssue = library.issue
                try #require(library.preview?.ready == true, "\(previewIssue ?? "未就绪")")
                await library.apply(mapping: mapping)
                let issue = library.issue
                try #require(issue == nil, "\(issue ?? "")")
            }
            try await replace(order)
            let a = try Data(contentsOf: live)
            tun.start(original, in: collection)
            try await wait("接管准备") { !tun.busy }
            try #require(tun.isRunning, "\(tun.status)")
            for index in 0..<3 {
                if index == 1 {
                    try await replace(order.reversed())
                    let b = try Data(contentsOf: live)
                    #expect(a != b)
                    try Data("rules: [bad]".utf8).write(to: file)
                    await library.refresh(source.id)
                    #expect(library.issue != nil)
                    #expect(try Data(contentsOf: live) == b)
                    library.cancelPreview()
                } else if index == 2 {
                    var edited = original
                    edited.rules = [LocalTunRule(type: .process, value: "Fixture", entry: "reject")]
                    let b = try Data(contentsOf: live)
                    try await tun.applyRules(edited, replacing: original, in: collection)
                    #expect(try Data(contentsOf: live) == b)
                }
                try Data().write(to: store.directory.appending(path: "start-\(index)"))
                let done = store.directory.appending(path: "done-\(index)")
                try await wait("目标收到预期数据") { FileManager.default.fileExists(atPath: done.path) || !driver.isRunning }
                try #require(driver.isRunning)
                try await wait("订阅规则或更高优先级的本地规则生效") {
                    let result = tun.recentDecisions.first
                    if index == 2 { return result?.action == "reject" && result?.sourceID == nil }
                    return result?.entryID == (index == 0 ? "primary" : second) && result?.sourceID == source.id
                }
            }
            await library.rollback(source.id)
            #expect(library.issue == nil && library.sources.first?.mapping == mapping)
            try Data().write(to: store.directory.appending(path: "finished"))
            try await wait("成功结束") { !driver.isRunning }
            #expect(driver.terminationStatus == 0)
            #expect(await tun.stopForExit())
            #expect(!tun.isRunning && lease.closed)
        }
    }

    @Test(.enabled(if: !helpers.isEmpty))
    func globalModesAreExplicitAndKeepSavedRules() async throws {
        try await withRuntime(FixtureLease()) { collection, original, _ in
            var settings = original
            let rule = LocalTunRule(type: .suffix, value: "app.test", entry: "reject")
            settings.rules = [rule]
            for (mode, action) in [(LocalTunMode.proxy, "proxy"), (.direct, "direct"), (.rules, "reject")] {
                settings.mode = mode
                let restored = try LocalTunSettings.read(settings.encoded())
                #expect(restored.rules == [rule])
                let applied = try await collection.localTun.preview(
                    restored, in: collection, host: "app.test", port: 443, process: nil, bundle: nil)
                #expect(applied.action == action)
                let out = try await collection.localTun.preview(
                    restored, in: collection, host: "outside.test", port: 443, process: nil, bundle: nil)
                #expect(out.reason == "outside")
            }
            settings.mode = .proxy
            settings.defaultEntry = "direct"
            #expect(throws: CaptureFailure.self) { try settings.validate() }
        }
    }

    @Test(.enabled(if: !helpers.isEmpty), arguments: ["sleep", "network", "heartbeat", "quit"])
    func lossOfNetworkOrControllerLeavesTheEntryAlone(_ cause: String) async throws {
        let lease = try FixtureLease()
        try await withRuntime(lease) { collection, settings, _ in
            let runtime = collection.localTun
            let original = collection.entries.map { $0.model.snapshot.instance }
            runtime.start(settings, in: collection)
            try await wait("准备控制会话") { !runtime.busy }
            try #require(runtime.isRunning, "\(runtime.status)")
            switch cause {
            case "sleep": runtime.suspend()
            case "network":
                lease.changeNetwork()
                runtime.networkChanged()
            case "heartbeat": try lease.stop()
            case "quit":
                collection.requestQuit(keepRunning: true)
                let prompt = try #require(collection.selected.model.confirmation)
                #expect(lease.active)
                collection.selected.model.confirmation = nil
                prompt.perform()
            default: Issue.record("错误的测试场景")
            }
            try await wait("撤销接管") { !runtime.ownsCapture }
            #expect(lease.closed && !runtime.isRunning)
            #expect(collection.entries.map { $0.model.snapshot.instance } == original)
            #expect(runtime.recentDecisions.isEmpty && !runtime.dnsCache.attached)
        }
    }

    @Test(.enabled(if: !helpers.isEmpty))
    func failedActivationReleasesTheLeaseAndPreservesSavedSettings() async throws {
        let lease = try FixtureLease(reject: true)
        try await withRuntime(lease) { collection, settings, _ in
            let runtime = collection.localTun
            collection.primary.snapshot.outside = ["relay.app.test"]
            runtime.start(settings, in: collection)
            #expect(!runtime.ownsCapture && !lease.active && !lease.closed)
            collection.primary.snapshot.outside = []
            runtime.start(settings, in: collection)
            try await wait("释放未成功接管的接口") { !runtime.ownsCapture }
            #expect(lease.closed && !runtime.isRunning)
            #expect(runtime.status.contains("模拟路由冲突"))
            #expect(try LocalTunSettings.load(from: collection.primary.store) == settings)
        }
    }
}
