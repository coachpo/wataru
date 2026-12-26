import Darwin
import Foundation

enum NetworkFault: LocalizedError {
    case scope, conflict, unavailable, changed, timeout

    var errorDescription: String? {
        switch self {
        case .scope: "本地 TUN 只能接管指定域名和明确的公网单地址。"
        case .conflict: "接管范围与已有网络、DNS 或外层线路冲突。"
        case .unavailable: "无法准备本地 TUN 接口、路由或分域 DNS。"
        case .changed: "网络或接管归属已变化，请重新检查本地 TUN。"
        case .timeout: "本地 TUN 接管超时，已停止配置网络。"
        }
    }
}

/// 仅接受数字地址，不在特权进程内解析名称，也不把请求中的字符串直接交给系统工具。
struct NetworkIP: Hashable {
    let bytes: [UInt8]
    var v4: Bool { bytes.count == 4 }

    init(bytes: [UInt8]) { self.bytes = bytes }

    init?(_ literal: String) {
        guard !literal.utf8.contains(0), literal.utf8.count <= Int(INET6_ADDRSTRLEN) else { return nil }
        let v6 = literal.contains(":")
        var buffer = [UInt8](repeating: 0, count: v6 ? 16 : 4)
        guard inet_pton(v6 ? AF_INET6 : AF_INET, literal, &buffer) == 1 else { return nil }
        bytes = buffer
    }

    var text: String {
        var buffer = [CChar](repeating: 0, count: Int(INET6_ADDRSTRLEN))
        bytes.withUnsafeBytes { raw in
            _ = inet_ntop(v4 ? AF_INET : AF_INET6, raw.baseAddress, &buffer, socklen_t(buffer.count))
        }
        return String(decoding: buffer.prefix { $0 != 0 }.map { UInt8(bitPattern: $0) }, as: UTF8.self)
    }

    var synthetic: Bool {
        if v4 { return bytes[0] == 198 && (bytes[1] == 18 || bytes[1] == 19) }
        return bytes.starts(with: [0xfd, 0x7a, 0x77, 0x61, 0x74, 0x61, 0x72, 0x75])
    }

    var publicHost: Bool {
        if !v4 {
            return bytes[0] & 0xe0 == 0x20 && !bytes.starts(with: [0x20, 1, 0x0d, 0xb8])
        }
        return switch (bytes[0], bytes[1], bytes[2]) {
        case (0, _, _), (10, _, _), (100, 64...127, _), (127, _, _), (169, 254, _),
             (172, 16...31, _), (192, 0, 0), (192, 0, 2), (192, 168, _), (198, 18...19, _),
             (198, 51, 100), (203, 0, 113), (224..., _, _): false
        default: true
        }
    }
}

struct NetworkPlan {
    let domains: [String]
    let hosts: [NetworkIP]

    init(fakeIP: Bool, domains: [String], networks: [String], exclude: [String]) throws {
        guard fakeIP == !domains.isEmpty, fakeIP || !networks.isEmpty, domains.count <= 256,
              networks.count <= 128, exclude.count <= 1024 else { throw NetworkFault.scope }
        let suffixes = try domains.map { try Self.domain($0) }
        guard Set(suffixes).count == suffixes.count else { throw NetworkFault.scope }
        var outside = Set<NetworkIP>()
        for item in exclude {
            if let ip = NetworkIP(item) {
                guard !ip.synthetic else { throw NetworkFault.conflict }
                outside.insert(ip)
            } else {
                let name = try Self.domain(item, isExclusion: true)
                guard !suffixes.contains(where: { name == $0 || name.hasSuffix("." + $0) }) else {
                    throw NetworkFault.conflict
                }
            }
        }
        let addresses = try networks.map { input -> NetworkIP in
            let parts = input.split(separator: "/", omittingEmptySubsequences: false)
            guard let first = parts.first, let ip = NetworkIP(String(first)), ip.publicHost,
                  parts.count == 1 || (parts.count == 2 && parts[1] == (ip.v4 ? "32" : "128")) else {
                throw NetworkFault.scope
            }
            guard !outside.isEmpty, !outside.contains(ip) else { throw NetworkFault.conflict }
            return ip
        }
        guard Set(addresses).count == addresses.count else { throw NetworkFault.scope }
        self.domains = suffixes
        hosts = addresses
    }

    private static func domain(_ input: String, isExclusion: Bool = false) throws -> String {
        let value = input.lowercased()
        let labels = value.split(separator: ".", omittingEmptySubsequences: false)
        guard let last = labels.last, input.utf8.count <= 253, input.utf8.allSatisfy({ $0 < 128 }),
              labels.allSatisfy({ label in
                  (1...63).contains(label.count) && label.first != "-" && label.last != "-" &&
                  label.allSatisfy { $0.isLetter || $0.isNumber || $0 == "-" }
              }), isExclusion || (labels.count > 1 && last.contains(where: \.isLetter) &&
                                 !["arpa", "local", "localhost"].contains(last))
        else { throw NetworkFault.scope }
        return value
    }

    func checkDNS(servers: [String], suffixes: [String]) throws {
        for raw in servers {
            let address = String(raw.prefix { $0 != "%" })
            if let ip = NetworkIP(address), ip.synthetic || hosts.contains(ip) { throw NetworkFault.conflict }
        }
        for raw in suffixes {
            let other = raw.trimmingCharacters(in: CharacterSet(charactersIn: ".")).lowercased()
            if domains.contains(where: {
                other == $0 || other.hasSuffix("." + $0) || $0.hasSuffix("." + other)
            }) { throw NetworkFault.conflict }
        }
    }

    var routes: [[String]] {
        var result: [[String]] = domains.isEmpty ? [] : [
            ["-inet", "-net", "198.18.0.0/15"], ["-inet6", "-net", "fd7a:7761:7461:7275::/64"]
        ]
        for ip in hosts { result.append([ip.v4 ? "-inet" : "-inet6", "-host", ip.text]) }
        return result
    }
}
