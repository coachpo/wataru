import Foundation

struct Endpoint: Codable, Equatable, Identifiable, Sendable {
    var id = UUID().uuidString
    var name = ""
    var serverName = ""
    var caFile = ""
    var tokenFile = ""
    /// 恢复配置时只有信任方式，不把原电脑证书路径或私有 CA 装进备份。
    var requiresPrivateCA: Bool?
}

enum Transport: String, Codable, CaseIterable, Sendable {
    case uu = "uuRemote", cloudflare, tcp

    /// 值为 "uu" 的旧线路保存的是其他工具建立的本地映射，没有设备信息，按通用 TCP 沿用原地址。
    init(from decoder: Decoder) throws {
        let container = try decoder.singleValueContainer()
        let value = try container.decode(String.self)
        guard let transport = value == "uu" ? .tcp : Self(rawValue: value) else {
            throw DecodingError.dataCorruptedError(in: container, debugDescription: "未知线路类型")
        }
        self = transport
    }

    var title: String {
        switch self {
        case .cloudflare: "Cloudflare"
        case .uu: "UU 远程"
        case .tcp: "通用 TCP"
        }
    }
}

/// 内置 UU 要连接的设备，以及那台设备上的隧道服务。它既不是本机监听地址，也不是业务目标。
struct UUDestination: Codable, Equatable, Sendable {
    var deviceID = ""
    /// 仅供展示，在选择设备时记下。
    var deviceName = ""
    var host = "127.0.0.1"
    var port = "57723"

    var label: String { UUDevice.label(id: deviceID, name: deviceName) }
    var address: String { host.contains(":") ? "[\(host)]:\(port)" : "\(host):\(port)" }
}

struct Route: Codable, Equatable, Identifiable, Sendable {
    var id = UUID().uuidString
    var name = ""
    var endpointID = ""
    var transport = Transport.tcp
    var dialHost = "127.0.0.1"
    var dialPort = ""
    var uu: UUDestination?
    /// Cloudflare 发布的主机名，和 Linux 出口证书名称、本地拨号地址相互独立。
    var hostname: String?

    var cloudflareHost: String {
        get { hostname ?? "" }
        set { hostname = newValue.isEmpty ? nil : newValue }
    }

    /// UU 显示设备与它的出口端点；通用 TCP 显示实际拨号地址。
    var address: String {
        if transport == .cloudflare { return cloudflareHost }
        if transport == .uu, let uu { return "\(uu.label) · \(uu.address)" }
        let host = dialHost.contains(":") ? "[\(dialHost)]" : dialHost
        return "\(host):\(dialPort)"
    }
}

/// 运行位置由当前应用包提供，不是用户配置。不从磁盘、环境变量或 PATH 恢复可执行文件。
struct RuntimeConfig: Equatable, Sendable {
    var nodePath = Bundle.main.bundleURL.appending(path: "Contents/Helpers/node").path
    var projectPath = Bundle.main.bundleURL.appending(path: "Contents/Resources/core").path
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
    private enum CodingKeys: String, CodingKey {
        case proxy, limits, endpoints, routes, selectedRouteID, probes, preferences
        case capture, policy, routePolicy, routePolicies, dnsServers, bypass
    }

    var runtime = RuntimeConfig()
    var proxy = ProxyConfig()
    var limits = Limits()
    var endpoints: [Endpoint] = []
    var routes: [Route] = []
    var selectedRouteID: String?
    var probes = ProbeOptions()
    var preferences = Preferences()
    var capture = CaptureProfile()
    var policy = PolicyProfile()
    var routePolicy = RoutePolicy.automatic
    var routePolicies: [String: RoutePolicy] = [:]
    var dnsServers: [String] = []
    var bypass: [String] = []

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
    private enum CodingKeys: String, CodingKey {
        case step, endpoint, route, proxy, probes, capture, bypass, fixedProxy
    }

    var step: Int
    var runtime = RuntimeConfig()
    var endpoint: Endpoint
    var route: Route
    var proxy: ProxyConfig
    var probes: ProbeOptions
    var capture: CaptureProfile
    var bypass: [String]
    var fixedProxy = false

    init(step: Int = 1, runtime: RuntimeConfig = .init(), endpoint: Endpoint = .init(),
         route: Route? = nil, proxy: ProxyConfig = .init(), probes: ProbeOptions = .init(),
         capture: CaptureProfile = .init(), bypass: [String] = []) {
        self.step = step
        self.runtime = runtime
        self.endpoint = endpoint
        self.route = route ?? Route(endpointID: endpoint.id)
        self.proxy = proxy
        self.probes = probes
        self.capture = capture
        self.bypass = bypass
    }

    init(from decoder: Decoder) throws {
        let values = try decoder.container(keyedBy: CodingKeys.self)
        try self.init(step: values.decode(Int.self, forKey: .step),
                      endpoint: values.decode(Endpoint.self, forKey: .endpoint),
                      route: values.decode(Route.self, forKey: .route),
                      proxy: values.decode(ProxyConfig.self, forKey: .proxy),
                      probes: values.decode(ProbeOptions.self, forKey: .probes),
                      capture: values.decode(CaptureProfile.self, forKey: .capture),
                      bypass: values.decode([String].self, forKey: .bypass))
        if let choice = try values.decodeIfPresent(Bool.self, forKey: .fixedProxy) {
            fixedProxy = choice
            return
        }

        // 旧草稿切换方式后可能保留另一种方式的选择。只迁移当前线路适用的显式选择。
        enum LegacyKey: CodingKey { case externalFixedProxy, managedFixedProxy, externalProvider }
        let legacy = try decoder.container(keyedBy: LegacyKey.self)
        if route.transport == .tcp {
            let saved = try values.nestedContainer(keyedBy: LegacyKey.self, forKey: .route)
            if let provider = try saved.decodeIfPresent(String.self, forKey: .externalProvider),
               ["uu", "uuRemote", "cloudflare"].contains(provider) {
                fixedProxy = try legacy.decodeIfPresent(Bool.self, forKey: .externalFixedProxy) == true
            }
        } else {
            fixedProxy = try legacy.decodeIfPresent(Bool.self, forKey: .managedFixedProxy) == true
        }
    }

    /// “稍后配置”允许保存尚未通过表单校验的草稿，但不能把误填的 URL 凭据写入磁盘。
    var persistable: WizardDraft {
        var copy = self
        // 缺协议或端口未填完时 URLComponents 不一定能提取用户信息。只检查主机段，保留路径、查询中的 @。
        if probes.connect.url.range(of: #"^(?:[^:/?#]+:/*|//)?[^/?#]*@"#, options: .regularExpression) != nil {
            copy.probes.connect.url = ""
        }
        if proxy.fixedTarget?.contains("@") == true { copy.proxy.fixedTarget = "" }
        if route.hostname?.contains("@") == true { copy.route.hostname = nil }
        return copy
    }
}

/// 只包含影响运行的参数。修改显示名称或检查偏好不需要重启。
struct LaunchConfig: Codable, Equatable, Sendable {
    struct UU: Codable, Equatable, Sendable {
        var deviceID: String
        var exitHost: String
        var exitPort: Int
        /// 组件和账号目录随应用位置变化，发送时才补入，不参与配置比较。
        var helper: String?
        var stateDir: String?
    }

    struct Cloudflare: Codable, Equatable, Sendable {
        var hostname: String
        var helper: String?
        var stateDir: String?
    }

    struct Path: Codable, Equatable, Sendable {
        enum Kind: String, Codable, Sendable { case tcp, uu, cloudflare }
        var id: String
        var endpointID: String
        var kind: Kind
        var dialHost: String?
        var dialPort: Int?
        var uu: UU?
        var cloudflare: Cloudflare?
        var serverName: String
        var tokenFile: String
        var caFile: String?
    }

    var listenHost: String
    var listenPort: Int
    var dialHost: String?
    var dialPort: Int?
    var uu: UU?
    var serverName: String
    var tokenFile: String
    var caFile: String?
    var connectTimeoutMs: Int
    var heartbeatTimeoutMs: Int
    var stallTimeoutMs: Int
    var maxConnections: Int
    var fixedTarget: String?
    var cloudflare: Cloudflare?
    var selectedRouteID: String?
    var endpointID: String?
    var routePolicy = RoutePolicy.automatic
    var routePolicies: [String: RoutePolicy] = [:]
    var routes: [Path] = []
    var policy = PolicyProfile()
    var capture = CaptureProfile()
    var dnsServers: [String]?
    var bypass: [String]?
    var networkID: String?
}
