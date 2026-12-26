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
        if !nodePath.hasPrefix("/") { result["nodePath"] = "内置运行时路径无效，请重新安装 TwinFerry。" }
        if !projectPath.hasPrefix("/") { result["projectPath"] = "内置控制组件路径无效，请重新安装 TwinFerry。" }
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
        if requiresPrivateCA == true && caFile.isEmpty { result["caFile"] = "请重新选择此出口的私有 CA。" }
        return result
    }
}

extension Route {
    private var validHostname: Bool {
        let host = cloudflareHost
        let labels = host.split(separator: ".", omittingEmptySubsequences: false)
        guard host.utf8.count <= 253, labels.count > 1, IPv4Address(host) == nil else { return false }
        return labels.allSatisfy { label in
            (1...63).contains(label.utf8.count) && label.first != "-" && label.last != "-" &&
                label.allSatisfy { $0.isASCII && ($0.isLetter || $0.isNumber || $0 == "-") }
        }
    }

    var errors: [String: String] {
        var result: [String: String] = [:]
        if name.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
            result["name"] = "请填写线路名称。"
        }
        if endpointID.isEmpty { result["endpointID"] = "请选择所属出口。" }
        if transport == .cloudflare {
            if !validHostname {
                result["hostname"] = "请填写 Tunnel 的完整域名，不含协议、端口或路径。国际化域名请使用 Punycode。"
            }
            return result
        }
        if transport == .uu {
            let uu = uu ?? UUDestination()
            if uu.deviceID.isEmpty { result["device"] = "请选择 UU 设备。" }
            if !validTargetHost(uu.host) { result["exitHost"] = "请填写出口端点的主机，不要包含协议或端口。" }
            if decimal(uu.port, in: 1...65535) == nil {
                result["exitPort"] = "出口端点的端口必须为 1–65535 的整数。"
            }
            return result
        }
        if !validHost(dialHost) { result["dialHost"] = "请填写主机名或 IP 地址，不要包含协议或端口。" }
        if decimal(dialPort, in: 1...65535) == nil {
            result["dialPort"] = "端口必须为 1–65535 的整数。"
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

/// 拨号点只能标识一次直连确认的范围。即使是非回环 IP，也可能是别处的转发端口。
struct TCPDialPoint: Hashable, Sendable {
    let routeID: String
    let endpointID: String
    let serverName: String
    private let caFile: String
    private let tokenFile: String
    let host: String
    let port: Int

    init?(_ route: Route, in config: Configuration) {
        guard route.transport == .tcp, validHost(route.dialHost),
              let port = decimal(route.dialPort, in: 1...65535),
              let endpoint = config.endpoints.first(where: { $0.id == route.endpointID }) else { return nil }
        let address = ListenerHost(route.dialHost)
        guard !address.isLoopback, address != .v4(.any), address != .v6(.any) else { return nil }
        routeID = route.id
        endpointID = endpoint.id
        serverName = endpoint.serverName
        caFile = endpoint.caFile
        tokenFile = endpoint.tokenFile
        host = route.dialHost
        self.port = port
    }

    var isNumeric: Bool {
        !host.contains("%") && (IPv4Address(host) != nil || IPv6Address(host) != nil)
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

    func overlaps(_ other: ProxyConfig) -> Bool {
        guard let port = decimal(listenPort, in: 1...65535),
              port == decimal(other.listenPort, in: 1...65535) else { return false }
        let a = ListenerHost(listenHost), b = ListenerHost(other.listenHost)
        return a.includes(b) || b.includes(a)
    }

    /// 表单不进行网络查询。动态端口、别名等在获得实际监听地址后另行核对。
    func conflicts(with route: Route) -> Bool {
        // 内置传输的本机端点由组件动态分配，不与之前填写的通用 TCP 端点混用。
        guard route.transport == .tcp, let port = decimal(listenPort, in: 1...65535),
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
            result["dialPort"] = "拨号端口与本地监听端口 \(proxy.listenPort) 冲突。"
        }
        return result
    }

    var errors: [String: String] {
        var result = runtime.errors
        result.merge(proxy.errors, uniquingKeysWith: { first, _ in first })
        result.merge(limits.errors, uniquingKeysWith: { first, _ in first })
        if proxy.isFixed {
            if capture.mode != .manual || capture.dnsProxy { result["capture"] = "固定 TCP 映射不支持系统接管。" }
        } else {
            result["capture"] = capture.validationError ?? tunnelDNSRequirement
            result["policy"] = policy.referenceError(in: self)
            result["dnsServers"] = PolicyDraft(self).resolverError
        }
        guard let route = selectedRoute else {
            result["selectedRouteID"] = "请先选择线路。"
            return result
        }
        result.merge(errors(for: route), uniquingKeysWith: { first, _ in first })
        if let endpoint = selectedEndpoint {
            result.merge(endpoint.errors, uniquingKeysWith: { first, _ in first })
        }
        for other in activeRoutes.dropFirst() {
            if let message = errors(for: other).sorted(by: { $0.key < $1.key }).first?.value ??
                endpoints.first(where: { $0.id == other.endpointID })?.errors.values.first {
                result["routes"] = "请检查「\(other.name)」：\(message)"
                break
            }
        }
        return result
    }

    /// 首条为用户所选线路。除明确的代理规则外，其他出口不启动辅助进程，也不读取凭据。
    var activeRoutes: [Route] {
        guard let selectedRoute else { return [] }
        if routePolicy == .locked { return [selectedRoute] }
        let rules = proxy.isFixed ? [] : policy.rules.filter { $0.enabled && $0.action == .proxy }
        return [selectedRoute] + routes.filter { route in
            guard route.id != selectedRoute.id else { return false }
            if route.endpointID == selectedRoute.endpointID { return true }
            return rules.contains { rule in
                if let id = rule.routeID { return route.id == id }
                return route.endpointID == rule.endpointID
            }
        }
    }

    /// 线路重连依赖的域名不能由已断开的隧道解析。仅看外层拨号点，不检查 TLS 身份或业务目标。
    var tunnelDNSRequirement: String? {
        guard capture.mode == .tun, !capture.dnsProxy, !proxy.isFixed else { return nil }
        guard let route = activeRoutes.first(where: { route in
            route.transport != .tcp || (IPv4Address(route.dialHost) == nil && IPv6Address(route.dialHost) == nil)
        }) else { return nil }
        let name = route.name.isEmpty ? route.transport.title : route.name
        return "线路「\(name)」需要引导解析。使用 TUN 时请勾选「同时启用独立的 DNS 代理」，否则隧道断线后可能无法重连。"
    }

    private func path(_ route: Route) -> LaunchConfig.Path? {
        guard let endpoint = endpoints.first(where: { $0.id == route.endpointID }) else { return nil }
        var path = LaunchConfig.Path(id: route.id, endpointID: endpoint.id, kind: .tcp,
                                     serverName: endpoint.serverName, tokenFile: endpoint.tokenFile,
                                     caFile: endpoint.caFile.isEmpty ? nil : endpoint.caFile)
        switch route.transport {
        case .tcp:
            path.dialHost = route.dialHost
            path.dialPort = Int(route.dialPort)
        case .uu:
            guard let uu = route.uu, let port = Int(uu.port) else { return nil }
            path.kind = .uu
            path.uu = .init(deviceID: uu.deviceID, exitHost: uu.host, exitPort: port)
        case .cloudflare:
            path.kind = .cloudflare
            path.cloudflare = .init(hostname: route.cloudflareHost)
        }
        return path
    }

    var launchConfig: LaunchConfig? {
        guard errors.isEmpty,
              let local = Int(proxy.listenPort),
              let connect = Limits.milliseconds(limits.connectSeconds),
              let heartbeat = Limits.milliseconds(limits.heartbeatSeconds),
              let stall = Limits.milliseconds(limits.stallSeconds),
              let count = Int(limits.maxConnections) else { return nil }
        let routes = activeRoutes
        let paths = routes.compactMap(path)
        guard let selected = paths.first, paths.count == routes.count else { return nil }
        return LaunchConfig(
            listenHost: proxy.listenHost, listenPort: local, dialHost: selected.dialHost,
            dialPort: selected.dialPort, uu: selected.uu,
            serverName: selected.serverName, tokenFile: selected.tokenFile,
            caFile: selected.caFile, connectTimeoutMs: connect,
            heartbeatTimeoutMs: heartbeat, stallTimeoutMs: stall, maxConnections: count,
            fixedTarget: proxy.fixedTarget, cloudflare: selected.cloudflare,
            selectedRouteID: selected.id, endpointID: selected.endpointID,
            routePolicy: routePolicy, routePolicies: routePolicies, routes: paths,
            policy: proxy.isFixed ? PolicyProfile(mode: .proxy) : policy, capture: capture,
            dnsServers: proxy.isFixed || dnsServers.isEmpty ? nil : dnsServers,
            bypass: capture.mode == .tun && !bypass.isEmpty ? bypass : nil
        )
    }
}
