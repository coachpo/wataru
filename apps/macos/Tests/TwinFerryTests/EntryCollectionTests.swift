import AppKit
import SwiftUI
import Testing
@testable import TwinFerry

@MainActor
@Suite(.timeLimit(.minutes(1)))
struct EntryCollectionTests {
    private func open(_ store: ConfigStore) -> EntryCollection {
        EntryCollection(store: store) { AppModel(store: $0, control: SimulatedControl()) }
    }

    private func withCollection(_ body: (EntryCollection) async throws -> Void) async throws {
        let directory = FileManager.default.temporaryDirectory.appending(path: UUID().uuidString)
        defer { try? FileManager.default.removeItem(at: directory) }
        let store = ConfigStore(directory: directory)
        let endpoint = Endpoint(name: "出口", serverName: "exit.test", tokenFile: "/fixture/client.token")
        let route = Route(name: "映射 A", endpointID: endpoint.id, dialPort: "57725", externalProvider: .cloudflare)
        var config = Configuration(proxy: ProxyConfig(listenPort: "57724"), endpoints: [endpoint],
                                   routes: [route], selectedRouteID: route.id)
        config.policy.mode = .proxy
        config.routePolicy = .locked
        config.limits.connectSeconds = "45"
        _ = try store.save(ConfigRecord(current: config))
        let collection = open(store)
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
        config.routes[0].externalProvider = .uu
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
            #expect(reopened.primary.config.selectedRoute?.provider == .cloudflare)
            #expect(restored.model.config.selectedRoute?.provider == .uu)
            #expect(restored.model.config.launchConfig?.connectTimeoutMs == 45_000)
            #expect(restored.model.config.launchConfig?.routes.first?.kind == .tcp)
            await reopened.primary.bootstrap()
            await restored.model.bootstrap()
            await restored.model.operation?.value
            #expect(reopened.primary.snapshot.state == .absent)
            #expect(restored.model.snapshot.boundPort == 40513)
            #expect(reopened.hasBackground)
        }
    }

    @Test func entryBarChangesSelectionOnlyAfterDiscardingAnUnsavedForm() async throws {
        try await withCollection { collection in
            let first = collection.primary
            let second = try await addSecond(collection)
            collection.select(collection.entries[0])
            let route = try #require(first.config.selectedRoute)
            first.editor = .route(route)
            first.dirty = true
            let ui = MountedConsole(first, content: EntryBar(collection: collection))
            defer { ui.unmount() }
            try await ui.waitUntil { ui.enabled(second.name) }
            let button = try #require(ui.button(second.name))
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

    @Test func captureAndDeviceReservationsCannotCrossEntryBoundaries() async throws {
        try await withCollection { collection in
            let first = collection.primary
            let second = try await addSecond(collection).model
            var candidate = first.config
            candidate.capture.mode = .transparent
            #expect(throws: DesktopError.self) { try collection.reserve(candidate, for: first) }
            candidate.routes[0].isExternal = false
            candidate.routes[0].hostname = "edge.test"
            candidate.capture.mode = .tun
            try collection.reserve(candidate, for: first)
            #expect(throws: DesktopError.self) { try collection.reserve(second.config, for: second) }
            first.reservedConfiguration = nil
            var uu = second.config
            uu.routes[0].isExternal = false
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
