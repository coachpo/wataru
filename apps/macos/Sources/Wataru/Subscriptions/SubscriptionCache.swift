import Foundation

struct SubscriptionValidator: Codable, Equatable, Sendable {
    var etag: String?
    var lastModified: String?

    var usable: Self? { etag == nil && lastModified == nil ? nil : self }
}

struct SubscriptionDownloadRequest: Encodable, Sendable {
    let url: String
    let cache: SubscriptionValidator?
    var port: Int?
    var resolver: String?
}

struct SubscriptionDownloadResponse: Decodable, Sendable {
    var data: Data?
    var cache: SubscriptionValidator?
    var notModified: Bool?
}

/// 已发布规则本身就是缓存，不再保存 YAML、代理节点或下载的原始正文。验证器只进私有资料。
struct SubscriptionCache: Codable, Equatable, Sendable {
    var root: SubscriptionValidator?
    var nested: [String: SubscriptionValidator] = [:]
    var groups: [SubscriptionGroup]
    var policies: [String]
    var inlineFormats: [String: SubscriptionFormat] = [:]

    init(_ document: ImportedRules, validator: SubscriptionValidator?) {
        root = validator?.usable
        groups = document.groups
        policies = document.policies
        for item in document.providers where item.rules != nil { inlineFormats[item.name] = item.format }
    }

    /// 主文件未变化也必须重新核对外部规则集。只有内联规则随主文件一起命中缓存。
    func document(_ version: SubscriptionVersion) throws -> ImportedRules {
        let missing = SubscriptionFailure("订阅缓存与原有配置不符。")
        if version.draft.behavior != .config {
            guard let payload = version.source.providers.first, payload.name == "payload" else { throw missing }
            return ImportedRules(rules: payload.rules, providers: [], policies: policies, groups: groups)
        }
        let providers = try version.source.providers.map { item -> ImportedProvider in
            if let ref = version.approvals[item.name] {
                return ImportedProvider(name: item.name, format: ref.format, behavior: item.behavior,
                                        url: ref.url, rules: nil)
            }
            guard let format = inlineFormats[item.name] else { throw missing }
            return ImportedProvider(name: item.name, format: format, behavior: item.behavior,
                                    url: nil, rules: item.rules)
        }
        return ImportedRules(rules: version.source.rules, providers: providers, policies: policies, groups: groups)
    }
}
