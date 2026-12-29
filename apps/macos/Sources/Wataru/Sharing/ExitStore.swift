import Foundation

/// 出口向客户端开放到什么范围。默认只监听本机，由 Cloudflare Tunnel 或 UU 转入。
enum ExitScope: String, Codable, CaseIterable, Sendable {
    case local, network, custom

    var title: String {
        switch self {
        case .local: "仅本机"
        case .network: "局域网"
        case .custom: "指定地址"
        }
    }
}

/// 这台 Mac 提供的网络出口。只保存文件引用，私钥、凭据和令牌的内容不进入配置。
struct ExitSettings: Codable, Equatable, Sendable {
    static let defaultPort = "57723"

    var name = ""
    /// 客户端用来核对出口的名称，写进证书后不能单独更改。
    var serverName = "mac.wataru.internal"
    var scope = ExitScope.local
    var address = ""
    var port = defaultPort
    var udp = false
    var usesTunnel = false
    var tunnelTokenFile = ""
    var startOnOpen = false

    var listenHost: String {
        switch scope {
        case .local: "127.0.0.1"
        case .network: "0.0.0.0"
        case .custom: address
        }
    }

    /// 与本地入口核对端口占用时使用的写法。
    var listener: ProxyConfig { ProxyConfig(listenHost: listenHost, listenPort: port) }

    var errors: [String: String] {
        var result: [String: String] = [:]
        if name.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty { result["exitName"] = "请填写出口名称。" }
        if serverName.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
            result["exitServerName"] = "请填写证书名称。"
        }
        if scope == .custom && !isAddress(address) { result["exitAddress"] = "请填写这台 Mac 的 IP 地址。" }
        if UInt16(port).map({ $0 > 0 }) != true { result["exitPort"] = "端口应为 1–65535。" }
        if usesTunnel && !tunnelTokenFile.hasPrefix("/") { result["tunnelToken"] = "请选择连接器令牌文件。" }
        return result
    }
}

struct ExitRecord: Codable, Equatable, Sendable {
    static let currentSchema = 1

    var schema = currentSchema
    var version: String?
    var settings = ExitSettings()
    /// 正在使用的身份目录名。更换身份时旧的保留下来，供退回。
    var identity: String?
    var previousIdentity: String?
    /// 已经启动的那份配置，重新打开控制台后据此核对后台归属。
    var configRevision: String?
}

/// 出口与本地入口、工作区完全分开存放。恢复或切换配置不影响正在提供的出口。
struct ExitStore: Sendable {
    let directory: URL

    init(_ store: ConfigStore) {
        directory = store.storageRoot.appending(path: "exit", directoryHint: .isDirectory)
    }

    var stateDirectory: URL { directory.appending(path: "state", directoryHint: .isDirectory) }
    var connectorDirectory: URL { directory.appending(path: "cloudflare", directoryHint: .isDirectory) }
    private var file: URL { directory.appending(path: "exit.json") }

    func identityDirectory(_ name: String) -> URL {
        directory.appending(path: "identities", directoryHint: .isDirectory)
            .appending(path: name, directoryHint: .isDirectory)
    }

    private struct Header: Decodable { var schema: Int }

    func load() throws -> ExitRecord {
        do {
            let data = try Data(contentsOf: file)
            guard try JSONDecoder().decode(Header.self, from: data).schema <= ExitRecord.currentSchema else {
                throw ConfigStoreError.newer
            }
            let record = try JSONDecoder().decode(ExitRecord.self, from: data)
            guard record.version != nil else { throw ConfigStoreError.invalid }
            return record
        } catch CocoaError.fileReadNoSuchFile {
            return ExitRecord()
        } catch is DecodingError {
            throw ConfigStoreError.invalid
        }
    }

    /// 按读取时的版本提交，返回下一次提交的基线。
    func save(_ record: ExitRecord) throws -> ExitRecord {
        // 目录里有服务器私钥，只允许本人进入。
        try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true,
                                                attributes: [.posixPermissions: 0o700])
        return try ConfigStore(directory: directory).withLock {
            guard try load().version == record.version else { throw ConfigStoreError.conflict }
            var saved = record
            saved.version = UUID().uuidString
            let encoder = JSONEncoder()
            encoder.outputFormatting = [.prettyPrinted, .sortedKeys, .withoutEscapingSlashes]
            try encoder.encode(saved).write(to: file, options: .atomic)
            return saved
        }
    }
}
