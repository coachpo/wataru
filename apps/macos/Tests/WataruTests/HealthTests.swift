import Foundation
import Testing
@testable import Wataru

@MainActor
final class GroupProbeControl: DesktopControlling {
    var failing = false
    var reply: (@MainActor (Instance, ProbeProgress) async -> ProbeProgress)?
    private(set) var probed: [Instance] = []

    func call<T: Decodable & Sendable>(
        _ request: ControlRequest, using runtime: RuntimeConfig, progress: ProgressHandler?
    ) async throws -> T {
        try #require(request.action == .probe)
        let owner = try #require(request.expected)
        probed.append(owner)
        if failing { throw DesktopError.offline }
        let probe = try #require(request.probe)
        let item = try #require(probe.cases.first)
        var result = ProbeProgress(probeID: probe.probeID, caseID: item.caseID, protocol: item.protocol,
                                   stage: .response, outcome: .succeeded, httpStatus: 200, elapsedMs: 42)
        if let reply { result = await reply(owner, result) }
        return try #require(ProbeResponse(probeID: probe.probeID, results: [result]) as? T)
    }
}

@MainActor
struct HealthTests {
    @Test func explicitOptInAndWorkspaceSeparation() throws {
        let root = FileManager.default.temporaryDirectory.appending(path: UUID().uuidString)
        defer { try? FileManager.default.removeItem(at: root) }
        let store = ConfigStore(directory: root)
        let original = try LocalTunHealthConfig.load(from: store)
        #expect(original.policy == nil)
        #expect(throws: CaptureFailure.self) { try original.request() }
        var config = LocalTunHealthConfig(enabled: true, target: ProbeTarget(url: "https://probe.test/ok"))
        config.thresholds.timeoutSeconds = 4
        try config.save(to: store, replacing: original)
        #expect(try LocalTunHealthConfig.load(from: store) == config)
        #expect(try LocalTunHealthConfig.load(from: ConfigStore(directory: root.appending(path: "other"))) == original)
        #expect(throws: ConfigStoreError.self) { try original.save(to: store, replacing: original) }
        let request = try config.request()
        #expect(request.deadlineMs == 4000)
        #expect(request.cases.count == 1 && request.cases.first?.protocol == .connect)
        #expect(ProbeRequest(ProbeOptions(connect: config.target))?.deadlineMs == 75_000)
        #expect(try config.request().probeID != request.probeID)
        for url in ["https://user:pass@probe.test/", "http://probe.test/", "https://example.test/a#fragment"] {
            config.target.url = url
            #expect(throws: CaptureFailure.self) { try config.request() }
        }
        config.target.url = "https://probe.test/"
        config.thresholds.timeoutSeconds = 0
        #expect(throws: CaptureFailure.self) { try config.request() }
    }

    @Test func failureAndRecoveryAreConsecutiveAndInstanceScoped() throws {
        let owner = Instance(supervisorID: "host", runID: "first", state: .listening,
                             routeID: "route", configRevision: "config")
        let config = LocalTunHealthPolicy(failures: 2, recoveries: 2)
        var sample = HealthSample(id: "primary")
        let success = HealthMeasurement(owner: HealthOwner(instance: owner), latency: 23, stage: .response, status: 204)
        let failed = HealthMeasurement(owner: HealthOwner(instance: owner), stage: .target)
        for (index, pair) in [(success, true), (failed, true), (success, true), (failed, true), (failed, false),
                              (success, false), (failed, false), (success, false), (success, true)].enumerated() {
            sample.record(pair.0, sequence: index + 1, policy: config)
            #expect(sample.available == pair.1)
        }
        var other = owner
        other.runID = "next"
        sample.record(HealthMeasurement(owner: HealthOwner(instance: other), stage: .transport), sequence: 10, policy: config)
        #expect(!sample.available && sample.failures == 1 && sample.successes == 0)
        let data = try JSONEncoder().encode(sample)
        let fields = try #require(JSONSerialization.jsonObject(with: data) as? [String: Any])
        #expect(Set(fields.keys) == ["id", "available", "ok", "seq", "checkedAtMs"])
        #expect(fields["seq"] as? Int == 10)
    }
}

extension NativeIntegrationTests {
    @Test(.enabled(if: TestCore.isAvailable), arguments: [false, true])
    func healthChecksUseTheSelectedTunnelAndIsolateCounters(cancel: Bool) async throws {
        try await withFixture { store, runtime, identity, ports, _ in
            let route = Route(name: "测试", endpointID: identity.id, dialPort: String(ports.exit))
            let base = "https://127.0.0.1:\(ports.secure)"
            var config = Configuration(runtime: runtime, proxy: .init(listenPort: "0"), endpoints: [identity],
                                       routes: [route], selectedRouteID: route.id,
                                       probes: ProbeOptions(connect: ProbeTarget(url: base + "/ok")))
            config.routePolicy = .locked
            config.policy.mode = .proxy
            _ = try store.save(ConfigRecord(current: config))
            let collection = EntryCollection(store: store)
            let model = collection.primary
            await model.bootstrap()
            let health = collection.localTun.health
            let group = LocalTunGroup(name: "自动", members: ["primary"])
            let settings = LocalTunSettings(defaultEntry: group.target, fakeIP: true, domains: ["example.test"], groups: [group])
            let file = store.directory.appending(path: "round.json")
            try await withRunningEntries([model]) {
                defer { health.stop() }
                let members = try settings.resolve(in: collection)
                let owners = ["primary": try #require(model.snapshot.instance)]
                try health.activate(settings: settings, in: collection, file: file, entries: members, owners: owners)
                #expect(!health.checking && health.round == nil && !FileManager.default.fileExists(atPath: file.path))
                let target = ProbeTarget(url: base + "/ok")
                var options = LocalTunHealthConfig(enabled: true, target: target)
                options.thresholds.intervalSeconds = 5
                try options.save(to: store, replacing: .init())
                try health.activate(settings: settings, in: collection, file: file, entries: members, owners: owners)
                await health.round?.value
                let sample = try #require(health.samples["primary"])
                #expect(sample.ok && sample.available && sample.latencyMs != nil && sample.statusCode == 200)
                #expect(sample.seq == 1)
                let bytes = try Data(contentsOf: file)
                #expect(!String(decoding: bytes, as: UTF8.self).contains("https://"))
                let snapshot = try await model.readSnapshot()
                let metrics = try #require(snapshot.metrics)
                let component = try #require(metrics.routes?.first { $0.id == route.id }?.generation)
                #expect(metrics.upBytes == 0 && metrics.downBytes == 0 && metrics.activeCount == 0)
                #expect(model.probe.passed == nil)
                try health.refresh(settings: settings, in: collection, using: options)
                await health.round?.value
                #expect(health.samples["primary"]?.seq == 2)
                if !cancel {
                    let tick = ContinuousClock.now + .seconds(12)
                    while health.samples["primary"]?.seq == 2 {
                        try #require(ContinuousClock.now < tick)
                        try await Task.sleep(for: .milliseconds(50))
                    }
                    #expect(health.samples["primary"]?.seq == 3)
                }
                health.stop()
                let previous = options
                options.target.url = base + "/pending"
                options.thresholds.timeoutSeconds = cancel ? 30 : 5
                try options.save(to: store, replacing: previous)
                try health.activate(settings: settings, in: collection, file: file, entries: members, owners: owners)
                let pending = health.round
                let deadline = ContinuousClock.now + .seconds(8)
                while !FileManager.default.fileExists(atPath: store.directory.appending(path: "waiting").path) {
                    try #require(ContinuousClock.now < deadline)
                    try await Task.sleep(for: .milliseconds(10))
                }
                model.runCheck()
                if cancel { health.stop() }
                await pending?.value
                if cancel {
                    #expect(health.samples.isEmpty && !health.checking)
                    #expect(try Data(contentsOf: file) == Data("[]".utf8))
                } else {
                    let timeout = try #require(health.samples["primary"])
                    #expect(!timeout.available && !timeout.ok && timeout.failures == 1)
                }
                let until = ContinuousClock.now + .seconds(10)
                while model.probe.isRunning && ContinuousClock.now < until { try await Task.sleep(for: .milliseconds(10)) }
                #expect(model.probe.passed == true)
                #expect(model.probe.selectedResult?.routeID == route.id)
                #expect(model.probe.selectedResult?.componentGeneration == component)
                #expect((try await model.readSnapshot()).metrics?.activeCount == 0)
            }
        }
    }
}
