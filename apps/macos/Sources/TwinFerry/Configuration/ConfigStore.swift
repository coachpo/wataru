import Darwin
import Foundation

enum PendingPhase: String, Codable, Sendable {
    case prepared, stopping, starting, cancelling
}

/// 旧版本及其入口保留在同一记录的 current 中，不能在新实例确认监听前覆盖。
struct PendingChange: Codable, Equatable, Sendable {
    var requestID = UUID().uuidString
    var supervisorID: String?
    var phase = PendingPhase.prepared
    var configRevision = UUID().uuidString
    var config: Configuration
    var wizardCheck = false
}

struct ConfigRecord: Codable, Equatable, Sendable {
    /// 标识磁盘写入版本；与实际运行参数的 configRevision 无关。
    var version: String?
    var current = Configuration()
    var previous: Configuration?
    var pending: PendingChange?
    var wizard: WizardDraft?
    var configRevision: String?
    /// 与磁盘版本、实际运行实例无关；完成导入后即使删光线路也不能重复导入。
    var importedLegacy: Bool?
}

enum ConfigStoreError: LocalizedError {
    case conflict, invalid, write

    var errorDescription: String? {
        switch self {
        case .conflict: "配置已变化，请重新载入。"
        case .invalid: "配置文件无效，请检查配置内容及线路关联。"
        case .write: "未能写入配置。"
        }
    }
}

struct ConfigStore: Sendable {
    let directory: URL
    var runtime = RuntimeConfig()
    var stateDirectory: URL { directory.appending(path: "state", directoryHint: .isDirectory) }
    /// UU 登录状态。由内置组件以仅本人可访问的权限创建，不与日志放在一起。
    var uuDirectory: URL { directory.appending(path: "uu", directoryHint: .isDirectory) }
    var cloudflareDirectory: URL { directory.appending(path: "cloudflare", directoryHint: .isDirectory) }
    private var file: URL { directory.appending(path: "config.json") }

    func load() throws -> ConfigRecord {
        do {
            var record = try JSONDecoder().decode(ConfigRecord.self, from: Data(contentsOf: file))
            guard record.version != nil else { throw ConfigStoreError.invalid }
            try checkReferences(in: record)
            record.current.runtime = runtime
            record.previous?.runtime = runtime
            record.pending?.config.runtime = runtime
            record.wizard?.runtime = runtime
            return record
        } catch CocoaError.fileReadNoSuchFile {
            return ConfigRecord(current: Configuration(runtime: runtime))
        } catch is DecodingError {
            throw ConfigStoreError.invalid
        }
    }

    /// 按读取时的版本提交，返回值是下一次提交的基线。
    func save(_ record: ConfigRecord) throws -> ConfigRecord {
        try checkReferences(in: record)
        return try update { current in
            guard current.version == record.version else { throw ConfigStoreError.conflict }
            return record
        }
    }

    /// 取消作用于本次启动而非整份表单。并发保存过偏好时也只能改同一笔请求的阶段。
    func markCancelling(_ change: PendingChange) throws -> ConfigRecord {
        try update { current in
            guard let pending = current.pending,
                  pending.requestID == change.requestID, pending.configRevision == change.configRevision,
                  pending.phase == .starting || pending.phase == .cancelling else { throw ConfigStoreError.conflict }
            var next = current
            next.pending?.phase = .cancelling
            return next
        }
    }

    private func update(_ transform: (ConfigRecord) throws -> ConfigRecord) throws -> ConfigRecord {
        try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
        // 原子替换会改变文件 inode，用独立的锁保护跨进程的比较与写入。
        let lock = open(directory.appending(path: "config.lock").path, O_RDWR | O_CREAT | O_CLOEXEC, 0o600)
        guard lock >= 0 else { throw POSIXError(POSIXErrorCode(rawValue: errno) ?? .EIO) }
        defer { close(lock) }
        guard flock(lock, LOCK_EX) == 0 else {
            throw POSIXError(POSIXErrorCode(rawValue: errno) ?? .EIO)
        }
        var saved = try transform(load())
        saved.version = UUID().uuidString
        let encoder = JSONEncoder()
        encoder.outputFormatting = [.prettyPrinted, .sortedKeys, .withoutEscapingSlashes]
        try encoder.encode(saved).write(to: file, options: .atomic)
        return saved
    }

    private func checkReferences(in record: ConfigRecord) throws {
        for config in [record.current, record.previous, record.pending?.config].compactMap({ $0 }) {
            let endpoints = Set(config.endpoints.map(\.id))
            let routes = Set(config.routes.map(\.id))
            guard endpoints.count == config.endpoints.count, routes.count == config.routes.count,
                  config.routes.allSatisfy({ endpoints.contains($0.endpointID) }),
                  config.selectedRouteID.map(routes.contains) ?? true else {
                throw ConfigStoreError.invalid
            }
        }
    }
}
