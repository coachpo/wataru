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

private struct PublishedProbe: Decodable, Equatable {
    let id: String
    let seq: Int
    let checkedAtMs: Int
    let ok: Bool
    let available: Bool

    static func read(from file: URL) throws -> [Self] {
        try JSONDecoder().decode([Self].self, from: Data(contentsOf: file))
    }
}

@MainActor
@Suite(.timeLimit(.minutes(1)))
struct RecommendedTests {
    private func fixtures(
        primary: Route = Route(name: "Cloudflare", transport: .cloudflare, hostname: "edge.test"),
        secondary: Route = Route(name: "UU 远程", transport: .uu, uu: UUDestination(deviceID: "device")),
        control: (any DesktopControlling)? = nil,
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
        let collection = EntryCollection(store: store) { AppModel(store: $0, control: control ?? SimulatedControl()) }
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

    private func capturedOwners(in collection: EntryCollection) throws -> [String: Instance] {
        try Dictionary(uniqueKeysWithValues: collection.entries.map { entry in
            (entry.localTunID, try #require(entry.model.snapshot.instance))
        })
    }

    @Test func switchingRecommendedGroupsKeepsProbeSequenceWithinOneCapture() async throws {
        try await fixtures(control: GroupProbeControl()) { store, collection, managed, _ in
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
            let owners = try capturedOwners(in: collection)
            let changes: [(Set<String>, Int?, Int)] = [([auto], 1, 1), ([stable], 2, 2), ([], nil, 0), ([auto], 3, 1)]
            for (targets, sequence, successes) in changes {
                let selected = plan.healthSettings(additionalTargets: targets)
                try health.activate(settings: selected, in: collection, file: file, entries: entries, owners: owners)
                await health.round?.value
                let samples = try PublishedProbe.read(from: file)
                if let sequence {
                    #expect(Set(samples.map(\.id)) == Set(entries.map(\.id)))
                    #expect(samples.allSatisfy { $0.seq == sequence })
                    #expect(health.samples["primary"]?.successes == successes)
                } else {
                    #expect(!health.periodic && samples.isEmpty && health.samples.isEmpty)
                }
            }
            var changed = config
            changed.target.url = "https://probe.test/other"
            try changed.save(to: store, replacing: config)
            let selected = plan.healthSettings(additionalTargets: [stable])
            try health.activate(settings: selected, in: collection, file: file, entries: entries, owners: owners)
            #expect(try PublishedProbe.read(from: file).isEmpty)
            await health.round?.value
            #expect(health.samples["primary"]?.seq == 4 && health.samples["primary"]?.successes == 1)

            let nextFile = store.directory.appending(path: "next-health.json")
            try health.activate(settings: selected, in: collection, file: nextFile, entries: entries, owners: owners)
            #expect(try PublishedProbe.read(from: nextFile).isEmpty)
            await health.round?.value
            #expect(health.samples["primary"]?.seq == 1 && health.samples["primary"]?.successes == 1)

            try LocalTunHealthConfig().save(to: store, replacing: changed)
            try health.activate(settings: selected, in: collection, file: nextFile, entries: entries, owners: owners)
            #expect(!health.periodic && health.samples.isEmpty)
            #expect(try PublishedProbe.read(from: nextFile).isEmpty)
        }
    }

    @Test func switchingRecommendedGroupsPreservesRecoveryOnlyForContinuousInstances() async throws {
        let control = GroupProbeControl()
        try await fixtures(control: control) { store, collection, managed, _ in
            let config = LocalTunHealthConfig(enabled: true, target: ProbeTarget(url: "https://probe.test/ok"),
                                              thresholds: LocalTunHealthPolicy(failures: 2, recoveries: 2))
            try config.save(to: store, replacing: .init())
            let health = collection.localTun.health
            defer { health.stop() }
            let file = store.directory.appending(path: "health.json")
            let custom = LocalTunGroup(name: "自建", members: ["primary"])
            let settings = LocalTunSettings(defaultEntry: custom.target, fakeIP: true, domains: ["site.test"],
                                            groups: [custom])
            let plan = try managed.plan(for: settings, in: collection)
            let auto = plan.healthSettings(additionalTargets: [RecommendedGroups.target(.auto)])
            let stable = plan.healthSettings(additionalTargets: [RecommendedGroups.target(.stable)])
            let entries = try plan.settings.resolve(in: collection, additionalTargets: [RecommendedGroups.target(.auto)])
            var owners = try capturedOwners(in: collection)

            try health.activate(settings: auto, in: collection, file: file, entries: entries, owners: owners)
            await health.round?.value
            control.failing = true
            try health.refresh(settings: auto, in: collection, using: config)
            await health.round?.value
            let unstable = try PublishedProbe.read(from: file)
            #expect(unstable.count == 2 && unstable.allSatisfy { $0.seq == 2 && !$0.ok && $0.available })

            try health.activate(settings: stable, in: collection, file: file, entries: entries, owners: owners)
            #expect(try PublishedProbe.read(from: file) == unstable)
            await health.round?.value
            let failed = try PublishedProbe.read(from: file)
            #expect(failed.count == 2 && failed.allSatisfy { $0.seq == 3 && !$0.ok && !$0.available })

            control.failing = false
            let secondary = collection.entries[1]
            secondary.model.snapshot.runID = UUID().uuidString
            owners[secondary.localTunID] = try #require(secondary.model.snapshot.instance)
            try health.activate(settings: auto, in: collection, file: file, entries: entries, owners: owners)
            #expect(try PublishedProbe.read(from: file) == failed.filter { $0.id == "primary" })
            await health.round?.value
            let recovering = try PublishedProbe.read(from: file)
            #expect(recovering.count == 2 && recovering.allSatisfy { $0.seq == 4 && $0.ok })
            #expect(recovering.first { $0.id == "primary" }?.available == false)
            #expect(recovering.first { $0.id == secondary.localTunID }?.available == true)

            try health.activate(settings: stable, in: collection, file: file, entries: entries, owners: owners)
            await health.round?.value
            let recovered = try PublishedProbe.read(from: file)
            #expect(recovered.count == 2 && recovered.allSatisfy { $0.seq == 5 && $0.ok && $0.available })
            #expect(health.samples["primary"]?.successes == 2)

            let primaryOnly = plan.healthSettings(additionalTargets: [])
            try health.activate(settings: primaryOnly, in: collection, file: file, entries: entries, owners: owners)
            let cancelled = health.round
            #expect(try PublishedProbe.read(from: file) == recovered.filter { $0.id == "primary" })
            try health.activate(settings: auto, in: collection, file: file, entries: entries, owners: owners)
            await cancelled?.value
            await health.round?.value
            #expect(health.samples["primary"]?.seq == 6 && health.samples["primary"]?.successes == 3)
            #expect(health.samples[secondary.localTunID]?.successes == 1)
        }
    }

    @Test func groupSwitchAndLiveRebindingRetireOnlyTheReplacedComponentOrSession() async throws {
        let control = GroupProbeControl()
        try await fixtures(control: control) { store, collection, managed, _ in
            let config = LocalTunHealthConfig(enabled: true, target: ProbeTarget(url: "https://probe.test/ok"),
                                              thresholds: LocalTunHealthPolicy(failures: 2, recoveries: 2))
            try config.save(to: store, replacing: .init())
            let health = collection.localTun.health
            defer { health.stop() }
            let file = store.directory.appending(path: "health.json")
            let settings = LocalTunSettings(defaultEntry: "primary", fakeIP: true, domains: ["site.test"])
            let plan = try managed.plan(for: settings, in: collection)
            let auto = plan.healthSettings(additionalTargets: [RecommendedGroups.target(.auto)])
            let stable = plan.healthSettings(additionalTargets: [RecommendedGroups.target(.stable)])
            let entries = try plan.settings.resolve(in: collection, additionalTargets: [RecommendedGroups.target(.auto)])
            let owners = try capturedOwners(in: collection)
            let primary = collection.primary
            let selected = try #require(primary.config.selectedRoute)
            let secondary = collection.entries[1]
            let uu = secondary.model
            func metrics(_ component: Int, other: Int) -> Metrics {
                let alternate = RouteHealth(id: "other", endpointID: selected.endpointID, kind: "tcp",
                                            state: "ready", generation: other)
                let route = RouteHealth(id: selected.id, endpointID: selected.endpointID, kind: "cloudflare",
                                        state: "ready", generation: component)
                return Metrics(seq: 1, sampleTimeMs: 1, upBytes: 0, downBytes: 0, activeCount: 0,
                               tunnels: [], routes: [alternate, route], activeRouteID: alternate.id)
            }
            primary.snapshot.metrics = metrics(1, other: 1)
            let connected = UUStatus(session: .connected, identity: .authorized, generation: 1, route: .p2p,
                                     componentGeneration: 7)
            uu.snapshot.transport = connected
            try health.activate(settings: auto, in: collection, file: file, entries: entries, owners: owners)
            await health.round?.value
            let initial = try PublishedProbe.read(from: file)
            try #require(initial.count == 2 && initial.allSatisfy { $0.available && $0.seq == 1 })

            primary.snapshot.metrics = nil
            uu.snapshot.transport = nil
            try health.checkBindings(in: collection)
            #expect(try PublishedProbe.read(from: file) == initial)
            try health.refresh(settings: auto, in: collection, using: config)
            await health.round?.value
            primary.snapshot.metrics = metrics(1, other: 2)
            uu.snapshot.transport = connected
            try health.checkBindings(in: collection)
            let before = try PublishedProbe.read(from: file)
            #expect(before.count == 2 && before.allSatisfy { $0.available && $0.seq == 2 })
            #expect(health.samples.values.allSatisfy { $0.successes == 2 })

            primary.snapshot.metrics = metrics(2, other: 2)
            control.failing = true
            try health.activate(settings: stable, in: collection, file: file, entries: entries, owners: owners)
            #expect(try PublishedProbe.read(from: file) == before.filter { $0.id == secondary.localTunID })
            await health.round?.value
            let firstFailure = try PublishedProbe.read(from: file)
            #expect(firstFailure.count == 2 && firstFailure.allSatisfy { !$0.ok && $0.seq == 3 })
            #expect(firstFailure.first { $0.id == "primary" }?.available == false)
            #expect(firstFailure.first { $0.id == secondary.localTunID }?.available == true)

            uu.snapshot.transport?.generation = 2
            try health.checkBindings(in: collection)
            #expect(try PublishedProbe.read(from: file) == firstFailure.filter { $0.id == "primary" })
            try health.refresh(settings: stable, in: collection, using: config)
            await health.round?.value
            let failed = try PublishedProbe.read(from: file)
            #expect(failed.count == 2 && failed.allSatisfy { !$0.available && !$0.ok && $0.seq == 4 })
            #expect(health.samples[secondary.localTunID]?.failures == 1)
            control.failing = false
            for seq in 5...6 {
                try health.refresh(settings: stable, in: collection, using: config)
                await health.round?.value
                let restored = try PublishedProbe.read(from: file)
                #expect(restored.count == 2 && restored.allSatisfy { $0.ok && $0.seq == seq })
                #expect(restored.first { $0.id == "primary" }?.available == (seq == 6))
                #expect(restored.first { $0.id == secondary.localTunID }?.available == true)
            }
            primary.snapshot.metrics = metrics(3, other: 2)
            control.failing = true
            try health.refresh(settings: stable, in: collection, using: config)
            await health.round?.value
            let replaced = try PublishedProbe.read(from: file)
            #expect(replaced.count == 2 && replaced.allSatisfy { !$0.ok && $0.seq == 7 })
            #expect(replaced.first { $0.id == "primary" }?.available == false)
            #expect(replaced.first { $0.id == secondary.localTunID }?.available == true)
            uu.snapshot.transport?.componentGeneration = 8
            try health.checkBindings(in: collection)
            #expect(try PublishedProbe.read(from: file).map(\.id) == ["primary"])
            #expect(try capturedOwners(in: collection) == owners)
        }
    }

    @Test func aLateProbeCannotRestoreWithdrawnHealthEvenIfTheNextSnapshotLacksMetrics() async throws {
        let control = GroupProbeControl()
        try await fixtures(control: control) { store, collection, _, _ in
            let config = LocalTunHealthConfig(enabled: true, target: ProbeTarget(url: "https://probe.test/ok"))
            try config.save(to: store, replacing: .init())
            let health = collection.localTun.health
            defer { health.stop() }
            let file = store.directory.appending(path: "health.json")
            let secondary = collection.entries[1]
            let group = LocalTunGroup(name: "自建", members: [secondary.localTunID])
            let settings = LocalTunSettings(defaultEntry: group.target, fakeIP: true, domains: ["site.test"], groups: [group])
            let entries = try settings.resolve(in: collection)
            let owners = try capturedOwners(in: collection)
            let model = secondary.model
            model.snapshot.transport = UUStatus(session: .connected, identity: .authorized, generation: 1,
                                                route: .p2p, componentGeneration: 4)
            try health.activate(settings: settings, in: collection, file: file, entries: entries, owners: owners)
            await health.round?.value
            try #require(health.samples[secondary.localTunID]?.available == true)

            let (requests, gate) = AsyncStream<CheckedContinuation<Void, Never>>.makeStream()
            var waiting = requests.makeAsyncIterator()
            control.reply = { owner, result in
                var response = result
                response.routeID = owner.routeID
                response.componentGeneration = 4
                await withCheckedContinuation { wait in gate.yield(wait) }
                return response
            }
            try health.refresh(settings: settings, in: collection, using: config)
            let held = await waiting.next()
            let release = try #require(held)
            do {
                defer { release.resume() }
                model.snapshot.transport?.generation = 2
                try health.checkBindings(in: collection)
                #expect(try PublishedProbe.read(from: file).isEmpty)
                model.snapshot.transport = nil
            }
            await health.round?.value
            #expect(health.samples.isEmpty && !health.checking)
            #expect(try PublishedProbe.read(from: file).isEmpty)

            model.snapshot.transport = UUStatus(session: .connected, identity: .authorized, generation: 2,
                                                route: .p2p, componentGeneration: 5)
            let selected = try #require(model.snapshot.routeID)
            for (route, component) in [("other", 5), (selected, 4), (selected, 5)] {
                control.reply = { _, result in
                    var response = result
                    response.routeID = route
                    response.componentGeneration = component
                    return response
                }
                try health.refresh(settings: settings, in: collection, using: config)
                await health.round?.value
                let published = try PublishedProbe.read(from: file)
                if route == selected && component == 5 {
                    #expect(published.count == 1 && published.first?.seq == 5 && published.first?.available == true)
                    #expect(health.samples[secondary.localTunID]?.successes == 1)
                } else {
                    #expect(published.isEmpty && health.samples.isEmpty)
                }
            }
        }
    }

    /// 运行中更换线路不换监听。旧线路的结果立即撤回，再按新线路从头取样；入口换了进程才失去资格。
    @Test func switchingTheLineRestartsItsHealthRecordWithoutANewCapture() async throws {
        let control = GroupProbeControl()
        try await fixtures(control: control) { store, collection, _, _ in
            let config = LocalTunHealthConfig(enabled: true, target: ProbeTarget(url: "https://probe.test/ok"))
            try config.save(to: store, replacing: .init())
            let health = collection.localTun.health
            defer { health.stop() }
            let file = store.directory.appending(path: "health.json")
            let secondary = collection.entries[1]
            let group = LocalTunGroup(name: "自建", members: [secondary.localTunID])
            let settings = LocalTunSettings(defaultEntry: group.target, fakeIP: true, domains: ["site.test"], groups: [group])
            let entries = try settings.resolve(in: collection)
            let owners = try capturedOwners(in: collection)
            let model = secondary.model
            try health.activate(settings: settings, in: collection, file: file, entries: entries, owners: owners)
            await health.round?.value
            let initial = try PublishedProbe.read(from: file)
            try #require(initial.map(\.seq) == [1])

            let original = try #require(owners[secondary.localTunID])
            model.record.configRevision = UUID().uuidString
            model.snapshot.configRevision = model.record.configRevision
            let switched = try #require(model.snapshot.instance)
            try #require(switched != original && switched.sharesListener(with: original))
            try health.checkBindings(in: collection)
            #expect(try PublishedProbe.read(from: file).isEmpty)
            try health.refresh(settings: settings, in: collection, using: config)
            await health.round?.value
            #expect(try PublishedProbe.read(from: file).map(\.seq) == [2])
            #expect(health.samples[secondary.localTunID]?.successes == 1 && control.probed.last == switched)

            // 切换组不丢掉新线路的记录。
            try health.activate(settings: settings, in: collection, file: file, entries: entries, owners: owners)
            #expect(try PublishedProbe.read(from: file).map(\.seq) == [2])
            await health.round?.value
            #expect(health.samples[secondary.localTunID]?.successes == 2)

            model.snapshot.runID = UUID().uuidString
            try health.checkBindings(in: collection)
            try health.refresh(settings: settings, in: collection, using: config)
            await health.round?.value
            #expect(try PublishedProbe.read(from: file).isEmpty && control.probed.last == switched)
        }
    }

    @Test(arguments: [false, true])
    func groupActivationWhileUnknownOnlyResumesTheCapturedInstance(switching: Bool) async throws {
        let control = GroupProbeControl()
        try await fixtures(control: control) { store, collection, managed, _ in
            let config = LocalTunHealthConfig(enabled: true, target: ProbeTarget(url: "https://probe.test/ok"))
            try config.save(to: store, replacing: .init())
            let health = collection.localTun.health
            defer { health.stop() }
            let file = store.directory.appending(path: "health.json")
            let settings = LocalTunSettings(defaultEntry: "primary", fakeIP: true, domains: ["site.test"])
            let plan = try managed.plan(for: settings, in: collection)
            let auto = plan.healthSettings(additionalTargets: [RecommendedGroups.target(.auto)])
            let stable = plan.healthSettings(additionalTargets: [RecommendedGroups.target(.stable)])
            let entries = try plan.settings.resolve(in: collection, additionalTargets: [RecommendedGroups.target(.auto)])
            let owners = try capturedOwners(in: collection)
            let secondary = collection.entries[1]
            let original = secondary.model.snapshot
            let owner = try #require(original.instance)
            var before: [PublishedProbe] = []
            if switching {
                try health.activate(settings: auto, in: collection, file: file, entries: entries, owners: owners)
                await health.round?.value
                before = try PublishedProbe.read(from: file)
                try #require(before.count == 2)
            }

            secondary.model.snapshot = ServiceSnapshot(state: .unknown)
            try health.activate(settings: stable, in: collection, file: file, entries: entries, owners: owners)
            #expect(try PublishedProbe.read(from: file) == before.filter { $0.id == "primary" })
            await health.round?.value
            #expect(health.periodic && health.samples[secondary.localTunID] == nil)
            #expect(try PublishedProbe.read(from: file).map(\.id) == ["primary"])
            #expect(control.probed.filter { $0 == owner }.count == (switching ? 1 : 0))

            secondary.model.snapshot = original
            try health.refresh(settings: stable, in: collection, using: config)
            await health.round?.value
            let resumed = try PublishedProbe.read(from: file)
            #expect(resumed.count == 2 && resumed.allSatisfy { $0.ok && $0.available })
            #expect(health.samples["primary"]?.successes == (switching ? 3 : 2))
            #expect(health.samples[secondary.localTunID]?.successes == 1)
            #expect(control.probed.filter { $0 == owner }.count == (switching ? 2 : 1))

            secondary.model.snapshot.runID = UUID().uuidString
            let replacement = try #require(secondary.model.snapshot.instance)
            try health.activate(settings: auto, in: collection, file: file, entries: entries, owners: owners)
            #expect(try PublishedProbe.read(from: file) == resumed.filter { $0.id == "primary" })
            await health.round?.value
            #expect(try PublishedProbe.read(from: file).map(\.id) == ["primary"])
            try health.refresh(settings: auto, in: collection, using: config)
            await health.round?.value
            #expect(!control.probed.contains(replacement))
            #expect(try PublishedProbe.read(from: file).map(\.id) == ["primary"])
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
