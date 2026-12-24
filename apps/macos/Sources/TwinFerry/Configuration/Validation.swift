import Foundation
import Network

private func decimal(_ text: String, in range: ClosedRange<Int>) -> Int? {
    guard text.utf8.allSatisfy({ (48...57).contains($0) }),
          let value = Int(text), range.contains(value) else { return nil }
    return value
}

private func validHost(_ value: String) -> Bool {
    guard !value.isEmpty,
          !value.contains(where: { $0.isWhitespace || $0.isNewline || "/@?#\\[]\0".contains($0) }) else {
        return false
    }
    return !value.contains(":") || IPv6Address(value) != nil
}

// 固定目标和 UU 设备上的隧道端点都由控制桥按 parseFixedTarget 解析。
private func validTargetHost(_ host: String) -> Bool {
    guard validHost(host), host.utf8.count <= 255, !host.contains("\u{FEFF}") else { return false }
    return !host.contains(":") || (!host.contains(".") && !host.contains("%"))
}

extension RuntimeConfig {
    var errors: [String: String] {
        var result: [String: String] = [:]
        if !nodePath.hasPrefix("/") { result["nodePath"] = "请选择 Node.js 可执行文件。" }
        if !projectPath.hasPrefix("/") { result["projectPath"] = "请选择项目目录。" }
        return result
    }
}

extension Endpoint {
    var errors: [String: String] {
        var result: [String: String] = [:]
        if name.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
            result["name"] = "请填写出口名称。"
        }
        if !validHost(serverName) { result["serverName"] = "请填写出口证书中的 DNS 名称或 IP 地址。" }
        if !tokenFile.hasPrefix("/") { result["tokenFile"] = "请选择客户端凭据文件。" }
        if !caFile.isEmpty && !caFile.hasPrefix("/") { result["caFile"] = "请选择信任证书文件。" }
        return result
    }
}

extension Route {
    var errors: [String: String] {
        var result: [String: String] = [:]
        if name.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
            result["name"] = "请填写线路名称。"
        }
        if endpointID.isEmpty { result["endpointID"] = "请选择所属出口。" }
        if transport == .uu {
            let uu = uu ?? UUDestination()
            if uu.deviceID.isEmpty { result["device"] = "请选择 UU 设备。" }
            if !validTargetHost(uu.host) { result["exitHost"] = "请填写出口端点的主机，不要包含协议或端口。" }
            if decimal(uu.port, in: 1...65535) == nil {
                result["exitPort"] = "出口端点的端口必须为 1–65535 的整数。"
            }
            return result
        }
        if !validHost(dialHost) { result["dialHost"] = "请填写转发主机，不要包含协议或端口。" }
        if decimal(dialPort, in: 1...65535) == nil {
            result["dialPort"] = "转发端口必须为 1–65535 的整数。"
        }
        return result
    }
}

/// 与入口预检一致，只比较能在表单中确定的地址，不解析线路域名。
private enum ListenerHost: Equatable {
    case v4(IPv4Address), v6(IPv6Address), name(String)

    init(_ host: String) {
        let value = host.hasSuffix(".") ? String(host.dropLast()) : host
        if let address = IPv4Address(value) {
            self = .v4(address)
        } else if let address = IPv6Address(String(value.prefix { $0 != "%" })) {
            if address.isIPv4Mapped, let mapped = address.asIPv4 { self = .v4(mapped) }
            else { self = .v6(address) }
        } else {
            self = .name(value.lowercased())
        }
    }

    var isLoopback: Bool {
        switch self {
        case .v4(let ip): ip.rawValue.first == 127
        case .v6(let ip): ip.isLoopback
        case .name(let name): name == "localhost"
        }
    }

    func includes(_ remote: Self) -> Bool {
        if self == remote { return true }
        if remote == .v4(.any) { return self == .v4(.loopback) || self == .v6(.any) }
        if remote == .v6(.any) { return self == .v6(.loopback) }
        if self == .name("localhost") { return remote == .v4(.loopback) || remote == .v6(.loopback) }
        if remote == .name("localhost") {
            return [.v4(.loopback), .v6(.loopback), .v4(.any), .v6(.any)].contains(self)
        }
        if self == .v6(.any) { return remote.isLoopback }
        if self == .v4(.any), case .v4 = remote { return remote.isLoopback }
        return false
    }
}

extension ProxyConfig {
    /// 目标由出口访问；不在 Mac 解析域名，也不拿它和 Mac 的监听地址判冲突。
    private static func validTarget(_ value: String) -> Bool {
        guard let separator = value.lastIndex(of: ":") else { return false }
        let host = String(value[..<separator])
        let port = String(value[value.index(after: separator)...])
        guard port.utf8.count <= 5, decimal(port, in: 1...65535) != nil else { return false }
        if host.hasPrefix("[") && host.hasSuffix("]") {
            let ip = String(host.dropFirst().dropLast())
            return ip.contains(":") && validTargetHost(ip)
        }
        return !host.contains(":") && validTargetHost(host)
    }

    var errors: [String: String] {
        var result: [String: String] = [:]
        if !validHost(listenHost) { result["listenHost"] = "请填写监听主机，不要包含协议或端口。" }
        if decimal(listenPort, in: 0...65535) == nil {
            result["listenPort"] = "监听端口必须为 0–65535 的整数。"
        }
        if let fixedTarget, !Self.validTarget(fixedTarget) {
            result["fixedTarget"] = "请填写主机:端口或 [IPv6]:端口，端口为 1–65535。"
        }
        return result
    }

    var isLoopback: Bool {
        ListenerHost(listenHost).isLoopback
    }

    /// 表单不进行网络查询。动态端口、别名等在获得实际监听地址后另行核对。
    func conflicts(with route: Route) -> Bool {
        // 内置 UU 的本机端点由系统分配，出口端点又在另一台设备上，都不会与本地监听冲突。
        guard route.transport != .uu, let port = decimal(listenPort, in: 1...65535),
              port == decimal(route.dialPort, in: 1...65535) else { return false }
        return ListenerHost(listenHost).includes(ListenerHost(route.dialHost))
    }
}

extension Limits {
    // 用十进制整数换算，不能把 1.001 秒经二进制浮点再截断为 1000 毫秒。
    static func milliseconds(_ seconds: String) -> Int? {
        let parts = seconds.split(separator: ".", maxSplits: 1, omittingEmptySubsequences: false)
        guard let first = parts.first, let whole = decimal(String(first), in: 0...2_147_483) else {
            return nil
        }
        var result = whole * 1_000
        if parts.count == 2 {
            let fraction = parts[1]
            guard (1...3).contains(fraction.count),
                  let digits = decimal((fraction + "00").prefix(3).description, in: 0...999) else { return nil }
            result += digits
        }
        return (1...2_147_483_647).contains(result) ? result : nil
    }

    var errors: [String: String] {
        var result: [String: String] = [:]
        for (field, seconds) in [
            ("connectSeconds", connectSeconds), ("heartbeatSeconds", heartbeatSeconds),
            ("stallSeconds", stallSeconds)
        ] where Self.milliseconds(seconds) == nil {
            result[field] = "请输入 0.001–2147483.647 秒，最多三位小数。"
        }
        if decimal(maxConnections, in: 0...9_007_199_254_740_991) == nil {
            result["maxConnections"] = "请输入 0–9007199254740991 的整数，0 表示不限。"
        }
        return result
    }
}

extension Configuration {
    func errors(for route: Route) -> [String: String] {
        var result = route.errors
        if !endpoints.contains(where: { $0.id == route.endpointID }) {
            result["endpointID"] = "请选择所属出口。"
        }
        if proxy.conflicts(with: route) {
            result["dialPort"] = "转发端口与本地监听端口 \(proxy.listenPort) 冲突。"
        }
        return result
    }

    var errors: [String: String] {
        var result = runtime.errors
        result.merge(proxy.errors, uniquingKeysWith: { first, _ in first })
        result.merge(limits.errors, uniquingKeysWith: { first, _ in first })
        guard let route = selectedRoute else {
            result["selectedRouteID"] = "请先选择线路。"
            return result
        }
        result.merge(errors(for: route), uniquingKeysWith: { first, _ in first })
        if let endpoint = selectedEndpoint {
            result.merge(endpoint.errors, uniquingKeysWith: { first, _ in first })
        }
        return result
    }

    var launchConfig: LaunchConfig? {
        guard errors.isEmpty, let endpoint = selectedEndpoint, let route = selectedRoute,
              let local = Int(proxy.listenPort),
              let connect = Limits.milliseconds(limits.connectSeconds),
              let heartbeat = Limits.milliseconds(limits.heartbeatSeconds),
              let stall = Limits.milliseconds(limits.stallSeconds),
              let count = Int(limits.maxConnections) else { return nil }
        let managed = route.transport == .uu
        let uu = route.uu.flatMap { uu in
            Int(uu.port).map { LaunchConfig.UU(deviceID: uu.deviceID, exitHost: uu.host, exitPort: $0) }
        }
        return LaunchConfig(
            listenHost: proxy.listenHost, listenPort: local, dialHost: managed ? nil : route.dialHost,
            dialPort: managed ? nil : Int(route.dialPort), uu: managed ? uu : nil,
            serverName: endpoint.serverName, tokenFile: endpoint.tokenFile,
            caFile: endpoint.caFile.isEmpty ? nil : endpoint.caFile, connectTimeoutMs: connect,
            heartbeatTimeoutMs: heartbeat, stallTimeoutMs: stall, maxConnections: count,
            fixedTarget: proxy.fixedTarget
        )
    }
}
