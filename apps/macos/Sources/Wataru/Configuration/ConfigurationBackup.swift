import Foundation

struct BackupFailure: LocalizedError {
    let message: String
    init(_ message: String) { self.message = message }
    var errorDescription: String? { message }
}

/// 仅备份已保存的业务配置。解码后先去掉本机引用，再交给用户选择本机材料。
struct ConfigurationBackup {
    struct Item: Codable {
        var name: String
        var config: Configuration

        var portable: Self {
            var next = config
            next.runtime = RuntimeConfig()
            next.capture.serviceIDs = []
            next.preferences.launchAtLogin = false
            for index in next.endpoints.indices {
                var endpoint = next.endpoints[index]
                if !endpoint.caFile.isEmpty { endpoint.requiresPrivateCA = true }
                endpoint.caFile = ""
                endpoint.tokenFile = ""
                next.endpoints[index] = endpoint
            }
            for index in next.routes.indices {
                var route = next.routes[index]
                if route.transport == .uu {
                    route.uu?.deviceID = ""
                    route.uu?.deviceName = ""
                } else {
                    route.uu = nil
                }
                if route.transport != .cloudflare { route.hostname = nil }
                if route.transport != .tcp { route.dialHost = "127.0.0.1"; route.dialPort = "" }
                next.routes[index] = route
            }
            return Self(name: name, config: next)
        }
    }

    /// 版本 2 增加了本机直连、拒绝规则和线路偏好。版本 1 只缺少这些可选内容，读入后含义不变。
    private static let version = 2

    private struct Header: Decodable {
        var format: String
        var version: Int
    }

    private struct Document: Codable {
        var format = "Wataru"
        var version = ConfigurationBackup.version
        var items: [Item]
    }

    var items: [Item]

    static func read(_ data: Data) throws -> Self {
        let unknown = BackupFailure("无法识别备份。请选取 Wataru 导出的完整配置文件，而非分流规则。")
        // 先核对格式和版本，更新版本里不认识的内容才不会被说成文件损坏。
        guard let header = try? JSONDecoder().decode(Header.self, from: data) else { throw unknown }
        guard header.format == "Wataru", header.version >= 1 else {
            throw BackupFailure("不支持此备份格式，请选择 Wataru 导出的完整配置文件。")
        }
        guard header.version <= version else {
            throw BackupFailure("备份由更新版本的 Wataru 导出，请先更新应用。")
        }
        guard let document = try? JSONDecoder().decode(Document.self, from: data) else { throw unknown }
        let backup = Self(items: document.items.map(\.portable))
        try backup.validate()
        return backup
    }

    func encoded() throws -> Data {
        try validate()
        let encoder = JSONEncoder()
        encoder.outputFormatting = [.prettyPrinted, .sortedKeys, .withoutEscapingSlashes]
        return try encoder.encode(Document(items: items.map(\.portable)))
    }

    func validate() throws {
        guard !items.isEmpty else { throw BackupFailure("没有可恢复的入口。") }
        var names = Set<String>()
        for (index, item) in items.enumerated() {
            let config = item.config
            let name = item.name.trimmingCharacters(in: .whitespacesAndNewlines)
            guard !name.isEmpty, names.insert(name.lowercased()).inserted else {
                throw BackupFailure("入口名称为空或重复。")
            }
            let endpoints = Set(config.endpoints.map(\.id))
            let routes = Set(config.routes.map(\.id))
            let rules = Set(config.policy.rules.map(\.id))
            let probes = config.probes
            let targets: [(ProbeTarget, ProbeProtocol)] = [(probes.connect, .connect), (probes.http, .http), (probes.socks, .socks)]
            guard !endpoints.contains(""), endpoints.count == config.endpoints.count,
                  !routes.contains(""), routes.count == config.routes.count,
                  !rules.contains(""), rules.count == config.policy.rules.count,
                  config.endpoints.allSatisfy({ $0.errors["name"] == nil && $0.errors["serverName"] == nil }),
                  targets.allSatisfy({ $0.0.url.isEmpty || $0.0.urlError(for: $0.1) == nil }),
                  config.routes.allSatisfy({ endpoints.contains($0.endpointID) }),
                  config.selectedRouteID.map(routes.contains) ?? true,
                  config.policy.referenceError(in: config) == nil,
                  config.proxy.errors.isEmpty, config.limits.errors.isEmpty,
                  index == 0 || config.capture.mode == .manual,
                  config.routes.allSatisfy({ route in
                      route.errors.keys.allSatisfy { route.transport == .uu && $0 == "device" } &&
                      !config.proxy.conflicts(with: route)
                  }) else {
                throw BackupFailure("入口“\(name)”的地址、线路或规则关联无效。")
            }
            for previous in items.prefix(index) {
                guard !config.proxy.overlaps(previous.config.proxy),
                      !config.routes.contains(where: previous.config.proxy.conflicts),
                      !previous.config.routes.contains(where: config.proxy.conflicts) else {
                    throw BackupFailure("“\(previous.name)”与“\(name)”的监听或拨号地址冲突。")
                }
            }
        }
    }
}

/// 每次恢复在新目录完成所有写入，最后原子切换一个指针；旧配置、身份和控制状态不搬迁。
struct WorkspaceIndex: Codable, Equatable {
    var current: UUID?
    var previous: UUID?
    var version: UUID?

    func store(_ base: ConfigStore) -> ConfigStore {
        guard let current else { return base }
        let folder = base.directory.appending(path: "Workspaces", directoryHint: .isDirectory)
            .appending(path: current.uuidString, directoryHint: .isDirectory)
        return ConfigStore(directory: folder, runtime: base.runtime, applicationRoot: base.directory)
    }

    static func read(_ base: ConfigStore) throws -> Self {
        let file = base.directory.appending(path: "workspace.json")
        do {
            let value = try JSONDecoder().decode(Self.self, from: Data(contentsOf: file))
            guard value.version != nil, value.current != value.previous else { throw ConfigStoreError.invalid }
            return value
        } catch CocoaError.fileReadNoSuchFile {
            return Self()
        }
    }

    func publish(_ base: ConfigStore, replacing old: Self) throws {
        try base.withLock {
            guard try Self.read(base) == old else { throw ConfigStoreError.conflict }
            try JSONEncoder().encode(self).write(to: base.directory.appending(path: "workspace.json"), options: .atomic)
        }
    }

    func stage(_ items: [ConfigurationBackup.Item], in base: ConfigStore) throws {
        let first = store(base)
        guard current != nil else { throw ConfigStoreError.invalid }
        let fs = FileManager.default
        try fs.createDirectory(at: first.directory.deletingLastPathComponent(), withIntermediateDirectories: true)
        try fs.createDirectory(at: first.directory, withIntermediateDirectories: false)
        for (i, item) in items.enumerated() {
            let dest = i == 0 ? first : first.child(id: UUID())
            var config = item.config
            let review = RestoreReview(capture: config.capture, startOnOpen: config.preferences.startOnOpen)
            config.capture = CaptureProfile(mtu: config.capture.mtu)
            config.preferences.startOnOpen = false
            config.preferences.launchAtLogin = false
            _ = try dest.save(ConfigRecord(current: config, entryName: item.name, restoreReview: review))
        }
    }
}

struct RestoreReview: Equatable, Codable {
    var capture: CaptureProfile
    var startOnOpen: Bool
}
