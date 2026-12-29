import AppKit
import SwiftUI
import Testing
@testable import Wataru

@MainActor
@Suite(.timeLimit(.minutes(1)))
struct EntryCollectionTests {
    private func open(_ store: ConfigStore, extensions: ExtensionFixture = ExtensionFixture()) -> EntryCollection {
        EntryCollection(store: store) { store in
            let control = SimulatedControl()
            control.onStart = { [weak control] in control?.current.bridge = try CaptureBridge.fixture() }
            let capture = CaptureController(directory: store.directory,
                                            system: SystemProxyDriver(preferences: ProxyFixture(), verify: { _ in }),
                                            extensions: store.isAdditional ? ExtensionFixture() : extensions)
            return AppModel(store: store, control: control, capture: capture)
        }
    }

    private func transparent(_ config: Configuration) -> Configuration {
        var proposed = config
        proposed.capture.mode = .transparent
        proposed.routes[0].transport = .cloudflare
        proposed.routes[0].hostname = "edge.test"
        return proposed
    }

    private func withCollection(extensions: ExtensionFixture = ExtensionFixture(),
                                _ body: (EntryCollection) async throws -> Void) async throws {
        let directory = FileManager.default.temporaryDirectory.appending(path: UUID().uuidString)
        defer { try? FileManager.default.removeItem(at: directory) }
        let store = ConfigStore(directory: directory)
        let endpoint = Endpoint(name: "出口", serverName: "exit.test", tokenFile: "/fixture/client.token")
        let route = Route(name: "映射 A", endpointID: endpoint.id, dialPort: "57725")
        var config = Configuration(proxy: ProxyConfig(listenPort: "57724"), endpoints: [endpoint],
                                   routes: [route], selectedRouteID: route.id)
        config.policy.mode = .proxy
        config.routePolicy = .locked
        config.limits.connectSeconds = "45"
        _ = try store.save(ConfigRecord(current: config))
        let collection = open(store, extensions: extensions)
        defer {
            collection.endMonitoring()
            for entry in collection.entries {
                entry.model.draftSave?.cancel()
                entry.model.toastTimer?.cancel()
                entry.model.confirmation = nil
            }
        }
        await collection.primary.bootstrap()
        try await body(collection)
    }

    private func addSecond(_ collection: EntryCollection) async throws -> ProxyEntry {
        collection.add(name: "映射 B", port: "40513", copyCurrent: true)
        try #require(collection.entries.count == 2)
        let entry = collection.selected
        try #require(!entry.isPrimary)
        let model = entry.model
        await model.bootstrap()
        try #require(model.snapshot.state == .absent)
        var config = model.config
        config.routes[0].name = "线路 B"
        config.routes[0].dialPort = "40512"
        model.apply(config)
        try #require(model.config == config)
        return entry
    }

    private func start(_ model: AppModel) async throws -> Instance {
        model.start()
        await model.operation?.value
        try #require(model.snapshot.state == .listening)
        return try #require(model.snapshot.instance)
    }

    private func confirm(_ model: AppModel) async throws {
        let prompt = try #require(model.confirmation)
        model.confirmation = nil
        prompt.perform()
        await model.operation?.value
    }

    @Test func periodicChecksBelongToTheEntryNotTheSelectedTabOrACopy() async throws {
        try await withCollection { collection in
            let first = collection.primary
            try #require(first.saveProbes(ProbeOptions(connect: .init(url: "https://check.test/"))))
            first.setPeriodicProbe(seconds: 60)
            let second = try await addSecond(collection)
            #expect(collection.selected.id == second.id)
            #expect(second.model.record.periodicProbeSeconds == nil)
            let copy = try collection.exportBackup()
            #expect(!String(decoding: copy, as: UTF8.self).contains("periodicProbeSeconds"))
            collection.startMonitoring()
            let owner = try await start(first)
            _ = try await start(second.model)
            await first.periodicProbe.task?.value
            let primary = try #require(first.control as? SimulatedControl)
            let other = try #require(second.model.control as? SimulatedControl)
            #expect(primary.calls.filter { $0.action == .probe }.map(\.expected) == [owner])
            #expect(!other.actions.contains(.probe))
            #expect(collection.selected.id == second.id && first.latestProbe.passed == true)
            collection.endMonitoring()
            await first.syncStatus()
            #expect(first.periodicProbe.result == nil && first.periodicProbe.task == nil)
        }
    }

    @Test func duplicateHasIndependentConfigurationAndOnlyOptedInEntryStartsOnReopen() async throws {
        try await withCollection { collection in
            collection.rename("  Cloudflare  ")
            let first = collection.primary
            var config = first.config
            config.preferences.startOnOpen = true
            config.capture = CaptureProfile(mode: .system, serviceIDs: ["test"])
            first.apply(config)
            let second = try await addSecond(collection)
            collection.rename("UU")
            #expect(first.config == config)
            #expect(second.model.config.capture.mode == .manual)
            #expect(!second.model.config.preferences.startOnOpen)
            #expect(second.model.captureModes == [.manual])
            #expect(first.store.stateDirectory != second.model.store.stateDirectory)
            #expect(first.store.uuDirectory != second.model.store.uuDirectory)
            #expect(first.store.cloudflareDirectory != second.model.store.cloudflareDirectory)
            var invalid = second.model.record
            invalid.current.capture = config.capture
            #expect(throws: ConfigStoreError.invalid) { try second.model.store.save(invalid) }

            // 重开只让手动入口自动启动，测试不写入任何系统网络设置。
            config.capture = CaptureProfile()
            config.preferences.startOnOpen = false
            first.apply(config)
            var other = second.model.config
            other.preferences.startOnOpen = true
            other.limits.maxConnections = "32"
            second.model.apply(other)
            let reopened = open(first.store)
            try #require(reopened.entries.count == 2)
            let restored = try #require(reopened.entries.first { $0.id == second.id })
            #expect(reopened.entries.first?.name == "Cloudflare")
            #expect(restored.name == "UU")
            #expect(reopened.primary.config == first.config)
            #expect(restored.model.config == other)
            #expect(reopened.primary.config.selectedRoute?.transport == .tcp)
            #expect(reopened.primary.config.selectedRoute?.dialPort == "57725")
            #expect(restored.model.config.selectedRoute?.transport == .tcp)
            #expect(restored.model.config.selectedRoute?.dialPort == "40512")
            #expect(restored.model.config.launchConfig?.inbound.connectTimeoutMs == 45_000)
            #expect(restored.model.config.launchConfig?.route?.kind == .tcp)
            await reopened.primary.bootstrap()
            await restored.model.bootstrap()
            await restored.model.operation?.value
            #expect(reopened.primary.snapshot.state == .absent)
            #expect(restored.model.snapshot.boundPort == 40513)
            #expect(reopened.hasBackground)
        }
    }

    @Test func changingEntryAsksBeforeDiscardingAnUnsavedForm() async throws {
        try await withCollection { collection in
            let first = collection.primary
            let second = try await addSecond(collection)
            collection.select(collection.entries[0])
            let route = try #require(first.config.selectedRoute)
            first.editor = .route(route)
            first.dirty = true
            let ui = MountedConsole(first, content: EntryManager(collection: collection))
            defer { ui.unmount() }
            let label = "切换到入口 \(second.name)"
            try await ui.waitUntil { ui.enabled(label) }
            let button = try #require(ui.button(label))
            try #require(button.accessibilityPerformPress?() == true)
            try await ui.waitUntil { first.confirmation != nil }
            #expect(collection.selected.isPrimary && first.dirty)
            first.confirmation = nil
            #expect(first.editor == .route(route))
            collection.select(second)
            try await confirm(first)
            #expect(collection.selected.id == second.id)
            #expect(first.editor == nil && !first.dirty)
            #expect(second.model.confirmation == nil && second.model.editor == nil)
        }
    }

    @Test func switchingPreservesEachWizardAndDoesNotTriggerStartup() async throws {
        try await withCollection { collection in
            let first = collection.entries[0]
            collection.add(name: "新入口", port: "0", copyCurrent: false)
            let second = collection.selected
            let model = second.model
            await model.bootstrap()
            try #require(model.showWizard)
            model.wizard.endpoint.name = "待补齐的出口"
            collection.select(first)
            #expect(collection.selected.isPrimary)
            #expect(first.model.record.wizard == nil)
            let reopened = open(first.model.store)
            let draft = try #require(reopened.entries.first { $0.id == second.id })
            reopened.select(draft)
            #expect(draft.model.showWizard)
            #expect(draft.model.wizard.endpoint.name == "待补齐的出口")
            #expect(draft.model.wizard.proxy.listenPort == "0")
            #expect(!collection.hasBackground)
        }
    }

    @Test func collisionsDoNotChangeEitherServiceOrTheSavedBaseline() async throws {
        try await withCollection { collection in
            collection.rename("Alpha")
            let first = collection.primary
            let second = try await addSecond(collection).model
            let a = try await start(first)
            let b = try await start(second)
            let before = second.record
            let control = try #require(second.control as? SimulatedControl)
            let calls = control.actions
            #expect(collection.validationMessage(name: " alpha ", port: "0", renaming: false) != nil)
            #expect(collection.validationMessage(name: "Gamma", port: "0", renaming: false) == nil)
            #expect(collection.validationMessage(name: "Gamma", port: "57724", renaming: false) != nil)
            #expect(collection.validationMessage(name: "Gamma", port: "57725", renaming: false) != nil)

            for port in ["57724", "57725"] {
                var invalid = second.config
                invalid.proxy = ProxyConfig(listenHost: "localhost", listenPort: port)
                second.apply(invalid)
                await second.operation?.value
                #expect(second.issue != nil && second.confirmation == nil)
            }
            var cross = second.config
            cross.routes[0].dialPort = first.config.proxy.listenPort
            second.issue = nil
            second.apply(cross)
            await second.operation?.value
            #expect(second.issue != nil && second.confirmation == nil)
            #expect(first.snapshot.instance == a && second.snapshot.instance == b)
            #expect(second.record == before)
            #expect(try second.store.load() == before)
            #expect(control.actions == calls)
        }
    }

    @Test func stopRestartAndRemoveRequireOwnershipAndLeaveOtherEntryAlone() async throws {
        try await withCollection { collection in
            let first = collection.primary
            #expect(!collection.canRemove)
            let owner = try await start(first)
            let control = try #require(first.control as? SimulatedControl)
            let calls = control.actions
            let second = try await addSecond(collection).model
            let original = try await start(second)
            #expect(!collection.canRemove)
            collection.requestRemoval()
            #expect(second.confirmation == nil)
            var changed = second.config
            changed.limits.maxConnections = "20"
            second.apply(changed)
            await second.operation?.value
            try await confirm(second)
            try #require(second.snapshot.state == .listening)
            #expect(second.snapshot.instance != original)
            second.requestStop()
            try await confirm(second)
            try #require(collection.canRemove)
            collection.requestRemoval()
            let state = second.store.stateDirectory
            try FileManager.default.createDirectory(at: state, withIntermediateDirectories: true)
            let marker = state.appending(path: "client.pid")
            try Data("123\n".utf8).write(to: marker)
            try await confirm(second)
            #expect(collection.entries.count == 2)
            #expect(FileManager.default.fileExists(atPath: marker.path))
            try FileManager.default.removeItem(at: marker)
            collection.requestRemoval()
            try await confirm(second)
            #expect(collection.entries.count == 1 && collection.selected.isPrimary)
            #expect(open(first.store).entries.count == 1)
            #expect(first.snapshot.instance == owner && control.actions == calls)
        }
    }

    @Test(arguments: ["returned", "cancelled", "lost"], [false, true])
    func dynamicPortConflictRejectsTheLaunchEvenIfCleanupIsUnconfirmed(receipt: String, fail: Bool) async throws {
        try await withCollection { collection in
            let second = try await addSecond(collection).model
            let saved = second.config
            var candidate = saved
            candidate.proxy.listenPort = "0"
            let control = try #require(second.control as? SimulatedControl)
            let failure = DesktopError(code: "ERR_CONTROL", message: "未收到完整监管应答")
            control.onStart = {
                control.current.boundPort = Int(collection.primary.config.proxy.listenPort)
                if receipt == "cancelled" { second.cancelStart() }
                if receipt == "lost" { throw DesktopError.offline }
            }
            control.onStop = {
                try Task.checkCancellation()
                #expect(control.calls.last?.expected == control.current.instance)
                #expect(try second.store.load().pending?.phase == .cancelling)
                if fail { throw failure }
            }
            defer { control.onStart = nil; control.onStop = nil }
            second.submit(candidate, launch: true) { Issue.record("冲突的监听不应提交") }
            await second.operation?.value
            await second.syncStatus()
            let stored = try second.store.load()
            #expect(stored.current == saved && stored.configRevision == nil)
            #expect(control.actions.filter { $0 == .start }.count == 1)
            #expect(control.actions.filter { $0 == .stop }.count == 1)
            if fail {
                #expect(stored.pending?.phase == .cancelling && stored.pending?.requestID == control.current.requestID)
                #expect(second.recovery == .cancelledStart && !second.canProbe)
                #expect(second.feedbackMessage.contains(failure.message))
            } else {
                #expect(second.snapshot.state == .absent && stored.pending == nil)
                #expect(second.formErrors["listenPort"]?.contains("冲突") == true)
            }
        }
    }

    @Test(arguments: [false, true])
    func recoveredDynamicConflictRequiresAnExplicitStop(reopen: Bool) async throws {
        try await withCollection { collection in
            let second = try await addSecond(collection)
            let model = second.model
            let saved = model.config
            var candidate = saved
            candidate.proxy.listenPort = "0"
            let control = try #require(model.control as? SimulatedControl)
            control.onStart = {
                control.current.boundPort = Int(collection.primary.config.proxy.listenPort)
                if reopen { control.onSnapshot = { throw DesktopError.conflict } }
                else { control.current.requestID = "another" }
                throw DesktopError.offline
            }
            defer { control.onStart = nil; control.onSnapshot = nil }
            model.submit(candidate, launch: true) { Issue.record("冲突的监听不应提交") }
            await model.operation?.value
            try #require(model.snapshot.state == .unknown && model.record.pending?.phase == .starting)
            #expect(!control.actions.contains(.stop))
            control.onSnapshot = nil
            control.current.requestID = model.record.pending?.requestID

            let workspace = reopen ? open(collection.base) : collection
            defer { if reopen { workspace.endMonitoring() } }
            let recovered = try #require(workspace.entries.first { $0.id == second.id }?.model)
            let active = try #require(recovered.control as? SimulatedControl)
            active.current = control.current
            if reopen { await recovered.bootstrap() } else { await recovered.syncStatus() }
            await recovered.syncStatus()
            let disk = try recovered.store.load()
            #expect(disk.current == saved && disk.configRevision == nil)
            #expect(disk.pending?.phase == .cancelling && disk.pending?.requestID == active.current.requestID)
            #expect(recovered.recovery == .cancelledStart && !recovered.busy && !recovered.canProbe)
            #expect(recovered.feedbackMessage.contains("冲突"))
            #expect(!active.actions.contains(.stop))
            let owner = try #require(active.current.instance)
            recovered.requestStop()
            try await confirm(recovered)
            #expect(active.calls.filter { $0.action == .stop }.compactMap(\.expected) == [owner])
            #expect(recovered.snapshot.state == .absent && recovered.recovery == nil)
            let stopped = try recovered.store.load()
            #expect(stopped.current == saved && stopped.pending == nil)
        }
    }

    @Test func captureAndDeviceReservationsCannotCrossEntryBoundaries() async throws {
        try await withCollection { collection in
            let first = collection.primary
            let second = try await addSecond(collection).model
            var candidate = first.config
            candidate.capture.mode = .transparent
            #expect(throws: DesktopError.self) { try collection.reserve(candidate, for: first) }
            candidate.routes[0].transport = .cloudflare
            candidate.routes[0].hostname = "edge.test"
            candidate.capture.mode = .tun
            candidate.capture.dnsProxy = true
            try collection.reserve(candidate, for: first)
            #expect(throws: DesktopError.self) { try collection.reserve(second.config, for: second) }
            first.reservedConfiguration = nil
            var uu = second.config
            uu.routes[0].transport = .uu
            uu.routes[0].uu = UUDestination(deviceID: "one")
            try collection.reserve(uu, for: second)
            var other = uu
            other.proxy = first.config.proxy
            #expect(throws: DesktopError.self) { try collection.reserve(other, for: first) }
            other.routes[0].uu?.deviceID = "two"
            try collection.reserve(other, for: first)
            #expect(first.snapshot.state == .absent && second.snapshot.state == .absent)
        }
    }

    @Test(arguments: [CaptureMode.transparent, .tun])
    func captureChecksEveryActiveRouteAndScopesConfirmationToTheDialPoint(mode: CaptureMode) async throws {
        try await withCollection { collection in
            let first = collection.primary
            var candidate = first.config
            candidate.capture.mode = mode
            let original = candidate.routes[0].id
            let mapped = try JSONDecoder().decode(Route.self, from: Data(RouteJSON.uuMapping.utf8))
            candidate.routes[0].dialHost = "192.0.2.11"
            candidate.upsert(Endpoint(id: mapped.endpointID, name: "另一个出口", serverName: "second.test",
                                      tokenFile: "/fixture/second"))
            candidate.upsert(mapped)
            #expect(throws: DesktopError.self) { try collection.reserve(candidate, for: first) }
            #expect(first.reservedConfiguration == nil)
            let initial = first.captureReview(for: candidate)
            #expect(initial.needsConfirmation && initial.detail.contains("192.0.2.11:57725"))
            #expect(!initial.detail.contains(mapped.address))
            try #require(first.captureReview(for: candidate).confirmDirect(matching: initial))
            try collection.reserve(candidate, for: first)
            first.reservedConfiguration = nil

            candidate.routePolicy = .automatic
            candidate.policy.rules = [.init(value: "example.test", action: .proxy, routeID: mapped.id)]
            #expect(Participant(planned: candidate).routes.map(\.id) == [original, mapped.id])
            #expect(throws: DesktopError.self) { try collection.reserve(candidate, for: first) }
            #expect(first.captureReview(for: candidate).detail.contains(mapped.address))
            candidate.policy.rules = []
            candidate.routes[1].endpointID = candidate.routes[0].endpointID
            #expect(throws: DesktopError.self) { try collection.reserve(candidate, for: first) }
            candidate.routePolicy = .locked
            try collection.reserve(candidate, for: first)
            first.reservedConfiguration = nil
            for (key, value) in [(\Route.id, "new-route"), (\.dialHost, "192.0.2.19"),
                                 (\.dialPort, "47890"), (\.endpointID, mapped.endpointID)] {
                var changed = candidate
                changed.routes[0][keyPath: key] = value
                changed.selectedRouteID = changed.routes[0].id
                try #require(changed.launchConfig != nil)
                #expect(throws: DesktopError.self) { try collection.reserve(changed, for: first) }
                #expect(first.reservedConfiguration == nil)
            }
        }
    }

    @Test func transparentCaptureAndPeerReservationsCheckEachOtherBeforeEitherStarts() async throws {
        try await withCollection { collection in
            let first = collection.primary
            let second = try await addSecond(collection).model
            var extensionConfig = first.config
            extensionConfig.routes[0].transport = .cloudflare
            extensionConfig.routes[0].hostname = "edge.test"
            extensionConfig.capture.mode = .transparent
            let mapping = second.config
            try collection.reserve(extensionConfig, for: first)
            #expect(throws: DesktopError.self) { try collection.reserve(mapping, for: second) }
            #expect(second.reservedConfiguration == nil)
            first.reservedConfiguration = nil
            first.record.pending = PendingChange(config: extensionConfig)
            #expect(throws: DesktopError.self) { try collection.reserve(mapping, for: second) }
            first.record.pending = nil

            try collection.reserve(mapping, for: second)
            #expect(throws: DesktopError.self) { try collection.reserve(extensionConfig, for: first) }
            second.reservedConfiguration = nil
            second.record.pending = PendingChange(config: mapping)
            #expect(throws: DesktopError.self) { try collection.reserve(extensionConfig, for: first) }
            second.record.pending = nil

            _ = try await start(second)
            #expect(throws: DesktopError.self) { try collection.reserve(extensionConfig, for: first) }
            #expect(!first.captureReview(for: extensionConfig).needsConfirmation)
            #expect(first.reservedConfiguration == nil && second.snapshot.state == .listening)
        }
    }

    @Test func preflightHoldsTheCaptureReservationUntilTheTransactionCompletes() async throws {
        try await withCollection { collection in
            let first = collection.primary
            let second = try await addSecond(collection).model
            let control = try #require(second.control as? SimulatedControl)
            var proposed = first.config
            proposed.capture.mode = .transparent
            proposed.routes[0].transport = .cloudflare
            proposed.routes[0].hostname = "edge.test"
            let (entered, signal) = AsyncStream<Void>.makeStream()
            let (gate, resume) = AsyncStream<Void>.makeStream()
            control.onPreflight = {
                signal.finish()
                for await _ in gate {}
            }
            defer { resume.finish(); control.onPreflight = nil }
            var candidate = second.config
            candidate.proxy.listenPort = "41600"
            candidate.routes[0].dialPort = "41601"
            second.submit(candidate, launch: true) {}
            for await _ in entered {}
            #expect(second.record.pending == nil && second.snapshot.state == .absent)
            #expect(throws: DesktopError.self) { try collection.reserve(proposed, for: first) }
            for port in ["41600", "41601"] {
                #expect(collection.conflict(ProxyConfig(listenPort: port), excluding: first) != nil)
            }
            let dial = Route(dialPort: "41600")
            #expect(collection.conflict(first.config.proxy, excluding: first, routes: [dial]) != nil)
            resume.finish()
            await second.operation?.value
            #expect(second.reservedConfiguration == nil && second.snapshot.state == .listening)
            #expect(throws: DesktopError.self) { try collection.reserve(proposed, for: first) }
            second.requestStop()
            try await confirm(second)
            #expect(second.config == candidate)
            try collection.reserve(proposed, for: first)
            #expect(first.reservedConfiguration == proposed)
        }
    }

    @Test(arguments: [false, true])
    func takeoverRecheckDistinguishesAStoppedListenerFromAFailedStop(stopFailed: Bool) async throws {
        let ext = ExtensionFixture()
        try await withCollection(extensions: ext) { collection in
            let peer = try await addSecond(collection).model
            let first = collection.primary
            let control = try #require(first.control as? SimulatedControl)
            let owner = try await start(first)
            let original = first.config
            let proposed = transparent(original)
            first.apply(proposed)
            await first.operation?.value
            control.failStop = stopFailed
            control.onStop = { peer.ingest(ServiceSnapshot(state: .unknown)) }
            defer { control.onStop = nil }
            try await confirm(first)
            let saved = try first.store.load()
            #expect(saved.current == original && saved.pending?.config == proposed)
            #expect(control.actions.filter { $0 == .start }.count == 1 && ext.activations == 0)
            #expect(first.reservedConfiguration == nil && first.formErrors.isEmpty)
            if stopFailed {
                #expect(first.snapshot.instance == owner && first.recovery == .previousRunning)
                #expect(first.feedbackMessage.contains("停止本地服务失败"))
                return
            }
            #expect(first.snapshot.state == .absent && control.current.state == .absent)
            #expect(first.recovery == .candidate && !first.feedbackMessage.contains("停止本地服务失败"))
            #expect(first.feedbackMessage.contains("原服务已停止") && first.feedbackMessage.contains("无法核实"))
            await peer.syncStatus()
            first.retryCandidate(restore: false)
            await first.operation?.value
            #expect(first.snapshot.state == .listening && first.config == proposed)
            #expect(first.recovery == nil && first.record.pending == nil)
            #expect(ext.sessions.map(\.mode) == [.transparent])
            #expect(control.actions.filter { $0 == .stop }.count == 1)
        }
    }

    @Test(arguments: [ServiceState.absent, .loading, .unknown], [CaptureMode.transparent, .tun])
    func aRemainingExtensionLeaseBlocksThePeerUntilRecovery(state: ServiceState, mode: CaptureMode) async throws {
        try await withCollection { collection in
            let first = collection.primary
            let second = try await addSecond(collection).model
            let ledger = CaptureLedger(directory: first.store.directory)
            let instance = Instance(supervisorID: "previous", runID: "run", state: .listening,
                                    routeID: "route", configRevision: "old")
            var stale = try CaptureLease(CaptureProfile(mode: mode), instance: instance)
            stale.restoring = true
            try ledger.save(stale)
            #expect(first.snapshot.state == .absent)
            first.snapshot = ServiceSnapshot(state: state)
            let control = try #require(second.control as? SimulatedControl)
            second.start()
            await second.operation?.value
            #expect(control.actions == [.snapshot] && second.confirmation == nil)
            #expect(throws: DesktopError.self) { try collection.reserve(second.config, for: second) }
            #expect(try ledger.load()?.owner == stale.owner)
            try ledger.clear()
            first.snapshot = ServiceSnapshot(state: .absent)
            try collection.reserve(second.config, for: second)
            #expect(second.reservedConfiguration == second.config)
        }
    }

    @Test(arguments: ["loading", "unreadable", "mismatch", "unlisted"])
    func extensionAdmissionNeedsACompleteWorkspaceAndKnownPeers(_ condition: String) async throws {
        try await withCollection { collection in
            let first = collection.primary
            var proposed = transparent(first.config)
            // 配置损坏的入口会持有默认监听值，避免静态端口冲突掩盖接管检查。
            proposed.proxy.listenPort = "54013"
            first.apply(proposed)
            if condition == "unlisted" {
                try Data().write(to: first.store.directory.appending(path: "entries"))
            } else {
                let second = try await addSecond(collection).model
                if condition == "unreadable" {
                    try Data("{".utf8).write(to: second.store.directory.appending(path: "config.json"))
                }
            }
            let ext = ExtensionFixture()
            let reopened = open(collection.base, extensions: ext)
            defer { reopened.endMonitoring() }
            let primary = reopened.primary
            let control = try #require(primary.control as? SimulatedControl)
            await primary.bootstrap()
            if condition == "unlisted" {
                try #require(reopened.workspaceIssue != nil)
            } else {
                let peer = try #require(reopened.entries.last?.model)
                if condition == "mismatch" {
                    let other = try #require(peer.control as? SimulatedControl)
                    other.current = ServiceSnapshot(state: .listening, supervisorID: "sup", runID: "other",
                                                    routeID: peer.config.selectedRouteID, configRevision: "foreign")
                }
                if condition != "loading" { await peer.bootstrap() }
                try #require(peer.snapshot.state == (condition == "loading" ? .loading : .unknown))
            }
            try #require(reopened.conflict(primary.config.proxy, excluding: primary, routes: primary.config.routes) == nil)
            primary.start()
            await primary.operation?.value
            #expect(primary.issue != nil && primary.confirmation == nil)
            #expect(ext.activations == 0 && control.actions == [.snapshot])
            #expect(primary.record.pending == nil && primary.snapshot.state == .absent)
            if condition == "unlisted" {
                var remote = primary.config
                remote.capture = .init(mode: .tun, dnsProxy: true)
                #expect(throws: DesktopError.self) { try reopened.reserve(remote, for: primary) }
            }
        }
    }

    @Test(arguments: [false, true])
    func autoStartWaitsForTheStoppedPeerRegardlessOfSnapshotOrder(startPrimary: Bool) async throws {
        try await withCollection { collection in
            let second = try await addSecond(collection).model
            var main = transparent(collection.primary.config)
            main.preferences.startOnOpen = startPrimary
            collection.primary.apply(main)
            var manual = second.config
            manual.preferences.startOnOpen = !startPrimary
            second.apply(manual)
            let ext = ExtensionFixture()
            let reopened = open(collection.base, extensions: ext)
            defer { reopened.endMonitoring() }
            let fast = reopened.entries[startPrimary ? 0 : 1].model
            let slow = reopened.entries[startPrimary ? 1 : 0].model
            let ready = try #require(fast.control as? SimulatedControl)
            let waiting = try #require(slow.control as? SimulatedControl)
            let (entered, signal) = AsyncStream<Void>.makeStream()
            let (gate, resume) = AsyncStream<Void>.makeStream()
            waiting.onSnapshot = { signal.finish(); for await _ in gate {} }
            defer { resume.finish(); waiting.onSnapshot = nil }
            let pending = Task { await slow.bootstrap() }
            for await _ in entered {}
            await fast.bootstrap()
            #expect(fast.issue == nil && fast.confirmation == nil)
            #expect(ready.actions == [.snapshot] && ext.activations == 0)
            resume.finish()
            await pending.value
            await fast.operation?.value
            let checks: [ControlRequest.Action] = startPrimary ? [.snapshot, .snapshot, .snapshot] : []
            #expect(ready.actions == [.snapshot, .preflight, .start] + checks)
            #expect(waiting.actions == [.snapshot])
            #expect(fast.snapshot.state == .listening && slow.snapshot.state == .absent)
            #expect(ext.activations == (startPrimary ? 1 : 0))
        }
    }

    @Test(arguments: [false, true], [false, true])
    func bootstrapJoinsAnExistingFirstSnapshot(refreshPrimary: Bool, cancelled: Bool) async throws {
        try await withCollection { collection in
            _ = try await addSecond(collection)
            var main = transparent(collection.primary.config)
            main.preferences.startOnOpen = true
            collection.primary.apply(main)
            let ext = ExtensionFixture()
            let reopened = open(collection.base, extensions: ext)
            defer { reopened.endMonitoring() }
            let peer = reopened.entries[1].model
            let slow = refreshPrimary ? reopened.primary : peer
            let fast = refreshPrimary ? peer : reopened.primary
            let control = try #require(slow.control as? SimulatedControl)
            let (entered, signal) = AsyncStream<Void>.makeStream()
            let (gate, resume) = AsyncStream<Void>.makeStream()
            control.onSnapshot = { signal.finish(); for await _ in gate {} }
            defer { resume.finish(); control.onSnapshot = nil }
            let refresh = Task { await slow.syncStatus() }
            for await _ in entered {}
            await fast.bootstrap()
            let release = Task {
                if cancelled { refresh.cancel() }
                resume.finish()
            }
            await slow.bootstrap()
            await release.value
            await refresh.value
            await reopened.primary.operation?.value
            #expect(reopened.primary.snapshot.state == .listening && peer.snapshot.state == .absent)
            #expect(reopened.primary.issue == nil && ext.sessions.map(\.mode) == [.transparent])
            let reads: [ControlRequest.Action] = cancelled ? [.snapshot, .snapshot] : [.snapshot]
            let launch: [ControlRequest.Action] = [.preflight, .start, .snapshot, .snapshot, .snapshot]
            #expect(control.actions == reads + (refreshPrimary ? launch : []))
        }
    }

    @Test(arguments: [false, true])
    func autoStartReviewsBothDirectEntriesTogether(primaryFirst: Bool) async throws {
        try await withCollection { collection in
            let other = try await addSecond(collection).model
            var main = collection.primary.config
            main.capture.mode = .transparent
            main.routes[0].dialHost = "192.0.2.20"
            main.preferences.startOnOpen = true
            collection.primary.apply(main)
            var manual = other.config
            manual.routes[0].dialHost = "192.0.2.21"
            manual.preferences.startOnOpen = true
            other.apply(manual)
            let ext = ExtensionFixture()
            let reopened = open(collection.base, extensions: ext)
            defer { reopened.endMonitoring(); reopened.primary.confirmation = nil }
            let first = reopened.primary
            let second = reopened.entries[1].model
            for model in primaryFirst ? [first, second] : [second, first] { await model.bootstrap() }
            await second.operation?.value
            await first.operation?.value
            #expect(second.snapshot.state == .listening && second.confirmation == nil)
            #expect(first.snapshot.state == .absent && ext.activations == 0)
            #expect(first.confirmation?.detail.contains("192.0.2.20:57725") == true)
            #expect(first.confirmation?.detail.contains("192.0.2.21:40512") == true)
            try await confirm(first)
            #expect(first.issue == nil && first.snapshot.state == .listening && second.snapshot.state == .listening)
            #expect(ext.sessions.map(\.mode) == [.transparent])
        }
    }

    @Test func simultaneousStartsOfferConfirmationInsteadOfLosingTheSecondStart() async throws {
        try await withCollection { collection in
            let sibling = try await addSecond(collection).model
            var direct = sibling.config
            direct.routes[0].dialHost = "192.0.2.21"
            sibling.apply(direct)
            collection.primary.apply(transparent(collection.primary.config))
            let ext = ExtensionFixture()
            let reopened = open(collection.base, extensions: ext)
            defer { reopened.endMonitoring() }
            let first = reopened.primary
            let second = reopened.entries[1].model
            await first.bootstrap()
            await second.bootstrap()
            let main = try #require(first.control as? SimulatedControl)
            let peer = try #require(second.control as? SimulatedControl)
            let (gate, resume) = AsyncStream<Void>.makeStream()
            main.onPreflight = { for await _ in gate {} }
            first.start()
            second.start()
            defer { resume.finish() }
            await second.operation?.value
            #expect(second.confirmation?.detail.contains("192.0.2.21:40512") == true)
            #expect(peer.actions == [.snapshot, .preflight] && second.reservation == nil)
            try await confirm(second)
            resume.finish()
            await first.operation?.value
            await second.operation?.value
            #expect(peer.actions == [.snapshot, .preflight, .preflight, .start])
            #expect(main.actions == [.snapshot, .preflight, .start, .snapshot, .snapshot, .snapshot])
            #expect(ext.sessions.map(\.mode) == [.transparent])
            #expect(first.reservedConfiguration == nil && second.reservedConfiguration == nil)
        }
    }

    @Test func networkChangeDuringAnotherSampleDoesNotRevokeQueuedAutoStart() async throws {
        try await withCollection { collection in
            _ = try await addSecond(collection)
            var main = transparent(collection.primary.config)
            main.preferences.startOnOpen = true
            collection.primary.apply(main)
            let reopened = open(collection.base)
            defer { reopened.endMonitoring() }
            let first = reopened.primary
            let control = try #require(first.control as? SimulatedControl)
            await first.bootstrap()
            let (entered, signal) = AsyncStream<Void>.makeStream()
            let (gate, resume) = AsyncStream<Void>.makeStream()
            control.onSnapshot = { signal.finish(); for await _ in gate {} }
            let polling = Task { await first.syncStatus() }
            for await _ in entered {}
            control.onSnapshot = nil
            first.networkEnvironmentChanged(.wifi)
            resume.finish()
            await polling.value
            await reopened.entries[1].model.bootstrap()
            await first.operation?.value
            #expect(first.snapshot.state == .listening)
            let launches = control.calls.filter { $0.action == .start }
            #expect(launches.count == 1 && launches.first?.config?.networkID == first.networkID)
        }
    }

    @Test func queuedAutoStartCannotRepeatAnExplicitFailedStart() async throws {
        try await withCollection { collection in
            _ = try await addSecond(collection)
            var main = collection.primary.config
            main.preferences.startOnOpen = true
            collection.primary.apply(main)
            let reopened = open(collection.base)
            defer { reopened.endMonitoring() }
            let first = reopened.primary
            let control = try #require(first.control as? SimulatedControl)
            await first.bootstrap()
            control.preflightError = DesktopError(code: "ERR_CONFIG", message: "预检失败")
            first.start()
            await first.operation?.value
            try #require(first.issue != nil && first.snapshot.state == .absent)
            control.preflightError = nil
            await reopened.entries[1].model.bootstrap()
            await first.operation?.value
            #expect(control.actions == [.snapshot, .preflight] && first.snapshot.state == .absent)
        }
    }

    @Test func delayedAutoStartCannotReapplyAnOptOutOrAReplacedConfiguration() async throws {
        try await withCollection { collection in
            let sibling = try await addSecond(collection).model
            var direct = sibling.config
            direct.preferences.startOnOpen = true
            sibling.apply(direct)
            let reopened = open(collection.base)
            defer { reopened.endMonitoring() }
            let peer = reopened.entries[1].model
            let control = try #require(peer.control as? SimulatedControl)
            await peer.bootstrap()
            #expect(control.actions == [.snapshot])
            var replacement = peer.config
            replacement.preferences.startOnOpen = false
            replacement.routes[0].dialHost = "192.0.2.22"
            peer.apply(replacement)
            await reopened.primary.bootstrap()
            await peer.operation?.value
            #expect(peer.config == replacement && peer.snapshot.state == .absent)
            #expect(control.actions == [.snapshot])
        }
    }

    @Test func changedPeerCannotReceiveAPreviousPromptsConfirmation() async throws {
        try await withCollection { collection in
            let second = try await addSecond(collection).model
            var config = second.config
            config.routes[0].dialHost = "192.0.2.21"
            second.apply(config)
            _ = try await start(second)
            let first = collection.primary
            let main = try #require(first.control as? SimulatedControl)
            let peer = try #require(second.control as? SimulatedControl)
            first.apply(transparent(first.config))
            first.start()
            await first.operation?.value
            try #require(first.confirmation?.detail.contains("192.0.2.21:40512") == true)
            peer.current.runID = UUID().uuidString
            await second.syncStatus()
            try await confirm(first)
            #expect(first.captureReview(for: first.config).needsConfirmation)
            #expect(main.actions == [.snapshot, .preflight] && first.snapshot.state == .absent)
        }
    }

    @Test func restoringAWorkspaceInvalidatesEvenADelayedDirectConfirmation() async throws {
        try await withCollection { collection in
            _ = try await addSecond(collection)
            let first = collection.primary
            let control = try #require(first.control as? SimulatedControl)
            var config = first.config
            config.routes[0].dialHost = "192.0.2.20"
            config.capture.mode = .transparent
            first.apply(config)
            let backup = try ConfigurationBackup.read(collection.exportBackup())
            first.start()
            await first.operation?.value
            let stale = try #require(first.confirmation)
            try collection.restore(backup)
            #expect(first !== collection.primary && first.confirmation == nil)
            stale.perform()
            await first.operation?.value
            #expect(first.confirmedDirectTCP.isEmpty && first.snapshot.state == .absent)
            #expect(control.actions == [.snapshot, .preflight] && !collection.hasBackground)
        }
    }

    @Test func backgroundEntryShowsItsPendingDirectConfirmationWithoutTakingFocus() async throws {
        try await withCollection { collection in
            let second = try await addSecond(collection)
            var config = second.model.config
            config.routes[0].dialHost = "192.0.2.21"
            config.preferences.startOnOpen = true
            second.model.apply(config)
            let reopened = open(collection.base)
            defer { reopened.endMonitoring() }
            await reopened.primary.bootstrap()
            let background = reopened.entries[1]
            var transparent = reopened.primary.config
            transparent.capture.mode = .transparent
            transparent.routes[0].transport = .cloudflare
            transparent.routes[0].hostname = "edge.test"
            // 读到附加入口的 absent 回执之前，不能假定它没有活动的 TCP 线路。
            #expect(throws: DesktopError.self) { try reopened.reserve(transparent, for: reopened.primary) }
            await background.model.syncStatus()
            try #require(background.model.snapshot.state == .absent)
            try reopened.reserve(transparent, for: reopened.primary)
            await background.model.bootstrap()
            await background.model.operation?.value
            let control = try #require(background.model.control as? SimulatedControl)
            #expect(background.model.confirmation?.detail.contains("192.0.2.21:40512") == true)
            #expect(control.actions == [.snapshot, .snapshot, .preflight] && reopened.selected.isPrimary)
            let ui = MountedConsole(reopened.primary, content: EntryAttention(collection: reopened))
            defer { ui.unmount() }
            let tab = try #require(ui.button("查看入口 \(background.name)"))
            let status: String? = tab.accessibilityValue?()
            #expect(status?.contains("待确认") == true)
            try #require(tab.accessibilityPerformPress?() == true)
            try await ui.waitUntil { reopened.selected.id == background.id }
            try await confirm(background.model)
            #expect(background.model.snapshot.state == .listening)
            #expect(control.actions == [.snapshot, .snapshot, .preflight, .preflight, .start])
            #expect(reopened.primary.reservedConfiguration == transparent)
        }
    }

    @Test(arguments: [CaptureMode.system, .transparent, .tun])
    func delayedAutoStartCannotCaptureAnotherEntrysAccessLogin(_ mode: CaptureMode) async throws {
        try await withCollection { collection in
            let second = try await addSecond(collection)
            var cloud = second.model.config
            cloud.routes[0].transport = .cloudflare
            cloud.routes[0].hostname = "peer.test"
            second.model.apply(cloud)
            collection.add(name: "第三入口", port: "40514", copyCurrent: true)
            let lastID = collection.selected.id
            var main = transparent(collection.primary.config)
            main.capture = .init(mode: mode, serviceIDs: mode == .system ? ["wifi"] : [], dnsProxy: mode == .tun)
            main.preferences.startOnOpen = true
            collection.primary.apply(main)
            let ext = ExtensionFixture()
            ext.current = ExtensionStatus(phase: .connected, dnsEnabled: mode == .tun)
            let reopened = open(collection.base, extensions: ext)
            defer { reopened.endMonitoring() }
            let first = reopened.primary
            let peer = try #require(reopened.entries.first { $0.id == second.id })
            let last = try #require(reopened.entries.first { $0.id == lastID })
            let control = try #require(peer.model.control as? SimulatedControl)
            let owner = try #require(first.control as? SimulatedControl)
            let (entered, signal) = AsyncStream<Void>.makeStream()
            let (gate, resume) = AsyncStream<Void>.makeStream()
            control.onAccess = { signal.finish(); for await _ in gate {} }
            defer { resume.finish(); control.onAccess = nil }
            await first.bootstrap()
            await peer.model.bootstrap()
            reopened.select(peer)
            try #require(reopened.selected.id == peer.id)
            peer.model.requestAccessLogin(cloud.routes[0])
            try #require(peer.model.accessPhase == .browser)
            for await _ in entered {}
            await last.model.bootstrap()
            await first.operation?.value
            #expect(owner.actions == [.snapshot] && first.issue?.contains("Access") == true)
            #expect(ext.activations == 0 && ext.sessions.isEmpty)
            #expect(try first.capture.activeLease() == nil)
            resume.finish()
            await peer.model.operation?.value
            #expect(control.actions.filter { $0 == .cloudflareLogin }.count == 1)
            _ = try await start(first)
            await first.capture.finishReconciliation()
            #expect(first.issue == nil && first.capture.issue == nil)
            #expect(try first.capture.activeLease()?.profile == main.capture)
        }
    }

    @Test(arguments: [CaptureMode.system, .transparent, .tun])
    func accessLoginCannotSlipIntoReservedOrPausedCapture(_ mode: CaptureMode) async throws {
        let ext = ExtensionFixture()
        ext.current = ExtensionStatus(phase: .connected, dnsEnabled: mode == .tun)
        try await withCollection(extensions: ext) { collection in
            let second = try await addSecond(collection).model
            var cloud = second.config
            cloud.routes[0].transport = .cloudflare
            cloud.routes[0].hostname = "peer.test"
            second.apply(cloud)
            let first = collection.primary
            var main = transparent(first.config)
            main.capture = .init(mode: mode, serviceIDs: mode == .system ? ["wifi"] : [], dnsProxy: mode == .tun)
            first.apply(main)
            let owner = try #require(first.control as? SimulatedControl)
            let peer = try #require(second.control as? SimulatedControl)
            peer.onAccess = {}
            defer { peer.onAccess = nil; owner.onAccess = nil }
            first.start()
            try #require(first.reservedConfiguration == main)
            second.requestAccessLogin(cloud.routes[0])
            await second.operation?.value
            #expect(!peer.actions.contains(.cloudflareLogin) && second.issue?.contains("主入口") == true)
            await first.operation?.value
            await first.capture.finishReconciliation()
            let lease = try #require(try first.capture.activeLease())
            let (entered, signal) = AsyncStream<Void>.makeStream()
            let (gate, resume) = AsyncStream<Void>.makeStream()
            owner.onAccess = { signal.finish(); for await _ in gate {} }
            defer { resume.finish() }
            first.requestAccessLogin(main.routes[0])
            let prompt = try #require(first.confirmation)
            first.confirmation = nil
            prompt.perform()
            for await _ in entered {}
            try #require(try first.capture.activeLease() == nil)
            second.requestAccessLogin(cloud.routes[0])
            await second.operation?.value
            #expect(!peer.actions.contains(.cloudflareLogin) && second.issue?.contains("主入口") == true)
            resume.finish()
            await first.operation?.value
            await first.capture.finishReconciliation()
            let restored = try #require(try first.capture.activeLease())
            #expect(restored.owner != lease.owner && restored.profile == main.capture)
            #expect(first.issue == nil && first.capture.issue == nil && first.reservedConfiguration == nil)
            first.requestStop()
            try await confirm(first)
            second.requestAccessLogin(cloud.routes[0])
            await second.operation?.value
            #expect(peer.actions.filter { $0 == .cloudflareLogin }.count == 1)
        }
    }

    @Test func selectingAnEntryAwaitingConfirmationReopensTheHiddenConsole() async throws {
        try await withCollection { collection in
            let peer = try await addSecond(collection).model
            var direct = peer.config
            direct.routes[0].dialHost = "192.0.2.21"
            direct.preferences.startOnOpen = true
            peer.apply(direct)
            var main = transparent(collection.primary.config)
            main.preferences.startOnOpen = true
            collection.primary.apply(main)
            let reopened = open(collection.base)
            defer { reopened.endMonitoring() }
            let first = reopened.primary
            let second = reopened.entries[1]
            await first.bootstrap()
            await second.model.bootstrap()
            await first.operation?.value
            await second.model.operation?.value
            try #require(first.snapshot.state == .listening && second.model.confirmation != nil)
            var opened: UUID?
            reopened.onQuit = { [weak first] in first?.monitoringInBackground = true }
            reopened.openConsole = { [weak reopened] in
                opened = reopened?.selected.id
                reopened?.primary.monitoringInBackground = false
            }
            first.requestQuit(keepRunning: true)
            try #require(first.monitoringInBackground && reopened.selected.isPrimary)
            reopened.select(second)
            #expect(opened == second.id && !first.monitoringInBackground)
            let console = MountedConsole(second.model, content: ConsoleRoot())
            defer { console.unmount() }
            try await console.waitUntil { console.enabled("确认直连并继续") }
            try #require(console.button("取消")?.accessibilityPerformPress?() == true)
            try await console.waitUntil { reopened.canSwitch }
            reopened.select(reopened.entries[0])
            #expect(reopened.selected.isPrimary && second.model.snapshot.state == .absent)
            #expect(second.model.confirmedDirectTCP.isEmpty && first.snapshot.state == .listening)
        }
    }

    @Test func stopAllCannotLeaveAQueuedAutomaticCaptureBehind() async throws {
        try await withCollection { collection in
            let live = try await addSecond(collection)
            var direct = live.model.config
            direct.routes[0].dialHost = "192.0.2.21"
            live.model.apply(direct)
            let instance = try await start(live.model)
            collection.add(name: "第三入口", port: "40514", copyCurrent: true)
            let third = collection.selected
            await third.model.bootstrap()
            var waiting = third.model.config
            waiting.preferences.startOnOpen = true
            third.model.apply(waiting)
            var main = transparent(collection.primary.config)
            main.preferences.startOnOpen = true
            collection.primary.apply(main)
            let ext = ExtensionFixture()
            let reopened = open(collection.base, extensions: ext)
            defer { reopened.endMonitoring() }
            let first = reopened.primary
            let second = try #require(reopened.entries.first { $0.id == live.id }?.model)
            let last = try #require(reopened.entries.first { $0.id == third.id }?.model)
            let owner = try #require(first.control as? SimulatedControl)
            let peer = try #require(second.control as? SimulatedControl)
            peer.current = live.model.snapshot
            let pending = try #require(last.control as? SimulatedControl)
            let (entered, signal) = AsyncStream<Void>.makeStream()
            let (gate, resume) = AsyncStream<Void>.makeStream()
            pending.onPreflight = { signal.finish(); for await _ in gate {} }
            pending.preflightError = DesktopError(code: "ERR_CONFIG", message: "预检失败")
            defer { resume.finish(); pending.onPreflight = nil }
            await first.bootstrap()
            await second.bootstrap()
            let startup = Task { await last.bootstrap() }
            for await _ in entered {}
            try #require(second.snapshot.instance == instance && first.confirmation == nil)
            reopened.requestStopAll()
            try await confirm(first)
            while reopened.stoppingAll { await Task.yield() }
            #expect(first.issue != nil && second.snapshot.instance == instance)
            resume.finish()
            await startup.value
            await first.operation?.value
            #expect(first.confirmation == nil && owner.actions == [.snapshot] && ext.activations == 0)
            #expect(last.snapshot.state == .absent && !pending.actions.contains(.start))
            reopened.requestStopAll()
            try await confirm(first)
            while reopened.stoppingAll { await Task.yield() }
            #expect(!reopened.hasBackground && peer.actions == [.snapshot, .stop])
            #expect(try first.capture.activeLease() == nil)
        }
    }

    @Test func aNewListenerDuringStopAllConfirmationRequiresANewDecision() async throws {
        try await withCollection { collection in
            let first = collection.primary
            let second = try await addSecond(collection).model
            let original = try await start(second)
            collection.requestStopAll()
            try #require(second.confirmation != nil)
            let added = try await start(first)
            try await confirm(second)
            while collection.stoppingAll { await Task.yield() }
            #expect(first.snapshot.instance == added && second.snapshot.instance == original)
            #expect(second.issue == DesktopError.conflict.message)
        }
    }

    @Test func preserveBackgroundAndStopAllAreDistinctFromQuit() async throws {
        try await withCollection { collection in
            let first = collection.primary
            let second = try await addSecond(collection).model
            let a = try await start(first)
            let b = try await start(second)
            var quits = 0
            collection.onQuit = { quits += 1 }
            second.requestQuit(keepRunning: true)
            #expect(quits == 1 && collection.hasBackground)
            #expect(first.snapshot.instance == a && second.snapshot.instance == b)
            collection.requestStopAll()
            #expect(first.snapshot.instance == a && second.snapshot.instance == b)
            try await confirm(second)
            while collection.stoppingAll { await Task.yield() }
            #expect(!collection.hasBackground && quits == 1)
            #expect(first.snapshot.state == .absent && second.snapshot.state == .absent)
        }
    }

    @Test(arguments: [false, true], [false, true])
    func quitShowsTheEntryWithAnUnsavedCancellationAndItsCleanupReply(selected: Bool, compensatingStop: Bool) async throws {
        try await withCollection { collection in
            let first = collection.primary
            let second = try await addSecond(collection).model
            let failed = selected ? second : first
            let peer = selected ? first : second
            let control = try #require(failed.control as? SimulatedControl)
            let lock = failed.store.directory.appending(path: "config.lock")
            let failure = DesktopError(code: "ERR_CLOUDFLARE_CLEANUP", message: "无法确认内置 cloudflared 已全部退出。")
            let failCleanup: () throws -> Void = {
                control.current = ServiceSnapshot(state: .absent)
                throw failure
            }
            control.onStart = {
                try FileManager.default.removeItem(at: lock)
                try FileManager.default.createDirectory(at: lock, withIntermediateDirectories: false)
                failed.cancelStart()
                if !compensatingStop { try failCleanup() }
            }
            control.onStop = failCleanup
            defer { control.onStart = nil; control.onStop = nil; control.onSnapshot = nil }
            failed.start()
            await failed.operation?.value
            try #require(failed.cancellationNeedsSave && failed.snapshot.state == .absent)
            var exited = false
            collection.onQuit = { exited = true }
            if selected {
                // 退出时另一入口仍在查询，等待提示不能变成取消操作的回执。
                peer.reload()
                failed.requestQuit()
                while peer.snapshot.state == .loading || peer.isRefreshing { await Task.yield() }
                #expect(!exited && failed.feedbackMessage.contains(failure.message))
            }
            var opened = false
            collection.openConsole = { opened = true }
            second.requestQuit(keepRunning: selected ? nil : true)
            #expect(!exited && opened && collection.selected.model === failed)
            #expect(peer.issue == nil)
            #expect(failed.issue == failure.message)
            #expect(failed.feedbackMessage.contains("重试保存") && failed.feedbackMessage.contains(failure.message))
            #expect(try failed.store.load().pending?.phase == .starting)

            try FileManager.default.removeItem(at: lock)
            let (queried, signal) = AsyncStream<Void>.makeStream()
            control.onSnapshot = { signal.finish() }
            failed.refresh()
            #expect(!failed.feedbackMessage.contains("重试保存"))
            for await _ in queried {}
            while failed.isRefreshing { await Task.yield() }
            #expect(!failed.saveFailed && failed.recovery == nil)
            #expect(try failed.store.load().pending == nil)
            #expect(failed.feedbackMessage == failure.message)
            failed.requestQuit()
            #expect(exited)
            #expect(control.actions.filter { $0 == .start }.count == 1)
            #expect(control.actions.filter { $0 == .stop }.count == (compensatingStop ? 1 : 0))
        }
    }

    @Test(arguments: [false, true], [false, true])
    func stopAllRequiresEachCleanupReplyEvenWhenTheListenerIsGone(quit: Bool, failFirst: Bool) async throws {
        try await withCollection { collection in
            let first = collection.primary
            let second = try await addSecond(collection).model
            _ = try await start(first)
            _ = try await start(second)
            let failed = failFirst ? first : second
            if !failFirst { collection.select(collection.entries[0]) }
            let presenter = collection.selected.model
            try #require(presenter !== failed)
            let control = try #require(failed.control as? SimulatedControl)
            let failure = DesktopError(code: "ERR_CLOUDFLARE_CLEANUP", message: "无法确认内置 cloudflared 已全部退出。")
            control.onStop = {
                control.current = ServiceSnapshot(state: .absent)
                throw failure
            }
            defer { control.onStop = nil }
            var exited = false
            collection.onQuit = { exited = true }
            if quit { presenter.requestQuit(keepRunning: false) } else { collection.requestStopAll() }
            try await confirm(presenter)
            while collection.stoppingAll { await Task.yield() }
            #expect(!exited && collection.selected.model === failed)
            #expect(failed.snapshot.state == .absent && failed.feedbackMessage.contains(failure.message))
            #expect(control.actions.filter { $0 == .stop }.count == 1)
            #expect(second.snapshot.state == (failFirst ? .listening : .absent))
        }
    }

    @Test(arguments: [false, true])
    func stoppingAllPreservesAnUnrelatedDraftOnCleanupFailure(failFirst: Bool) async throws {
        try await withCollection { collection in
            let first = collection.entries[0]
            let second = try await addSecond(collection)
            _ = try await start(first.model)
            _ = try await start(second.model)
            let failed = failFirst ? first : second
            if !failFirst { collection.select(first) }
            let presenter = collection.selected.model
            try #require(presenter !== failed.model)
            let route = try #require(presenter.config.selectedRoute)
            presenter.editor = .route(route)
            presenter.dirty = true
            let resetID = presenter.formResetID
            let control = try #require(failed.model.control as? SimulatedControl)
            let failure = DesktopError(code: "ERR_CLOUDFLARE_CLEANUP", message: "无法确认内置 cloudflared 已全部退出。")
            control.onStop = {
                control.current = ServiceSnapshot(state: .absent)
                throw failure
            }
            defer { control.onStop = nil }
            collection.requestStopAll()
            try await confirm(presenter)
            while collection.stoppingAll { await Task.yield() }
            #expect(collection.selected.model === presenter && presenter.dirty)
            #expect(presenter.feedbackMessage.contains(failed.name) && presenter.feedbackMessage.contains(failure.message))
            #expect(failed.model.feedbackMessage.contains(failure.message))
            collection.select(failed)
            try #require(presenter.confirmation?.cancel == "继续编辑")
            presenter.confirmation = nil
            #expect(collection.selected.model === presenter && presenter.dirty)
            #expect(presenter.editor == .route(route) && presenter.formResetID == resetID)
            #expect(control.actions.filter { $0 == .stop }.count == 1)
        }
    }

    @Test func anOldStopAllPromptCannotStopAReplacementListener() async throws {
        try await withCollection { collection in
            let first = collection.primary
            let second = try await addSecond(collection).model
            let original = try await start(first)
            let old = try await start(second)
            let control = try #require(second.control as? SimulatedControl)
            collection.requestStopAll()
            control.current.runID = UUID().uuidString
            await second.syncStatus()
            let replacement = try #require(second.snapshot.instance)
            try #require(replacement != old)
            try await confirm(second)
            while collection.stoppingAll { await Task.yield() }
            #expect(first.snapshot.instance == original)
            #expect(second.snapshot.instance == replacement)
            #expect(!control.actions.contains(.stop))
        }
    }
}
