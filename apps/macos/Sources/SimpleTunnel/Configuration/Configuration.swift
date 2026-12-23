import Foundation

struct Endpoint: Codable, Equatable, Identifiable, Sendable {
    var id = UUID().uuidString
    var name = ""
    var serverName = ""
    var caFile = ""
    var tokenFile = ""
}

enum Transport: String, Codable, CaseIterable, Sendable {
    case cloudflare, uu, tcp

    var title: String {
        switch self {
        case .cloudflare: "Cloudflare"
        case .uu: "UU 远程"
        case .tcp: "通用 TCP"
        }
    }
}

struct Route: Codable, Equatable, Identifiable, Sendable {
    var id = UUID().uuidString
    var name = ""
    var endpointID = ""
    var transport = Transport.cloudflare
    var dialHost = "127.0.0.1"
    var dialPort = ""

    var dialAddress: String {
        let host = dialHost.contains(":") ? "[\(dialHost)]" : dialHost
        return "\(host):\(dialPort)"
    }
}

struct RuntimeConfig: Codable, Equatable, Sendable {
    var nodePath = ""
    var projectPath = ""
}

struct ProxyConfig: Codable, Equatable, Sendable {
    var listenHost = "127.0.0.1"
    var listenPort = "57724"
    // nil 表示协议代理；空字符串仅表示用户选了固定映射但尚未填完目标。
    var fixedTarget: String?

    var isFixed: Bool { fixedTarget != nil }
    var entryName: String { isFixed ? "TCP 映射" : "代理" }
    var addressLabel: String { isFixed ? "本地映射地址" : "应用代理地址" }
}

struct Limits: Codable, Equatable, Sendable {
    var connectSeconds = "15"
    var heartbeatSeconds = "90"
    var stallSeconds = "300"
    var maxConnections = "1024"
}

enum Appearance: String, Codable, CaseIterable, Sendable {
    case system, light, dark

    var title: String {
        switch self {
        case .system: "跟随系统"
        case .light: "浅色"
        case .dark: "深色"
        }
    }
}

struct Preferences: Codable, Equatable, Sendable {
    var launchAtLogin = false
    var startOnOpen = false
    var keepRunningOnQuit = true
    var showMenuBar = true
    var notifyOnUnexpectedExit = false
    var appearance = Appearance.system
}

struct Configuration: Codable, Equatable, Sendable {
    var runtime = RuntimeConfig()
    var proxy = ProxyConfig()
    var limits = Limits()
    var endpoints: [Endpoint] = []
    var routes: [Route] = []
    var selectedRouteID: String?
    var probes = ProbeOptions()
    var preferences = Preferences()

    var selectedRoute: Route? { routes.first { $0.id == selectedRouteID } }

    var selectedEndpoint: Endpoint? {
        guard let route = selectedRoute else { return nil }
        return endpoints.first { $0.id == route.endpointID }
    }

    mutating func upsert(_ endpoint: Endpoint) {
        if let index = endpoints.firstIndex(where: { $0.id == endpoint.id }) {
            endpoints[index] = endpoint
        } else {
            endpoints.append(endpoint)
        }
    }

    mutating func upsert(_ route: Route) {
        if let index = routes.firstIndex(where: { $0.id == route.id }) {
            routes[index] = route
        } else {
            if routes.isEmpty { selectedRouteID = route.id }
            routes.append(route)
        }
    }

    mutating func removeRoute(id: String) {
        routes.removeAll { $0.id == id }
        if selectedRouteID == id { selectedRouteID = nil }
    }

    @discardableResult
    mutating func removeEndpoint(id: String) -> Bool {
        guard !routes.contains(where: { $0.endpointID == id }),
              let index = endpoints.firstIndex(where: { $0.id == id }) else { return false }
        endpoints.remove(at: index)
        return true
    }
}

struct WizardDraft: Codable, Equatable, Sendable {
    var step: Int
    var runtime: RuntimeConfig
    var endpoint: Endpoint
    var route: Route
    var proxy: ProxyConfig
    var probes: ProbeOptions

    init(step: Int = 1, runtime: RuntimeConfig = .init(), endpoint: Endpoint = .init(),
         route: Route? = nil, proxy: ProxyConfig = .init(), probes: ProbeOptions = .init()) {
        self.step = step
        self.runtime = runtime
        self.endpoint = endpoint
        self.route = route ?? Route(endpointID: endpoint.id)
        self.proxy = proxy
        self.probes = probes
    }

    /// “稍后配置”允许保存尚未通过表单校验的草稿，但不能把误填的 URL 凭据写入磁盘。
    var persistable: WizardDraft {
        var copy = self
        if let url = URLComponents(string: probes.connect.url), url.user != nil || url.password != nil {
            copy.probes.connect.url = ""
        }
        if proxy.fixedTarget?.contains("@") == true { copy.proxy.fixedTarget = "" }
        return copy
    }
}

/// 只包含会影响客户端进程的参数。修改名称、其他线路或检查偏好不需要重启。
struct LaunchConfig: Codable, Equatable, Sendable {
    var listenHost: String
    var listenPort: Int
    var dialHost: String
    var dialPort: Int
    var serverName: String
    var tokenFile: String
    var caFile: String?
    var connectTimeoutMs: Int
    var heartbeatTimeoutMs: Int
    var stallTimeoutMs: Int
    var maxConnections: Int
    var fixedTarget: String?
}
