import Foundation
import Network

/// 仅保存用户显式选择的 DNS 行为。实际网卡解析器及 Fake-IP 映射不写入工作区。
struct LocalTunDNSSettings: Codable, Equatable, Sendable {
    enum Mode: String, Codable, CaseIterable, Sendable {
        case local, custom, proxy

        var title: String {
            switch self {
            case .local: "当前网络解析器"
            case .custom: "指定解析器"
            case .proxy: "仅代理侧解析"
            }
        }
    }

    struct Rule: Codable, Equatable, Sendable {
        var suffix = ""
        var mode = Mode.proxy
    }

    var mode = Mode.local
    var upstreams: [String] = []
    var exclude: [String] = []
    var rules: [Rule] = []
    var ttl = 30
    var poolSize = 65532
    // 仅本机明确授予；规则导入和第三方订阅不能打开此选项。
    var matchAddresses: Bool?

    /// 上游必须是地址。回环、链路本地和虚拟地址都不能再作为对外引导解析目标。
    private static func resolver(_ input: String) -> Data? {
        guard !input.contains("%") else { return nil }
        if let ip = IPv4Address(input) {
            let b = ip.rawValue
            guard b[0] != 0, b[0] != 127, b[0] < 224,
                  !b.starts(with: [169, 254]),
                  !(b[0] == 198 && (18...19).contains(b[1])) else { return nil }
            return b
        }
        guard let ip = IPv6Address(input), !ip.isIPv4Mapped, !ip.isLinkLocal,
              !ip.isMulticast, !ip.isLoopback, !ip.isAny,
              !ip.rawValue.starts(with: [0xfd, 0x7a, 0x77, 0x61, 0x74, 0x61, 0x72, 0x75]) else { return nil }
        return ip.rawValue
    }

    func validate(domains: [String], networks: [String]) throws {
        guard (5...3600).contains(ttl) else { throw CaptureFailure("Fake-IP 有效期须为 5–3600 秒。") }
        guard (256...65532).contains(poolSize) else { throw CaptureFailure("每个地址池的映射上限须为 256–65532。") }
        guard rules.count <= 128, exclude.count <= 128, upstreams.count <= 8 else {
            throw CaptureFailure("最多设置 128 条 DNS 规则、128 个排除后缀和 8 个解析器。")
        }
        let custom = mode == .custom || rules.contains { $0.mode == .custom }
        if custom && upstreams.isEmpty { throw CaptureFailure("请填写指定解析器的 IP 地址。") }
        let addresses = upstreams.compactMap(Self.resolver)
        guard addresses.count == upstreams.count else {
            throw CaptureFailure("请填写有效的解析器 IP，不含端口、回环、链路本地或 Fake-IP 地址。")
        }
        guard Set(addresses).count == addresses.count else { throw CaptureFailure("请移除重复的解析器地址。") }
        for item in networks {
            guard let first = item.split(separator: "/").first else { continue }
            if let address = Self.resolver(String(first)), addresses.contains(address) {
                throw CaptureFailure("指定解析器与接管目标 IP 冲突，请调整接管范围。")
            }
        }

        let special = ["lan", "local", "localhost", "internal", "invalid", "arpa", "home.arpa"]
        var exclusions = Set<String>()
        for item in exclude {
            let suffix = item.lowercased()
            guard special.contains(suffix) || LocalTunSettings.validDomain(item) else {
                throw CaptureFailure("请填写有效的排除域名后缀，不含前导点和通配符。")
            }
            guard exclusions.insert(suffix).inserted else { throw CaptureFailure("请移除重复的排除后缀。") }
            if domains.contains(where: { $0.lowercased() == suffix || $0.lowercased().hasSuffix("." + suffix) }) {
                throw CaptureFailure("排除项覆盖了整个接管后缀，请移除冲突或只排除其子域。")
            }
        }
        var seen = Set<String>()
        for (index, rule) in rules.enumerated() {
            guard LocalTunSettings.validDomain(rule.suffix) else {
                throw CaptureFailure("DNS 规则 \(index + 1)：请填写完整的 ASCII 域名后缀，不含前导点和通配符。")
            }
            guard seen.insert(rule.suffix.lowercased()).inserted else {
                throw CaptureFailure("DNS 规则 \(index + 1) 的后缀重复。")
            }
        }
    }

    private static func file(_ store: ConfigStore) -> URL {
        store.directory.appending(path: "local-tun-dns.json")
    }

    static func load(from store: ConfigStore) throws -> Self {
        do {
            let value = try JSONDecoder().decode(Self.self, from: Data(contentsOf: file(store)))
            try value.validate(domains: [], networks: [])
            return value
        } catch CocoaError.fileReadNoSuchFile {
            return Self()
        } catch is DecodingError {
            throw ConfigStoreError.invalid
        }
    }

    func save(to store: ConfigStore, replacing original: Self, scope: LocalTunSettings) throws {
        try validate(domains: scope.domains, networks: scope.networks)
        try store.withLock {
            guard try Self.load(from: store) == original else { throw ConfigStoreError.conflict }
            try JSONEncoder().encode(self).write(to: Self.file(store), options: .atomic)
        }
    }

    /// 仅在用户确认后修复损坏的本地设置。无法读盘时不覆盖，其他窗口已修复时也不回滚。
    static func resetInvalid(in store: ConfigStore) throws {
        try store.withLock {
            do {
                _ = try load(from: store)
                throw ConfigStoreError.conflict
            } catch ConfigStoreError.invalid, is CaptureFailure {
                try JSONEncoder().encode(Self()).write(to: file(store), options: .atomic)
            }
        }
    }
}
