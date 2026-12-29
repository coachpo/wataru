import AppKit
import Network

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
            guard target.error(for: .connect) == nil, let scheme = target.url.range(of: "://"),
                  var base = target.targetComponents else { return nil }
            // curl 不会替查询参数编码非 ASCII 字节。分别处理主机和请求路径，避免重新转义
            // 已经编码的百分号、查询中的方括号或 IPv6 地址分隔符。
            let resource = target.url[scheme.upperBound...].drop { !"/?#".contains($0) }
            let ascii = CharacterSet(charactersIn: "!"..."~")
            base.path = ""
            base.query = nil
            base.fragment = nil
            guard let origin = base.url,
                  let encoded = String(resource).addingPercentEncoding(withAllowedCharacters: ascii) else { return nil }
            return "curl --globoff --noproxy '' --max-time 75 --proxy \(quote(http)) -- \(quote(origin.absoluteString + encoded))"
        }
    }
}

func authority(_ host: String, _ port: Int) -> String {
    host.contains(":") ? "[\(host)]:\(port)" : "\(host):\(port)"
}

extension AppModel {
    /// 更换出口时监听不变，地址仍可复制。
    var address: String? {
        busy && phase != .switching ? nil : entryAddress
    }

    // 校验新参数期间仍可显示旧实例的实际监听地址，但复制动作要等变更结束。
    var entryAddress: String? {
        let host: String
        let port: Int
        switch visibleState {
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
        if host == "0.0.0.0" { return authority("127.0.0.1", port) }
        if let ip = IPv6Address(host) {
            if ip.isAny { return authority("::1", port) }
            if ip.isIPv4Mapped, ip.asIPv4 == .any { return authority("::ffff:127.0.0.1", port) }
        }
        return authority(host, port)
    }

    func entryValue(_ kind: CopyKind) -> String? {
        guard let entryAddress, !config.proxy.isFixed || kind == .address else { return nil }
        return kind.text(address: entryAddress, target: config.probes.connect)
    }

    func copyValue(_ kind: CopyKind) -> String? {
        address == nil ? nil : entryValue(kind)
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
