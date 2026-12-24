import Foundation

enum ProbeMode: String, Codable, Sendable {
    case quick, full
}

enum ProbeProtocol: String, Codable, Sendable {
    case connect = "CONNECT"
    case socks = "SOCKS5"
    case http = "HTTP"
    case tcp = "TCP"

    var title: String { self == .socks ? "SOCKS5h" : rawValue }
}

struct ProbeTarget: Codable, Equatable, Sendable {
    var url = ""
    var expectedStatus = "200"
    var expectedText = ""

    // URL 的路径和查询会按原始 UTF-8 编码，预期正文也按字节匹配，不能沿用规范等价文本的检查。
    static func == (lhs: Self, rhs: Self) -> Bool {
        lhs.url.utf8.elementsEqual(rhs.url.utf8) && lhs.expectedStatus == rhs.expectedStatus &&
            lhs.expectedText.utf8.elementsEqual(rhs.expectedText.utf8)
    }

    func error(for method: ProbeProtocol) -> String? {
        urlError(for: method) ?? statusError
    }

    // 先统一处理原文与百分号转义的 UTF-8。Foundation 对整个 Unicode 域名做 IDNA
    // 转换会附带更短的 DNS 总长限制；逐标签转换后再按 OPEN 的主机字节数校验。
    var targetComponents: URLComponents? {
        let ascii = CharacterSet(charactersIn: "!"..."~")
        guard let input = url.addingPercentEncoding(withAllowedCharacters: ascii),
              var parts = URLComponents(string: input),
              let host = parts.url?.host(percentEncoded: false), !host.isEmpty else { return nil }
        if host.utf8.contains(where: { $0 >= 128 }) {
            var label = URLComponents()
            label.scheme = parts.scheme
            var names: [String] = []
            for name in host.components(separatedBy: CharacterSet(charactersIn: ".。．｡")) {
                if name.isEmpty { names.append(""); continue }
                label.host = name
                guard let encoded = label.url?.host() else { return nil }
                names.append(encoded)
            }
            parts.host = names.joined(separator: ".")
        }
        return parts
    }

    func urlError(for method: ProbeProtocol) -> String? {
        guard let parts = targetComponents,
              let scheme = parts.scheme?.lowercased(),
              let host = parts.url?.host(percentEncoded: false), !host.isEmpty,
              !url.contains("\\"),
              url.rangeOfCharacter(from: .whitespacesAndNewlines) == nil,
              (1...65535).contains(parts.port ?? 80) else {
            return "请输入含协议和主机的完整网址。"
        }
        if parts.user != nil || parts.password != nil { return "检查网址不能包含身份凭据。" }
        if host.utf8.count > 255 { return "检查目标主机名编码后不能超过 255 字节。" }
        switch method {
        case .connect where scheme != "https": return "CONNECT 检查需使用 HTTPS。"
        case .http where scheme != "http": return "普通 HTTP 检查需使用 http:// 网址。"
        case .socks where !["http", "https"].contains(scheme): return "请输入 HTTP 或 HTTPS 网址。"
        default: break
        }
        return nil
    }

    var statusError: String? {
        guard expectedStatus.utf8.count == 3, let status = Int(expectedStatus), (200...599).contains(status) else {
            return "预期状态码应为 200–599。"
        }
        return nil
    }
}

struct ProbeOptions: Codable, Equatable, Sendable {
    var mode: ProbeMode = .quick
    var connect = ProbeTarget()
    var socks = ProbeTarget()
    var http = ProbeTarget()

    // 仅代理模式有可编辑的 HTTP 检查目标；固定入口只验证建链。
    struct Method: Identifiable {
        let id: ProbeProtocol
        let target: WritableKeyPath<ProbeOptions, ProbeTarget>
    }

    var methods: [Method] {
        let connect = Method(id: .connect, target: \.connect)
        if mode == .quick { return [connect] }
        return [Method(id: .socks, target: \.socks), Method(id: .http, target: \.http), connect]
    }

    var error: String? {
        methods.lazy.compactMap { self[keyPath: $0.target].error(for: $0.id) }.first
    }
}
