import Foundation

/// 选路进程只接收阈值和测量结果，不接收检测网址或凭据。
struct LocalTunHealthPolicy: Codable, Equatable, Sendable {
    var intervalSeconds = 60
    var timeoutSeconds = 10
    var failures = 3
    var recoveries = 2
    var toleranceMs = 100
    var holdSeconds = 60
    var preferPrimary = true

    var valid: Bool {
        (5...86400).contains(intervalSeconds) && (1...75).contains(timeoutSeconds)
            && (1...20).contains(failures) && (1...20).contains(recoveries)
            && (0...10000).contains(toleranceMs) && (0...86400).contains(holdSeconds)
    }
}

/// 用户确认过的检测目标属于当前工作区，不从导入文件或订阅接收联网意图。
struct LocalTunHealthConfig: Codable, Equatable, Sendable {
    var enabled = false
    var target = ProbeTarget()
    var thresholds = LocalTunHealthPolicy()

    var policy: LocalTunHealthPolicy? { enabled ? thresholds : nil }

    var error: String? {
        guard thresholds.valid else { return "检查参数超出允许范围。" }
        if !enabled && target.url.isEmpty { return nil }
        if let message = target.error(for: .connect) { return message }
        if target.targetComponents?.fragment != nil { return "请移除网址中的片段标记。" }
        if !target.expectedText.isEmpty { return "健康检查只校验 HTTPS 和响应状态码。" }
        return nil
    }

    func request() throws -> ProbeRequest {
        guard error == nil, var probe = ProbeRequest(ProbeOptions(connect: target)) else {
            throw CaptureFailure(error ?? "请先填写 HTTPS 检查目标。")
        }
        probe.deadlineMs = thresholds.timeoutSeconds * 1000
        return probe
    }

    private static func url(_ store: ConfigStore) -> URL {
        store.directory.appending(path: "local-tun-health.json")
    }

    static func load(from store: ConfigStore) throws -> Self {
        do {
            let config = try JSONDecoder().decode(Self.self, from: Data(contentsOf: url(store)))
            if let error = config.error { throw CaptureFailure(error) }
            return config
        } catch CocoaError.fileReadNoSuchFile { return Self() }
    }

    func save(to store: ConfigStore, replacing original: Self) throws {
        if let error { throw CaptureFailure(error) }
        try store.withLock {
            guard try Self.load(from: store) == original else { throw ConfigStoreError.conflict }
            try LocalTunFiles.publish(JSONEncoder().encode(self), to: Self.url(store))
        }
    }
}

/// 入口、所选线路的组件和 UU 会话可以分别换代。只核对实际观测到的代次，不从端口或状态推断。
struct HealthOwner: Equatable, Sendable {
    let instance: Instance
    var component: Int?
    var session: Int?

    static func observed(in snapshot: ServiceSnapshot) -> Self? {
        guard let instance = snapshot.instance else { return nil }
        let route = snapshot.metrics?.routes?.first { $0.id == instance.routeID }
        let transport = snapshot.transport
        // 入口采样与监管者的 UU 快照并非同时取得，换代期间不能把两个组件拼成一个归属。
        if let component = route?.generation, let current = transport?.componentGeneration,
           component != current { return nil }
        return Self(instance: instance, component: route?.generation ?? transport?.componentGeneration,
                    session: transport?.generation)
    }

    /// 缺少本次采样不抹去已知代次；反过来，不能把未核实的旧结果归给新观察到的组件或会话。
    func covers(_ current: Self) -> Bool {
        instance == current.instance && (current.component == nil || component == current.component)
            && (current.session == nil || session == current.session)
    }

    func matches(_ snapshot: ServiceSnapshot) -> Bool {
        guard let current = Self.observed(in: snapshot) else { return false }
        return covers(current)
    }

    func combining(_ other: Self) -> Self? {
        let combined = Self(instance: instance, component: component ?? other.component, session: session ?? other.session)
        return combined.covers(other) ? combined : nil
    }

    func confirming(_ result: ProbeProgress) -> Self? {
        if let routeID = result.routeID, routeID != instance.routeID { return nil }
        guard let actual = result.componentGeneration else { return self }
        guard result.routeID == instance.routeID else { return nil }
        return combining(Self(instance: instance, component: actual))
    }
}

struct HealthSample: Encodable, Equatable, Identifiable {
    let id: String
    private(set) var seq = 0
    private(set) var checkedAtMs = 0
    private(set) var available = false
    private(set) var ok = false
    private(set) var latencyMs: Int?
    private(set) var failures = 0
    private(set) var successes = 0
    private(set) var stage: ProbeStage?
    private(set) var statusCode: Int?
    private var recovering = false
    private var owner: HealthOwner?

    enum CodingKeys: String, CodingKey {
        case id, seq, checkedAtMs, available, ok, latencyMs
    }

    init(id: String) { self.id = id }

    /// 首次成功即可用；失效后的恢复必须连续成功，且不能沿用旧后台的可用性。
    mutating func record(_ measurement: HealthMeasurement, sequence: Int, policy: LocalTunHealthPolicy) {
        seq = sequence
        if owner?.covers(measurement.owner) != true {
            owner = measurement.owner
            available = false
            failures = 0
            recovering = false
            successes = 0
        }
        checkedAtMs = measurement.checkedAtMs
        latencyMs = measurement.latency
        stage = measurement.stage
        statusCode = measurement.status
        ok = measurement.latency != nil
        if ok {
            failures = 0
            successes += 1
            if !recovering || successes >= policy.recoveries {
                available = true
                recovering = false
            }
        } else {
            successes = 0
            failures += 1
            if failures >= policy.failures {
                available = false
                recovering = true
            }
        }
    }

    var title: String {
        if ok { return available ? "可用" : "恢复中" }
        return available ? "不稳定" : "不可用"
    }

    func belongs(to snapshot: ServiceSnapshot) -> Bool { owner?.matches(snapshot) == true }
}

struct HealthMeasurement: Sendable {
    let owner: HealthOwner
    let checkedAtMs = Int(Date().timeIntervalSince1970 * 1000)
    var latency: Int?
    var stage: ProbeStage?
    var status: Int?
}
