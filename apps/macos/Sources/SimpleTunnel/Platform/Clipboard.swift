import AppKit

enum CopyKind: CaseIterable, Identifiable {
    case address, socks, http, environment, curl

    var id: Self { self }

    var title: String {
        switch self {
        case .address: "代理地址"
        case .socks: "SOCKS5 URL"
        case .http: "HTTP URL"
        case .environment: "终端环境变量"
        case .curl: "curl 测试命令"
        }
    }

    var symbol: String {
        switch self {
        case .address: "link"
        case .socks: "square.3.layers.3d"
        case .http: "globe"
        case .environment: "terminal"
        case .curl: "chevron.left.forwardslash.chevron.right"
        }
    }

    func text(address: String, target: ProbeTarget) -> String? {
        func quote(_ argument: String) -> String {
            "'" + argument.replacingOccurrences(of: "'", with: "'\\''") + "'"
        }
        let http = "http://" + address
        switch self {
        case .address: return address
        case .socks: return "socks5h://" + address
        case .http: return http
        case .environment: return "export http_proxy=\(quote(http)) https_proxy=\(quote(http))"
        case .curl:
            guard target.error(for: .connect) == nil else { return nil }
            return "curl --noproxy '' --max-time 75 --proxy \(quote(http)) -- \(quote(target.url))"
        }
    }
}

func authority(_ host: String, _ port: Int) -> String {
    host.contains(":") ? "[\(host)]:\(port)" : "\(host):\(port)"
}

extension AppModel {
    var address: String? {
        guard !busy else { return nil }
        let host: String
        let port: Int
        switch snapshot.state {
        case .listening:
            guard let bound = snapshot.boundAddress, let assigned = snapshot.boundPort, assigned > 0 else { return nil }
            (host, port) = (bound, assigned)
        case .absent:
            guard config.proxy.errors.isEmpty, let fixed = Int(config.proxy.listenPort), fixed > 0,
                  record.version != nil else { return nil }
            (host, port) = (config.proxy.listenHost, fixed)
        default:
            return nil
        }
        let local = host == "::" ? "::1" : host == "0.0.0.0" ? "127.0.0.1" : host
        return authority(local, port)
    }

    func copyValue(_ kind: CopyKind) -> String? {
        guard let address, !config.proxy.isFixed || kind == .address else { return nil }
        return kind.text(address: address, target: config.probes.connect)
    }

    func copyProxy(_ kind: CopyKind) {
        if let value = copyValue(kind) { copy(value) }
    }

    func copy(_ text: String) {
        let board = NSPasteboard.general
        board.clearContents()
        if board.setString(text, forType: .string) {
            notify("已复制")
        } else {
            issue = "无法写入剪贴板，请重试。"
        }
    }
}
