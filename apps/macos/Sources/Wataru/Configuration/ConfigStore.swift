import Darwin
import Foundation

enum PendingPhase: String, Codable, Sendable {
    case prepared, stopping, starting, cancelling
    /// 请运行中的入口改用候选配置，监听和已有连接不受影响。
    case applying
}

/// 旧版本及其入口保留在同一记录的 current 中，不能在新实例确认监听前覆盖。
struct PendingChange: Codable, Equatable, Sendable {
    var requestID = UUID().uuidString
    var supervisorID: String?
    var phase = PendingPhase.prepared
    var configRevision = UUID().uuidString
    var config: Configuration
    /// 内核的计划会用到的线路。
    var routeIDs: [String]?
    var wizardCheck = false
}

struct ConfigRecord: Codable, Equatable, Sendable {
    /// 本版本写出的格式。没有标明的是 1，即 1.x 应用写出的文件。
    static let currentSchema = 2

    var schema: Int? = currentSchema
    /// 标识磁盘写入版本；与实际运行参数的 configRevision 无关。
    var version: String?
    var current = Configuration()
    var previous: Configuration?
    var pending: PendingChange?
    var wizard: WizardDraft?
    var configRevision: String?
    var entryName: String?
    var restoreReview: RestoreReview?
    // 周期访问只属于本机这个入口，不随线路复制或完整配置备份转移。
    var periodicProbeSeconds: Int?
}

enum ConfigStoreError: LocalizedError {
    case conflict, invalid, newer, write

    var errorDescription: String? {
        switch self {
        case .conflict: "配置已变化，请重新载入。"
        case .invalid: "配置文件无效，请检查配置内容及线路关联。"
        case .newer: "配置由更新版本的 Wataru 写入，请先更新应用。原文件没有改动。"
        case .write: "未能写入配置。"
        }
    }
}

struct ConfigStore: Sendable {
    let directory: URL
    var runtime = RuntimeConfig()
    var isAdditional = false
    var applicationRoot: URL?
    var storageRoot: URL {
        applicationRoot ?? (isAdditional ? directory.deletingLastPathComponent().deletingLastPathComponent() : directory)
    }

    func child(id: UUID) -> ConfigStore {
        ConfigStore(directory: directory.appending(path: "entries", directoryHint: .isDirectory)
            .appending(path: id.uuidString, directoryHint: .isDirectory),
            runtime: runtime, isAdditional: true, applicationRoot: storageRoot)
    }
    var stateDirectory: URL { directory.appending(path: "state", directoryHint: .isDirectory) }
    /// UU 登录状态。由内置组件以仅本人可访问的权限创建，不与日志放在一起。
    var uuDirectory: URL { directory.appending(path: "uu", directoryHint: .isDirectory) }
    var cloudflareDirectory: URL { directory.appending(path: "cloudflare", directoryHint: .isDirectory) }
    private var file: URL { directory.appending(path: "config.json") }
    /// 1.x 应用最后写出的配置。首次以新格式写入之前留下，退回旧版本时用它替换 `config.json`。
    var legacyFile: URL { directory.appending(path: "config.v1.json") }

    private struct Header: Decodable { var schema: Int? }

    /// 旧格式只缺少后来增加的可选字段，读入即是当前格式。更新的格式可能含有这里不认识的限制，不能忽略后继续
    /// 使用，也不能改写。
    func load() throws -> ConfigRecord {
        do {
            let data = try Data(contentsOf: file)
            let schema = try JSONDecoder().decode(Header.self, from: data).schema ?? 1
            guard schema <= ConfigRecord.currentSchema else { throw ConfigStoreError.newer }
            var record = try JSONDecoder().decode(ConfigRecord.self, from: data)
            guard record.version != nil else { throw ConfigStoreError.invalid }
            record.schema = ConfigRecord.currentSchema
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

    /// 移出发现目录，不删除历史记录或身份文件。其他进程若已准备启动或替换了配置，保留原入口。
    func retire(version: String?) throws {
        guard isAdditional, let version, UUID(uuidString: directory.lastPathComponent) != nil else {
            throw ConfigStoreError.conflict
        }
        try withLock {
            let record = try load()
            guard record.version == version, record.pending == nil else { throw ConfigStoreError.conflict }
            do {
                _ = try FileManager.default.attributesOfItem(atPath: stateDirectory.appending(path: "client.pid").path)
                throw ConfigStoreError.conflict
            } catch CocoaError.fileReadNoSuchFile {}
            let removed = directory.deletingLastPathComponent().deletingLastPathComponent()
                .appending(path: "Removed Entries", directoryHint: .isDirectory)
            try FileManager.default.createDirectory(at: removed, withIntermediateDirectories: true)
            try FileManager.default.moveItem(at: directory, to: removed.appending(path: directory.lastPathComponent))
        }
    }

    func withLock<T>(_ body: () throws -> T) throws -> T {
        try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
        // 原子替换会改变文件 inode，用独立的锁保护跨进程的比较与写入。
        let lock = open(directory.appending(path: "config.lock").path, O_RDWR | O_CREAT | O_CLOEXEC, 0o600)
        guard lock >= 0 else { throw POSIXError(POSIXErrorCode(rawValue: errno) ?? .EIO) }
        defer { close(lock) }
        guard flock(lock, LOCK_EX) == 0 else {
            throw POSIXError(POSIXErrorCode(rawValue: errno) ?? .EIO)
        }
        return try body()
    }

    private func update(_ transform: (ConfigRecord) throws -> ConfigRecord) throws -> ConfigRecord {
        try withLock {
            var saved = try transform(load())
            try keepLegacyFile()
            saved.version = UUID().uuidString
            let encoder = JSONEncoder()
            encoder.outputFormatting = [.prettyPrinted, .sortedKeys, .withoutEscapingSlashes]
            try encoder.encode(saved).write(to: file, options: .atomic)
            return saved
        }
    }

    /// 改写旧格式之前留下原件。留不下就不改写，原配置仍可由旧版本使用。
    private func keepLegacyFile() throws {
        let data: Data
        do { data = try Data(contentsOf: file) } catch CocoaError.fileReadNoSuchFile { return }
        guard try JSONDecoder().decode(Header.self, from: data).schema == nil else { return }
        try data.write(to: legacyFile, options: .atomic)
    }

    private func checkReferences(in record: ConfigRecord) throws {
        if isAdditional && record.wizard.map({ $0.capture.mode != .manual }) == true {
            throw ConfigStoreError.invalid
        }
        for config in [record.current, record.previous, record.pending?.config].compactMap({ $0 }) {
            if isAdditional && config.capture.mode != .manual { throw ConfigStoreError.invalid }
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
