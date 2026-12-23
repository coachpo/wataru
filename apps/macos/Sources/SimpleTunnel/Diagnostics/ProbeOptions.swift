import Foundation

enum ProbeMode: String, Codable, Sendable {
    case quick, full
}

enum ProbeProtocol: String, Codable, Sendable {
    case connect = "CONNECT"
    case socks = "SOCKS5"
    case http = "HTTP"

    var title: String { self == .socks ? "SOCKS5h" : rawValue }
}

struct ProbeTarget: Codable, Equatable, Sendable {
    var url = ""
    var expectedStatus = "200"
    var expectedText = ""

    func error(for method: ProbeProtocol) -> String? {
        urlError(for: method) ?? statusError
    }

    func urlError(for method: ProbeProtocol) -> String? {
        guard let parts = URLComponents(string: url),
              let scheme = parts.scheme?.lowercased(),
              let host = parts.host, !host.isEmpty,
              parts.url != nil, !url.contains("\\"),
              url.rangeOfCharacter(from: .whitespacesAndNewlines) == nil,
              (1...65535).contains(parts.port ?? 80) else {
            return "请输入含协议和主机的完整网址。"
        }
        if parts.user != nil || parts.password != nil { return "检查网址不能包含身份凭据。" }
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

    var methods: [ProbeProtocol] { mode == .quick ? [.connect] : [.socks, .http, .connect] }

    subscript(method: ProbeProtocol) -> ProbeTarget {
        get {
            switch method {
            case .connect: connect
            case .socks: socks
            case .http: http
            }
        }
        set {
            switch method {
            case .connect: connect = newValue
            case .socks: socks = newValue
            case .http: http = newValue
            }
        }
    }

    var error: String? {
        methods.lazy.compactMap { self[$0].error(for: $0) }.first
    }
}
