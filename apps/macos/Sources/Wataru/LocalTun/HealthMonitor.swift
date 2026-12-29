import Foundation
import Observation

/// 每个会话只发布本次实际参与选路的组员。普通诊断和 URL-Test 使用不同的请求、探测标识和结果。
@MainActor @Observable
final class LocalTunHealth {
    private(set) var samples: [String: HealthSample] = [:]
    private(set) var issue: String?
    private(set) var checking = false
    private(set) var workspace: URL?
    private(set) var members: [LocalTunEntry] = []
    private(set) var periodic = false
    private var config = LocalTunHealthConfig()
    private var file: URL?
    private var generation = UUID()
    private var sequence = 0
    private var owners: [String: Instance] = [:]
    @ObservationIgnored private var timer: Task<Void, Never>?
    @ObservationIgnored private(set) var round: Task<Void, Never>?

    func activate(settings: LocalTunSettings, in collection: EntryCollection, file: URL,
                  entries: [LocalTunEntry]) throws {
        let store = collection.primary.store
        let continuing = periodic && self.file == file
        let previous = continuing && workspace == store.directory ? samples : [:]
        reset(for: file)
        workspace = store.directory
        let config = try LocalTunHealthConfig.load(from: store)
        let ids = Set(settings.groups.filter(\.enabled).flatMap(\.members))
        members = entries.filter { ids.contains($0.id) }
        guard config.enabled else {
            if continuing { try publish(to: file) }
            return
        }
        // 切组不打断同代组员的连续失败和恢复计数，也不刷新上次探测的有效期。
        let participating = Set(members.map(\.id))
        for entry in collection.entries where participating.contains(entry.localTunID) {
            let id = entry.localTunID
            let owner = entry.model.snapshot.instance
            owners[id] = owner
            if config == self.config, let sample = previous[id], sample.belongs(to: owner) {
                samples[id] = sample
            }
        }
        try publish(to: file)
        guard !members.isEmpty else { return }
        self.config = config
        periodic = true
        startRound(in: collection)
    }

    private func publish(to file: URL) throws {
        try LocalTunFiles.publish(JSONEncoder().encode(samples.values.sorted { $0.id < $1.id }), to: file)
    }

    func stop() {
        reset(for: nil)
    }

    private func reset(for file: URL?) {
        generation = UUID()
        timer?.cancel()
        round?.cancel()
        timer = nil
        round = nil
        // 每次接管独占一个文件。切换组或暂时没有组员时，运行中的选路引擎仍记得各入口的上次序号。
        if self.file != file { sequence = 0 }
        self.file = file
        periodic = false
        checking = false
        members = []
        owners = [:]
        samples = [:]
        issue = nil
    }

    /// 未启用主动选路时的手动检查只在面板展示，不改变运行中的组选择。
    func refresh(settings: LocalTunSettings, in collection: EntryCollection,
                 using requested: LocalTunHealthConfig) throws {
        guard !checking else { return }
        let store = collection.primary.store
        guard try LocalTunHealthConfig.load(from: store) == requested else { throw ConfigStoreError.conflict }
        _ = try requested.request()
        if periodic {
            guard workspace == store.directory, config == requested else { throw ConfigStoreError.conflict }
        } else {
            if workspace != store.directory || requested != config { samples = [:] }
            workspace = store.directory
            config = requested
            let ids = Set(settings.groups.filter(\.enabled).flatMap(\.members))
            members = collection.entries.filter { ids.contains($0.localTunID) }.compactMap {
                try? LocalTunSettings.eligibleEntry($0)
            }
            guard !members.isEmpty else { throw CaptureFailure("没有符合要求且正在监听的策略组入口。") }
        }
        startRound(in: collection)
    }

    private func startRound(in collection: EntryCollection) {
        timer?.cancel()
        let current = UUID()
        generation = current
        checking = true
        let members = members
        let config = config
        let expected = periodic ? owners : nil
        round = Task { [weak self, weak collection] in
            guard let collection else { return }
            let results = await withTaskGroup(of: (String, HealthMeasurement?).self) { tasks in
                for member in members {
                    tasks.addTask {
                        let value = await LocalTunHealth.measure(member, config: config, in: collection, expected: expected)
                        return (member.id, value)
                    }
                }
                var results: [String: HealthMeasurement] = [:]
                for await (id, value) in tasks { results[id] = value }
                return results
            }
            guard let self, generation == current, !Task.isCancelled else { return }
            checking = false
            guard workspace == collection.primary.store.directory else {
                stop()
                return
            }
            var next: [String: HealthSample] = [:]
            sequence += 1
            for (id, measurement) in results {
                guard let entry = collection.entries.first(where: { $0.localTunID == id }),
                      entry.model.snapshot.instance == measurement.instance else { continue }
                var sample = samples[id] ?? HealthSample(id: id)
                sample.record(measurement, sequence: sequence, policy: config.thresholds)
                next[id] = sample
            }
            samples = next
            issue = nil
            guard periodic, let file else { return }
            do {
                try publish(to: file)
            } catch {
                issue = "无法发布检测结果。请核对本地 TUN 运行目录。"
            }
            let delay = config.thresholds.intervalSeconds
            timer = Task { [weak self, weak collection] in
                do { try await Task.sleep(for: .seconds(delay)) } catch { return }
                guard let self, let collection, generation == current,
                      workspace == collection.primary.store.directory else { return }
                startRound(in: collection)
            }
        }
    }

    private static func measure(_ member: LocalTunEntry, config: LocalTunHealthConfig,
                                in collection: EntryCollection, expected: [String: Instance]?) async -> HealthMeasurement? {
        guard !Task.isCancelled,
              let entry = collection.entries.first(where: { $0.localTunID == member.id }),
              (try? LocalTunSettings.eligibleEntry(entry)) == member,
              let owner = entry.model.snapshot.instance, entry.model.canProbe,
              let probe = try? config.request() else { return nil }
        if let expected {
            guard let registered = expected[member.id], registered.supervisorID == owner.supervisorID,
                  registered.routeID == owner.routeID, registered.configRevision == owner.configRevision else { return nil }
        }
        let model = entry.model
        let request = ControlRequest(action: .probe, expected: owner, probe: probe)
        let response: ProbeResponse
        do {
            response = try await model.control.send(request, using: model.config.runtime)
        } catch {
            guard !Task.isCancelled, model.snapshot.instance == owner else { return nil }
            return HealthMeasurement(instance: owner, stage: .local)
        }
        guard !Task.isCancelled, model.snapshot.instance == owner,
              (try? LocalTunSettings.eligibleEntry(entry)) == member,
              response.probeID == probe.probeID, response.results.count == 1, let item = response.results.first,
              item.probeID == probe.probeID, item.caseID == probe.cases.first?.caseID,
              item.protocol == .connect, item.outcome != .cancelled else { return nil }
        let success = item.stage == .response && item.outcome == .succeeded && item.code == nil &&
            item.httpStatus == probe.cases.first?.expectedStatus
        return HealthMeasurement(instance: owner, latency: success ? item.elapsedMs : nil,
                                 stage: item.stage, status: item.httpStatus)
    }
}
