import Foundation
import Testing
@testable import Wataru

private actor RecommendedRecorder {
    private(set) var updates = [Int?]()
    var reject = false
    func failUpdates() { reject = true }

    func run(_ request: RecommendedRequest) throws -> RecommendedSnapshot {
        if request.action == .update {
            updates.append(request.port)
            if reject { throw URLError(.notConnectedToInternet) }
        }
        let bundled = request.action != .update
        return RecommendedSnapshot(source: "offline", url: "https://example.test/release",
                                   version: bundled ? "one" : "two", digest: String(repeating: "a", count: 64),
                                   count: 120, bundled: bundled, domains: ["example.test", "ai.test"])
    }
}

@MainActor
@Suite(.timeLimit(.minutes(1)))
struct RecommendedTests {
    private func fixtures(
        primary: Route = Route(name: "Cloudflare", transport: .cloudflare, hostname: "edge.test"),
        secondary: Route = Route(name: "UU 远程", transport: .uu, uu: UUDestination(deviceID: "device")),
        _ body: (ConfigStore, EntryCollection, RecommendedStore, RecommendedRecorder) async throws -> Void
    ) async throws {
        let directory = FileManager.default.temporaryDirectory.appending(path: UUID().uuidString)
        defer { try? FileManager.default.removeItem(at: directory) }
        let store = ConfigStore(directory: directory)
        for (destination, source) in [(store, primary), (store.child(id: UUID()), secondary)] {
            let ep = Endpoint(name: "测试", serverName: "exit.test", tokenFile: "/fixture/unused")
            var route = source
            route.endpointID = ep.id
            var config = Configuration(proxy: ProxyConfig(listenPort: "0"), endpoints: [ep],
                                       routes: [route], selectedRouteID: route.id)
            config.policy.mode = .proxy
            config.routePolicy = .locked
            _ = try destination.save(ConfigRecord(current: config, configRevision: UUID().uuidString))
        }
        let collection = EntryCollection(store: store) { AppModel(store: $0, control: SimulatedControl()) }
        defer { collection.endMonitoring() }
        try #require(collection.entries.count == 2)
        for (index, entry) in collection.entries.enumerated() {
            let model = entry.model
            model.snapshot = ServiceSnapshot(state: .listening, supervisorID: UUID().uuidString,
                                             runID: UUID().uuidString, routeID: model.config.selectedRouteID,
                                             configRevision: model.record.configRevision,
                                             boundAddress: "127.0.0.1", boundPort: 37021 + index)
        }
        let recorder = RecommendedRecorder()
        let managed = RecommendedStore(runner: { _, request in try await recorder.run(request) })
        managed.activate(store, in: collection)
        defer { managed.deactivate() }
        try await body(store, collection, managed, recorder)
    }

    @Test func firstRunOfflineUsesPackagedGeoSnapshotAndRecoversCorruptCache() async throws {
        let runtime = RuntimeConfig(corePath: try TestCore.path())
        let root = FileManager.default.temporaryDirectory.appending(path: UUID().uuidString)
        try FileManager.default.createDirectory(at: root, withIntermediateDirectories: false)
        defer { try? FileManager.default.removeItem(at: root) }
        let file = root.appending(path: "recommended.json")
        let lookup = RecommendedRequest(action: .status, path: file.path)
        let first = try await RecommendedClient.run(runtime, lookup)
        #expect(first.bundled)
        #expect(first.count > 0 && first.digest.count == 64)
        #expect(first.domains.contains("openai.com") && first.domains.contains("github.com"))
        #expect(!FileManager.default.fileExists(atPath: file.path))
        try Data("not a snapshot".utf8).write(to: file)
        await #expect(throws: CaptureFailure.self) { try await RecommendedClient.run(runtime, lookup) }
        let restored = try await RecommendedClient.run(runtime, RecommendedRequest(action: .restore, path: file.path))
        #expect(first == restored)
        #expect(try await RecommendedClient.run(runtime, lookup) == first)
    }

    @Test func optInSeedsAnEmptyDraftAndUsesVerifiedListenersOnly() async throws {
        try await fixtures { store, collection, managed, recorder in
            let original = try store.load()
            #expect(!managed.isEnabled)
            #expect(managed.preferences.nextCheck == nil)
            await managed.perform(.status)
            #expect(await recorder.updates.isEmpty)
            let secondary = collection.entries[1]
            let initial = try managed.enable(with: LocalTunSettings())
            #expect(initial.fakeIP && initial.domains == ["example.test", "ai.test"])
            #expect(initial.groups.isEmpty && initial.rules.isEmpty)
            #expect(managed.preferences.autoUpdate && managed.preferences.intervalHours == 24)
            #expect(!managed.preferences.blockAds)
            #expect(try LocalTunSettings.load(from: store) == LocalTunSettings())
            let plan = try managed.plan(for: initial, in: collection)
            #expect(managed.preferences.strategy == .auto)
            #expect(initial.defaultEntry == RecommendedGroups.target(.auto))
            let group = try #require(plan.settings.groups.first(where: { $0.mode == .auto }))
            #expect(group.members == [secondary.localTunID, "primary"])
            #expect(plan.routing?.stable == RecommendedGroups.target(.stable))
            #expect(plan.routing?.proxy == group.target)
            #expect(plan.healthSettings(additionalTargets: []).groups.map(\.mode) == [.auto, .stable])
            let endpoints = try plan.settings.resolve(in: collection, additionalTargets: plan.targets)
            #expect(Set(endpoints.map(\.port)) == [37021, 37022])
            #expect(try store.load().current == original.current)
            secondary.model.snapshot.state = .absent
            let single = try managed.plan(for: initial, in: collection)
            #expect(single.settings.groups.count == 4)
            #expect(single.settings.groups.allSatisfy { $0.members == ["primary"] })
            #expect(single.routing?.proxy == group.target)
            collection.primary.snapshot.configRevision = UUID().uuidString
            #expect(throws: CaptureFailure.self) { try managed.plan(for: initial, in: collection) }
            await managed.perform(.update)
            #expect(await recorder.updates.isEmpty)
            #expect(managed.issue != nil)
        }
    }

    @Test func strategyChoicesAndUserOverridesSurviveRecovery() async throws {
        try await fixtures { store, collection, managed, recorder in
            let secondary = collection.entries[1]
            let custom = LocalTunGroup(name: "我的策略", mode: .balance, members: ["primary"])
            let override = LocalTunRule(type: .domain, value: "site.test", entry: "direct")
            let user = LocalTunSettings(defaultEntry: "direct", fakeIP: true, domains: ["site.test"],
                                        rules: [override], groups: [custom])
            try user.save(to: store)
            await managed.perform(.status)
            #expect(try managed.enable(with: user) == user)
            for mode in [RecommendedStrategy.auto, .balance, .fallback, .stable] {
                try managed.configure { $0.strategy = mode }
                let plan = try managed.plan(for: user, in: collection)
                let expected = RecommendedGroups.target(try #require(mode.mode))
                #expect(plan.settings.groups.first == custom)
                #expect(plan.settings.groups.count == 5)
                #expect(plan.routing?.proxy == expected)
                #expect(plan.settings.rules == user.rules)
                #expect(plan.settings.domains == user.domains)
            }
            try managed.configure {
                $0.blockAds = true
                $0.strategy = .fixed
                $0.fixedEntry = "primary"
                $0.stableEntry = secondary.localTunID
                $0.intervalHours = 2
            }
            managed.activate(store, in: collection)
            let fixed = try managed.plan(for: user, in: collection)
            #expect(fixed.routing?.proxy == "primary" && fixed.routing?.stable == secondary.localTunID)
            #expect(fixed.routing?.blockAds == true)
            #expect(fixed.healthSettings(additionalTargets: []).groups == user.groups)
            collection.primary.snapshot.boundPort = 39223
            await managed.perform(.update)
            #expect(await recorder.updates == [39223])
            #expect(managed.snapshot?.version == "two")
            let lastSuccess = managed.preferences.lastSuccess
            await recorder.failUpdates()
            await managed.perform(.update)
            #expect(managed.snapshot?.version == "two")
            #expect(managed.preferences.lastSuccess == lastSuccess)
            #expect(managed.issue != nil)
            secondary.model.snapshot.state = .absent
            #expect(throws: CaptureFailure.self) { try managed.plan(for: user, in: collection) }
            await managed.perform(.restore)
            #expect(managed.snapshot?.version == "one")
            #expect(managed.preferences.strategy == .auto)
            #expect(managed.preferences.intervalHours == 24)
            #expect(!managed.preferences.blockAds)
            #expect(managed.isEnabled)
            #expect(try LocalTunSettings.load(from: store) == user)
            try managed.configure { $0.enabled = false }
            let disabled = try managed.plan(for: user, in: collection)
            #expect(disabled.routing == nil)
            #expect(disabled.healthSettings(additionalTargets: []) == user)
        }
    }

    @Test func presetsAreSelectableWithoutSubscriptionAndOnlyReferencedGroupsAreProbed() async throws {
        try await fixtures { store, collection, managed, _ in
            let generated = managed.groups(in: collection)
            #expect(Set(generated.map(\.target)) == RecommendedGroups.targets)
            #expect(RecommendedGroups.targets.count == 4)
            let fallback = try #require(generated.first(where: { $0.mode == .fallback }))
            let stable = try #require(generated.first(where: { $0.mode == .stable }))
            #expect(fallback.members == [collection.entries[1].localTunID, "primary"])
            #expect(stable.members == ["primary", collection.entries[1].localTunID])
            let custom = LocalTunGroup(name: fallback.name, mode: .balance, members: ["primary"])
            let rule = LocalTunRule(type: .suffix, value: "site.test", entry: stable.target)
            let input = LocalTunSettings(defaultEntry: "direct", fakeIP: true, domains: ["site.test"],
                                         rules: [rule], groups: [custom])
            try input.save(to: store)
            let plan = try managed.plan(for: input, in: collection)
            #expect(plan.routing == nil)
            #expect(plan.settings.groups.first == custom)
            #expect(try LocalTunSettings.load(from: store) == input)
            #expect(plan.healthSettings(additionalTargets: []).groups.map(\.target) == [custom.target, stable.target])
            let health = plan.healthSettings(additionalTargets: [fallback.target])
            #expect(Set(health.groups.map(\.target)) == [custom.target, stable.target, fallback.target])
            let entries = try plan.settings.resolve(in: collection, additionalTargets: [fallback.target])
            #expect(entries.count == 2)
            var review = SubscriptionReview()
            for group in generated {
                review.mapping["代理"] = group.target
                #expect(review.valid("代理", in: collection, settings: input))
                #expect(input.targetName(group.target, in: collection) == group.name)
            }
            review.mapping["DIRECT"] = fallback.target
            #expect(!review.valid("DIRECT", in: collection, settings: input))
            collection.entries.forEach { $0.model.snapshot.state = .absent }
            #expect(managed.groups(in: collection).isEmpty)
            #expect(!review.valid("代理", in: collection, settings: input))
            let missing = try managed.plan(for: input, in: collection)
            #expect(throws: CaptureFailure.self) { try missing.settings.resolve(in: collection) }
        }
    }

    @Test func switchingRecommendedGroupsKeepsProbeSequenceWithinOneCapture() async throws {
        try await fixtures { store, collection, managed, _ in
            struct Published: Decodable {
                let id: String
                let seq: Int
            }
            let config = LocalTunHealthConfig(enabled: true, target: ProbeTarget(url: "https://probe.test/ok"))
            try config.save(to: store, replacing: .init())
            let health = collection.localTun.health
            defer { health.stop() }
            let file = store.directory.appending(path: "health.json")
            let settings = LocalTunSettings(defaultEntry: "primary", fakeIP: true, domains: ["site.test"])
            let plan = try managed.plan(for: settings, in: collection)
            let auto = RecommendedGroups.target(.auto)
            let stable = RecommendedGroups.target(.stable)
            let entries = try plan.settings.resolve(in: collection, additionalTargets: [auto])
            let changes: [(Set<String>, Int?)] = [([auto], 1), ([stable], 2), ([], nil), ([auto], 3)]
            for (targets, sequence) in changes {
                let selected = plan.healthSettings(additionalTargets: targets)
                try health.activate(settings: selected, in: collection, file: file, entries: entries)
                await health.round?.value
                let samples = try JSONDecoder().decode([Published].self, from: Data(contentsOf: file))
                if let sequence {
                    #expect(Set(samples.map(\.id)) == Set(entries.map(\.id)))
                    #expect(samples.allSatisfy { $0.seq == sequence })
                } else {
                    #expect(!health.periodic && samples.isEmpty)
                }
            }
        }
    }

    @Test(arguments: [false, true])
    func tcpMappingsKeepEntryOrderRegardlessOfName(reverse: Bool) async throws {
        let routes = [Route(name: "Cloudflare", dialPort: "57725"), Route(name: "UU 远程", dialPort: "40512")]
        try await fixtures(primary: routes[reverse ? 1 : 0], secondary: routes[reverse ? 0 : 1]) {
            store, collection, managed, _ in
            let secondary = collection.entries[1].localTunID
            let order = ["primary", secondary]
            let groups = managed.groups(in: collection)
            #expect(groups.count == 4)
            #expect(groups.allSatisfy { $0.members == order })
            try managed.configure {
                $0.strategy = .fallback
                $0.fallbackOrder = [secondary, "primary"]
            }
            managed.activate(store, in: collection)
            let fallback = managed.groups(in: collection).first { $0.mode == .fallback }
            #expect(fallback?.members == [secondary, "primary"])
            #expect(try RecommendedEntries(collection).downloadPort(for: managed.preferences) == 37022)
            collection.entries[1].model.record.current.routePolicy = .automatic
            let remaining = managed.groups(in: collection)
            #expect(remaining.count == 4)
            #expect(remaining.allSatisfy { $0.members == ["primary"] })
        }
    }

    @Test func reopeningPreservesSavedChoiceAndFallbackOrderUsesIDs() async throws {
        try await fixtures { store, collection, managed, _ in
            let file = store.directory.appending(path: "recommended-preferences.json")
            try managed.configure {
                $0.enabled = true
                $0.autoUpdate = false
                $0.strategy = .fallback
                $0.intervalHours = 5
            }
            let saved = try Data(contentsOf: file)
            managed.activate(store, in: collection)
            #expect(managed.preferences.strategy == .fallback)
            #expect(managed.preferences.intervalHours == 5)
            #expect(try Data(contentsOf: file) == saved)
            let secondary = collection.entries[1]
            let chosen = ["primary", secondary.localTunID]
            try managed.configure { $0.fallbackOrder = chosen }
            managed.activate(store, in: collection)
            #expect(managed.preferences.fallbackOrder == chosen)
            secondary.model.record.entryName = "新名称"
            secondary.model.snapshot.boundPort = 38901
            let input = LocalTunSettings(defaultEntry: "primary", fakeIP: true, domains: ["site.test"])
            let plan = try managed.plan(for: input, in: collection)
            #expect(plan.routing?.proxy == RecommendedGroups.target(.fallback))
            #expect(plan.settings.groups.first(where: { $0.mode == .fallback })?.members == chosen)
            #expect(try plan.settings.resolve(in: collection).contains(LocalTunEntry(id: secondary.localTunID, port: 38901)))
            await managed.perform(.restore)
            #expect(managed.preferences.strategy == .auto)
            #expect(managed.preferences.fallbackOrder == nil)
            #expect(managed.groups(in: collection).first(where: { $0.mode == .fallback })?.members == Array(chosen.reversed()))
        }
    }

    @Test func expiredScheduleChecksOnceAndManualDisableSuppressesNewRequests() async throws {
        try await fixtures { store, collection, managed, recorder in
            await managed.perform(.status)
            _ = try managed.enable(with: LocalTunSettings())
            let due = try #require(managed.preferences.nextCheck)
            managed.deactivate()
            let next = RecommendedStore(runner: { _, request in try await recorder.run(request) }, now: { due })
            let loading = collection.entries[1].model
            collection.primary.snapshot.state = .absent
            loading.snapshot.state = .starting
            next.activate(store, in: collection)
            defer { next.deactivate() }
            let deadline = ContinuousClock.now.advanced(by: .seconds(5))
            while !next.waitingForEntry {
                try #require(ContinuousClock.now < deadline, "未等待代理启动")
                await Task.yield()
            }
            #expect(next.preferences.lastAttempt == nil)
            #expect(await recorder.updates.isEmpty)
            loading.snapshot.state = .listening
            while next.preferences.lastSuccess == nil {
                try #require(ContinuousClock.now < deadline, "入口已就绪但未按计划检查")
                await Task.yield()
            }
            #expect(!next.waitingForEntry)
            #expect(await recorder.updates == [37022])
            #expect(next.preferences.nextCheck == due.addingTimeInterval(24 * 3600))
            try next.configure { $0.autoUpdate = false }
            next.activate(store, in: collection)
            #expect(next.preferences.nextCheck == nil)
            #expect(next.preferences.lastSuccess == due)
            #expect(await recorder.updates == [37022])
        }
    }
}
