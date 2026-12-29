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
    private var pending: [String: HealthOwner] = [:]
    @ObservationIgnored private var timer: Task<Void, Never>?
    @ObservationIgnored private(set) var round: Task<Void, Never>?

    func activate(settings: LocalTunSettings, in collection: EntryCollection, file: URL,
                  entries: [LocalTunEntry], owners: [String: Instance]) throws {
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
        // 归属由接管时的核验确定。切组时短暂缺样只中断该成员的连续计数，不丢失原代的探测资格。
        self.owners = owners
        let participating = Set(members.map(\.id))
        for entry in collection.entries where participating.contains(entry.localTunID) {
            let id = entry.localTunID
            if config == self.config, let owner = owners[id],
               entry.model.snapshot.instance?.sharesListener(with: owner) == true,
               let sample = previous[id], sample.belongs(to: entry.model.snapshot) {
                samples[id] = sample
            }
        }
        try publish(to: file)
        guard !members.isEmpty else { return }
        self.config = config
        periodic = true
        startRound(in: collection)
    }

    /// 即使组和监听未变，也要在下一轮前撤回旧组件的结果。记录在途检查期间观察到的代次，
    /// 以免整轮汇总时恰好缺样，又采纳迟到的结果。
    func checkBindings(in collection: EntryCollection) throws {
        guard periodic, let file else { return }
        let previousCount = samples.count
        for member in members {
            let id = member.id
            guard let entry = collection.entries.first(where: { $0.localTunID == id }),
                  let current = HealthOwner.observed(in: entry.model.snapshot) else {
                samples[id] = nil
                pending[id] = nil
                continue
            }
            if let sample = samples[id], !sample.belongs(to: entry.model.snapshot) { samples[id] = nil }
            if let started = pending[id] { pending[id] = started.combining(current) }
        }
        if samples.count != previousCount { try publish(to: file) }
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
        pending = [:]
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
        let expected = Dictionary(uniqueKeysWithValues: members.compactMap { member -> (String, HealthOwner)? in
            guard let entry = collection.entries.first(where: { $0.localTunID == member.id }),
                  let owner = HealthOwner.observed(in: entry.model.snapshot),
                  // 更换线路后仍是同一个监听，按新线路重新取样；换了监管者或进程就不再是核对过的入口。
                  !periodic || owners[member.id]?.sharesListener(with: owner.instance) == true else { return nil }
            return (member.id, owner)
        })
        pending = expected
        round = Task { [weak self, weak collection] in
            guard let collection else { return }
            let results = await withTaskGroup(of: (String, HealthMeasurement?).self) { tasks in
                for member in members {
                    guard let owner = expected[member.id] else { continue }
                    tasks.addTask {
                        let value = await LocalTunHealth.measure(member, config: config, in: collection, owner: owner)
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
                guard let observed = pending[id], measurement.owner.covers(observed),
                      let entry = collection.entries.first(where: { $0.localTunID == id }),
                      measurement.owner.matches(entry.model.snapshot) else { continue }
                var sample = samples[id] ?? HealthSample(id: id)
                sample.record(measurement, sequence: sequence, policy: config.thresholds)
                next[id] = sample
            }
            pending = [:]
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
                                in collection: EntryCollection, owner: HealthOwner) async -> HealthMeasurement? {
        guard !Task.isCancelled,
              let entry = collection.entries.first(where: { $0.localTunID == member.id }),
              (try? LocalTunSettings.eligibleEntry(entry)) == member,
              owner.matches(entry.model.snapshot), entry.model.canProbe,
              let probe = try? config.request() else { return nil }
        let model = entry.model
        let request = ControlRequest(action: .probe, expected: owner.instance, probe: probe)
        let response: ProbeResponse
        do {
            response = try await model.control.send(request, using: model.config.runtime)
        } catch {
            guard !Task.isCancelled, owner.matches(model.snapshot) else { return nil }
            return HealthMeasurement(owner: owner, stage: .local)
        }
        guard !Task.isCancelled,
              (try? LocalTunSettings.eligibleEntry(entry)) == member,
              response.probeID == probe.probeID, response.results.count == 1, let item = response.results.first,
              item.probeID == probe.probeID, item.caseID == probe.cases.first?.caseID,
              item.protocol == .connect, item.outcome != .cancelled,
              let confirmed = owner.confirming(item), confirmed.matches(model.snapshot) else { return nil }
        let success = item.stage == .response && item.outcome == .succeeded && item.code == nil &&
            item.httpStatus == probe.cases.first?.expectedStatus
        return HealthMeasurement(owner: confirmed, latency: success ? item.elapsedMs : nil,
                                 stage: item.stage, status: item.httpStatus)
    }
}
