import Network
import SwiftUI
import UniformTypeIdentifiers

extension LocalTunRuleKind {
    var title: String {
        switch self {
        case .keyword: "域名关键词"
        case .port: "目标端口"
        case .process: "进程名"
        case .bundle: "应用 Bundle ID"
        default: RuleKind(rawValue: rawValue)?.title ?? rawValue
        }
    }

    var example: String {
        switch self {
        case .keyword: "example"
        case .port: "443 或 8000-8090"
        case .process: "Example Helper"
        case .bundle: "com.example.client"
        default: RuleKind(rawValue: rawValue)?.example ?? ""
        }
    }

    var isGroup: Bool { self == .geoip || self == .geosite }
    var isApplication: Bool { self == .process || self == .bundle }
}

extension LocalTunRule {
    /// 仅检查输入格式，匹配、顺序及实际选路由同一策略引擎判定。
    var validationError: String? {
        guard !value.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty,
              value.rangeOfCharacter(from: .controlCharacters) == nil else { return "请填写匹配值。" }
        switch type {
        case .domain, .suffix:
            let host = type == .suffix && value.hasPrefix(".") ? String(value.dropFirst()) : value
            let name = host.hasSuffix(".") ? String(host.dropLast()) : host
            guard !name.contains(where: { $0.isWhitespace || "/?#@\\%:[]*".contains($0) }),
                  let ascii = URL(string: "https://\(name)")?.host, IPv4Address(ascii) == nil,
                  ascii.utf8.count <= 253,
                  ascii.split(separator: ".", omittingEmptySubsequences: false).allSatisfy({
                      (1...63).contains($0.utf8.count) && $0.allSatisfy { $0.isLetter || $0.isNumber || "-_".contains($0) }
                  }) else { return "请填写域名，不含协议、端口、路径或通配符。" }
        case .ip, .cidr:
            let parts = value.split(separator: "/", omittingEmptySubsequences: false)
            let address = String(parts[0])
            let v6 = IPv6Address(address)
            guard !value.contains("%"), parts.count == (type == .ip ? 1 : 2),
                  IPv4Address(address) != nil || v6 != nil else { return "请检查地址格式，例如 \(type.example)。" }
            if type == .cidr {
                let lengths = v6 == nil ? 0...32 : (v6?.isIPv4Mapped == true ? 96...128 : 0...128)
                guard let length = Int(parts[1]), String(length) == parts[1], lengths.contains(length) else {
                    return "请检查 CIDR 前缀长度。"
                }
            }
        case .geoip, .geosite:
            if !["cn", "foreign"].contains(value.lowercased()) { return "请选择有效的数据分组。" }
        case .port:
            let parts = value.split(separator: "-", omittingEmptySubsequences: false)
            let ports = parts.compactMap { Int($0) }
            guard parts.count <= 2, parts.count == ports.count,
                  parts.allSatisfy({ $0.utf8.count <= 5 && $0.utf8.allSatisfy { (48...57).contains($0) } }),
                  let first = ports.first, let last = ports.last, 1 <= first, first <= last, last <= 65535 else {
                return "请填写 1–65535 内的端口或从小到大的范围，如 8000-8090。"
            }
        case .process, .bundle, .keyword: break
        }
        return nil
    }
}
