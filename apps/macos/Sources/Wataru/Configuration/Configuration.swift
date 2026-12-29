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
    var corePath = Bundle.main.bundleURL.appending(path: "Contents/Helpers/wataru-core").path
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

/// 默认业务走哪里。没有命中用户规则的流量都按它处理。
enum Outbound: Hashable, Sendable {
    /// 由这台 Mac 直接连接。
    case local
    /// 在一个出口的各条线路之间自动选路。
    case automatic(endpointID: String)
    /// 只用这一条线路。
    case route(id: String)
}

/// 控制台保存的配置，也是编辑时的工作副本。`capture.serviceIDs`、`preferences` 和身份文件路径属于这台 Mac，
/// 其余是可移植的业务配置，交给内核的格式见 ``KernelConfiguration``。
struct Configuration: Codable, Equatable, Sendable {
    private enum CodingKeys: String, CodingKey {
        case proxy, limits, endpoints, routes, direct, selectedRouteID, probes, preferences
        case capture, policy, routePolicy, automaticPolicy, routePolicies, dnsServers, bypass
    }

    var runtime = RuntimeConfig()
    var proxy = ProxyConfig()
    var limits = Limits()
    var endpoints: [Endpoint] = []
    var routes: [Route] = []
    /// 默认业务由本机直连。`selectedRouteID` 仍保留上一次的远端选择，供切回和强制代理的规则使用。
    var direct: Bool?
    var selectedRouteID: String?
    var probes = ProbeOptions()
    var preferences = Preferences()
    var capture = CaptureProfile()
    var policy = PolicyProfile()
    var routePolicy = RoutePolicy.automatic
    /// 自动选路的偏好。锁定线路期间保留，改回自动时沿用。
    var automaticPolicy: RoutePolicy?
    var routePolicies: [String: RoutePolicy] = [:]
    var dnsServers: [String] = []
    var bypass: [String] = []

    var usesLocal: Bool { direct == true }

    /// 影响运行的内容。名称、检查目标和应用偏好的变化不需要通知运行中的入口。
    var operational: Configuration {
        var next = self
        next.probes = ProbeOptions()
        next.preferences = Preferences()
        next.automaticPolicy = nil
        for index in next.endpoints.indices {
            next.endpoints[index].name = ""
            next.endpoints[index].requiresPrivateCA = nil
        }
        for index in next.routes.indices {
            next.routes[index].name = ""
            next.routes[index].uu?.deviceName = ""
        }
        return next
    }

    /// 还没有选择去向时为空。它不等于允许直连。
    var outbound: Outbound? {
        if usesLocal { return .local }
        guard let route = selectedRoute else { return nil }
        return routePolicy == .locked ? .route(id: route.id) : .automatic(endpointID: route.endpointID)
    }

    /// 正在使用的远端线路。选择本机直连时没有，保留的选择见 ``selectedRoute``。
    var remoteRoute: Route? { usesLocal ? nil : selectedRoute }

    /// 内核用来标识这一选择的线路，本机直连时为空串。
    var activeRouteID: String? { usesLocal ? "" : selectedRouteID }

    /// 更换默认业务的去向。其他设置不变，远端选择在使用本机直连期间保留。
    mutating func choose(_ outbound: Outbound) {
        switch outbound {
        case .local:
            direct = true
        case .automatic(let endpointID):
            direct = nil
            if selectedRoute?.endpointID != endpointID {
                selectedRouteID = routes.first { $0.endpointID == endpointID }?.id
            }
            if routePolicy == .locked { routePolicy = automaticPolicy ?? .automatic }
        case .route(let id):
            direct = nil
            selectedRouteID = id
            if routePolicy != .locked { automaticPolicy = routePolicy }
            routePolicy = .locked
        }
    }

    /// 自动选路时怎样取舍。锁定期间只记下偏好，不解除锁定。
    var preference: RoutePolicy {
        get { routePolicy == .locked ? automaticPolicy ?? .automatic : routePolicy }
        set {
            automaticPolicy = newValue
            if routePolicy != .locked { routePolicy = newValue }
        }
    }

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
        let endpointID = routes.first { $0.id == id }?.endpointID
        routes.removeAll { $0.id == id }
        guard selectedRouteID == id else { return }
        // 自动选路时它只是难分先后时的首选，出口还有其他线路就继续使用这个出口。
        selectedRouteID = routePolicy == .locked ? nil : routes.first { $0.endpointID == endpointID }?.id
    }

    /// 连同它的线路一起删除。
    mutating func removeEndpoint(id: String) {
        for route in routes where route.endpointID == id { removeRoute(id: route.id) }
        endpoints.removeAll { $0.id == id }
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
