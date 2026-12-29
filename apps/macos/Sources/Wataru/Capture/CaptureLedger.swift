import Darwin
import Foundation

struct CaptureLease: Codable, Sendable {
    let owner: String
    let profile: CaptureProfile
    let supervisorID: String
    /// 建立接管时的配置版本。1.x 的应用据此核对归属，本版本不使用。
    let configRevision: String
    var runID: String
    var proxies: ProxyChanges?
    var restoring = false

    init(_ profile: CaptureProfile, instance: Instance) throws {
        guard instance.state == .listening, let run = instance.runID else { throw CaptureFailure.offline }
        self.owner = UUID().uuidString
        self.profile = profile
        self.supervisorID = instance.supervisorID
        self.configRevision = instance.configRevision
        self.runID = run
    }

    /// 监管者一生只有一个监听。更换出口时配置版本随之变化，监听和已经建立的接管仍然有效。
    func belongs(to instance: Instance) -> Bool { supervisorID == instance.supervisorID }
}

/// 独立于用户配置和后台 PID；即使后台已不存在，仍能按记录恢复未被其他程序改写的设置。
struct CaptureLedger: Sendable {
    let directory: URL
    private var file: URL { directory.appending(path: "capture.json") }

    func load() throws -> CaptureLease? {
        do {
            return try JSONDecoder().decode(CaptureLease.self, from: Data(contentsOf: file))
        } catch CocoaError.fileReadNoSuchFile { return nil }
    }

    func save(_ lease: CaptureLease) throws {
        try JSONEncoder().encode(lease).write(to: file, options: .atomic)
    }

    func clear() throws {
        try FileManager.default.removeItem(at: file)
    }

    @MainActor
    func locked(_ body: () async throws -> Void) async throws {
        try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
        let fd = open(directory.appending(path: "capture.lock").path, O_RDWR | O_CREAT | O_CLOEXEC, 0o600)
        guard fd >= 0 else { throw POSIXError(POSIXErrorCode(rawValue: errno) ?? .EIO) }
        defer { close(fd) }
        guard flock(fd, LOCK_EX | LOCK_NB) == 0 else { throw CaptureFailure.conflict }
        try await body()
    }
}

/// 系统授权、偏好锁与监听检查都可能等待；不在 UI 线程执行。
actor SystemProxyDriver {
    private let preferences: any ProxyPreferences
    private let verify: @Sendable (ProxyListener) throws -> Void

    init(preferences: any ProxyPreferences = SystemProxyPreferences(),
         verify: @escaping @Sendable (ProxyListener) throws -> Void = { try $0.verify() }) {
        self.preferences = preferences
        self.verify = verify
    }

    func apply(_ lease: CaptureLease, to listener: ProxyListener, ledger: CaptureLedger,
               resuming: ProxyChanges? = nil) throws {
        var next = lease
        let ids = Set(lease.profile.serviceIDs)
        try preferences.edit(ids, operation: lease.proxies == nil ? .install : .rebind) { services in
            try resuming?.verifyResume(services)
            try verify(listener)
            if var current = lease.proxies {
                current.rebind(listener, in: &services)
                next.proxies = current
            } else {
                next.proxies = try ProxyChanges(install: listener, in: &services)
            }
            // 先记账再交给 SCPreferencesCommitChanges。提交和应用之间的崩溃也能够恢复。
            try ledger.save(next)
        }
        if next.proxies?.previous != nil {
            next.proxies?.committed()
            try ledger.save(next)
        }
    }

    func verifyOwnership(_ changes: ProxyChanges) throws {
        guard try changes.matches(preferences.read(changes.serviceIDs)) else { throw CaptureFailure.changed }
    }

    func restore(_ changes: ProxyChanges) throws {
        try preferences.edit(changes.serviceIDs, operation: .restore) { services in
            try changes.restore(in: &services)
        }
    }
}
