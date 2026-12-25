import Foundation

enum SubscriptionFormat: String, Codable, CaseIterable, Sendable {
    case yaml, text, mrs
}

enum SubscriptionBehavior: String, Codable, CaseIterable, Sendable {
    case config, domain, ipcidr, classical
}

struct SubscriptionDraft: Identifiable, Codable, Equatable, Sendable {
    var id = UUID().uuidString
    var name = ""
    var url = ""
    var file: URL?
    var format: SubscriptionFormat = .yaml
    var behavior: SubscriptionBehavior = .config
    var intervalMinutes = 1440
    var downloadEntry: String?
    var approvedResolver: String?
    var allowResolve = false
    var noResolve = false

    func validate() throws {
        guard UUID(uuidString: id) != nil, (1...80).contains(name.count),
              name.trimmingCharacters(in: .whitespacesAndNewlines) == name,
              name.rangeOfCharacter(from: .controlCharacters) == nil,
              intervalMinutes == 0 || (15...43200).contains(intervalMinutes) else {
            throw SubscriptionFailure("请检查订阅名称和更新周期。")
        }
        guard behavior != .config || format == .yaml,
              format != .mrs || behavior == .domain || behavior == .ipcidr,
              !noResolve || (!allowResolve && (behavior == .ipcidr || behavior == .classical)) else {
            throw SubscriptionFailure("规则格式、用途或解析设置不兼容。")
        }
        if let downloadEntry {
            guard downloadEntry == "primary" || UUID(uuidString: downloadEntry) != nil,
                  approvedResolver == "cloudflare" else {
                throw SubscriptionFailure("请确认订阅下载入口和加密 DNS。")
            }
        } else if approvedResolver != nil {
            throw SubscriptionFailure("缺少所选下载入口，不会改用直接下载。")
        }
        if let file {
            guard url.isEmpty && file.isFileURL else { throw SubscriptionFailure("请明确选择一个本地文件。") }
        } else {
            try Self.validateAddress(url)
        }
    }

    static func validateAddress(_ value: String) throws {
        guard (1...4096).contains(value.utf8.count),
              let address = URL(string: value, encodingInvalidCharacters: false),
              address.scheme?.lowercased() == "https",
              let host = address.host, !host.isEmpty,
              address.user == nil, address.password == nil, address.fragment == nil,
              address.port == nil || address.port == 443 else {
            throw SubscriptionFailure("请使用无登录信息的 HTTPS 标准端口地址。")
        }
    }
}

struct SubscriptionSource: Identifiable, Sendable {
    var id: String { draft.id }
    let draft: SubscriptionDraft
    let enabled: Bool
    let updatedAt: Date
    let ruleCount: Int
    let error: String?
    let canRollback: Bool
    let mapping: [String: String]
    let changeSummary: String?
    let nextAttempt: Date?
}

struct SubscriptionProvider: Identifiable, Sendable {
    var id: String { name }
    let name: String
    let format: SubscriptionFormat
    let behavior: SubscriptionBehavior
    let url: String?
    let requiresConfirmation: Bool
    let inline: Bool
}

struct SubscriptionGroup: Codable, Equatable, Sendable {
    let name: String
    let type: String
}

struct SubscriptionPreview: Sendable {
    let draft: SubscriptionDraft
    let providers: [SubscriptionProvider]
    let policies: [String]
    let groups: [SubscriptionGroup]
    let mapping: [String: String]
    let oldCount: Int
    let newCount: Int
    let added: Int
    let removed: Int
    let orderChanged: Bool
    let ready: Bool
}

struct SubscriptionFailure: LocalizedError, Sendable {
    let message: String
    init(_ message: String) { self.message = message }
    var errorDescription: String? { message }

    static func describe(_ error: Error) -> String {
        // Foundation 和解析器以外的进程错误可能带文件路径、URL 或请求参数。
        (error as? Self)?.message ?? "无法读取或保存订阅。请检查文件和应用组件。"
    }
}

struct SubscriptionRule: Codable, Equatable, Sendable {
    let type: String
    let value: String
    let policy: String?
    let noResolve: Bool
    let line: Int
}

struct ImportedProvider: Codable, Sendable {
    let name: String
    let format: SubscriptionFormat
    let behavior: SubscriptionBehavior
    let url: String?
    let rules: [SubscriptionRule]?
}

struct ImportedRules: Codable, Sendable {
    let rules: [SubscriptionRule]
    let providers: [ImportedProvider]
    let policies: [String]
    let groups: [SubscriptionGroup]
}

/// 快照仅含规则和用户确认的本地动作。源地址、文件路径、更新计划与回退版本只在控制台保存。
struct SubscriptionSnapshot: Codable, Equatable, Sendable {
    var version = 1
    let revision: String
    let sources: [Source]

    struct Provider: Codable, Equatable, Sendable {
        let name: String
        let behavior: SubscriptionBehavior
        let rules: [SubscriptionRule]
    }

    struct Source: Codable, Equatable, Sendable {
        let id: String
        let allowResolve: Bool
        let rules: [SubscriptionRule]
        let providers: [Provider]
        let mapping: [String: String]

        var targets: Set<String> { Set(mapping.values).subtracting(["direct", "reject"]) }
    }
}

/// 授权只对同一来源、同一具名 provider 和地址/格式有效。文件只能来自用户的文件面板。
struct SubscriptionApproval: Codable, Equatable, Sendable {
    let format: SubscriptionFormat
    let behavior: SubscriptionBehavior
    let url: String?
    let file: URL?

    func matches(_ provider: ImportedProvider) -> Bool {
        format == provider.format && behavior == provider.behavior && url == provider.url
            && ((url == nil) == (file != nil))
    }
}

struct SubscriptionVersion: Codable, Equatable, Sendable {
    var draft: SubscriptionDraft
    let approvals: [String: SubscriptionApproval]
    let source: SubscriptionSnapshot.Source
    var updatedAt: Date
    var cache: SubscriptionCache?
    var changeSummary: String?

    var ruleCount: Int {
        let count = draft.behavior == .config ? source.rules.count : 0
        return source.providers.reduce(count) { $0 + $1.rules.count }
    }
}

struct SubscriptionRecord: Codable, Equatable, Sendable {
    var active: SubscriptionVersion
    var previous: SubscriptionVersion?
    var enabled = true
    var id: String { active.draft.id }

    func display(error: String?, nextAttempt: Date?) -> SubscriptionSource {
        SubscriptionSource(draft: active.draft, enabled: enabled, updatedAt: active.updatedAt,
                           ruleCount: active.ruleCount, error: error, canRollback: previous != nil,
                           mapping: active.source.mapping, changeSummary: active.changeSummary,
                           nextAttempt: nextAttempt)
    }
}
