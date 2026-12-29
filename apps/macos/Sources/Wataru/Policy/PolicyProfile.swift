import Foundation
import Network

enum PolicyMode: String, Codable, CaseIterable, Sendable {
    case smart, proxy, auto, custom, direct

    var title: String {
        switch self {
        case .smart: "智能分流"
        case .proxy: "全局代理"
        case .auto: "自动代理"
        case .custom: "自定义规则"
        case .direct: "全局直连"
        }
    }

    var explanation: String {
        switch self {
        case .smart: "已识别的中国大陆与内网目标直连，已识别的境外目标使用代理。域名信息优先于 IP 归属。"
        case .proxy: "未命中覆盖规则的适用流量使用代理。接管范围不变，组件通信与必要排除项仍然直连。"
        case .auto: "先尝试直连，仅当建链失败且尚未发送业务数据时才可能转用代理。不会重放请求。"
        case .custom: "按顺序匹配自定义规则，未匹配的目标使用默认动作。"
        case .direct: "未命中覆盖规则的目标直连。不停止本地入口，也不会把固定映射改为本机访问。"
        }
    }
}

enum RoutePolicy: String, Codable, CaseIterable, Sendable {
    case automatic, preferUU, preferCloudflare, locked

    var title: String {
        switch self {
        case .automatic: "自动选择"
        case .preferUU: "\(Transport.uu.title)优先"
        case .preferCloudflare: "\(Transport.cloudflare.title) 优先"
        case .locked: "锁定所选线路"
        }
    }
}

enum PolicyAction: String, Codable, CaseIterable, Sendable {
    case direct, proxy, auto

    var title: String {
        switch self {
        case .direct: "直连"
        case .proxy: "代理"
        case .auto: "直连优先，建链失败再尝试代理"
        }
    }
}

enum RuleAction: String, Codable, CaseIterable, Sendable {
    case direct, proxy, reject

    var title: String {
        switch self {
        case .direct: "直连"
        case .proxy: "代理"
        case .reject: "拒绝"
        }
    }

    var explanation: String {
        switch self {
        case .direct: "明确指定直连后，即使连接失败也不会转用代理。"
        case .proxy: "指定线路不可用时不会改为直连。留空时跟随默认出口，切换默认出口后随之变化。"
        case .reject: "拒绝连接匹配的目标，不直连，也不经过出口。"
        }
    }
}

enum RuleKind: String, Codable, CaseIterable, Sendable {
    case app, domain, suffix, ip, cidr, geosite, geoip

    var title: String {
        switch self {
        case .app: "应用"
        case .domain: "精确域名"
        case .suffix: "域名后缀"
        case .ip: "IP 地址"
        case .cidr: "CIDR"
        case .geosite: "GeoSite"
        case .geoip: "GeoIP"
        }
    }

    var example: String {
        switch self {
        case .app: "应用签名标识，例如 com.example.client"
        case .domain: "www.example.com"
        case .suffix: "example.com"
        case .ip: "192.0.2.1 或 2001:db8::1"
        case .cidr: "192.0.2.0/24 或 2001:db8::/32"
        case .geosite, .geoip: "cn 或 foreign"
        }
    }
}

struct PolicyRule: Codable, Equatable, Identifiable, Sendable {
    var id = UUID().uuidString
    var enabled = true
    var type = RuleKind.domain
    var value = ""
    var action = RuleAction.proxy
    var endpointID: String?
    var routeID: String?

    static func target(_ host: String, action: RuleAction) -> Self {
        let isIP = IPv4Address(host) != nil || IPv6Address(host) != nil
        return Self(type: isIP ? .ip : .domain, value: host, action: action)
    }

    func destination(in config: Configuration) -> String {
        guard action == .proxy else { return action.title }
        if let routeID {
            guard let route = config.routes.first(where: { $0.id == routeID }) else { return "未知线路" }
            let name = config.endpoints.first(where: { $0.id == route.endpointID })?.name ?? "未知出口"
            return "\(name) · \(route.name)"
        }
        if let endpointID {
            return config.endpoints.first(where: { $0.id == endpointID })?.name ?? "未知出口"
        }
        return "默认出口"
    }

    func referenceError(in config: Configuration) -> String? {
        if action != .proxy && (endpointID != nil || routeID != nil) { return "\(action.title)规则不能指定出口或线路。" }
        if let endpointID, !config.endpoints.contains(where: { $0.id == endpointID }) {
            return "找不到指定的出口，请重新选择。"
        }
        if let routeID {
            guard let route = config.routes.first(where: { $0.id == routeID }) else {
                return "找不到指定的线路，请重新选择。"
            }
            if let endpointID, route.endpointID != endpointID { return "所选线路不属于此出口。" }
        }
        return nil
    }
}

struct PolicyProfile: Codable, Equatable, Sendable {
    var mode = PolicyMode.smart
    var defaultAction = PolicyAction.proxy
    var unknownAction = PolicyAction.auto
    var rules: [PolicyRule] = []

    func references(route: Route) -> Bool { rules.contains { $0.routeID == route.id } }
    func references(endpoint: Endpoint) -> Bool { rules.contains { $0.endpointID == endpoint.id } }

    mutating func insertOrReplace(_ rule: PolicyRule) {
        if let index = rules.firstIndex(where: { $0.id == rule.id }) { rules[index] = rule }
        else { rules.insert(rule, at: 0) }
    }

    func referenceError(in config: Configuration) -> String? {
        for (index, rule) in rules.enumerated() {
            if let issue = rule.referenceError(in: config) { return "规则 \(index + 1)：\(issue)" }
        }
        return nil
    }

    // 导入只替换分流模式、默认动作及覆盖规则，不导入身份、接管或本机运行参数。
    static func read(from data: Data) throws -> Self {
        let profile = try JSONDecoder().decode(Self.self, from: data)
        let ids = Set(profile.rules.map(\.id))
        guard !ids.contains(""), ids.count == profile.rules.count else {
            throw DesktopError(code: "ERR_RULE_ID", message: "规则 ID 不能为空或重复。")
        }
        return profile
    }

    func data() throws -> Data {
        let encoder = JSONEncoder()
        encoder.outputFormatting = [.prettyPrinted, .sortedKeys, .withoutEscapingSlashes]
        return try encoder.encode(self)
    }
}

/// 出口一侧使用的 DNS 服务器，以逗号或空白分隔。
struct ResolverDraft: Equatable {
    var text: String

    init(_ servers: [String]) { text = servers.joined(separator: ", ") }

    var servers: [String] {
        text.split { $0.isWhitespace || $0 == "," || $0 == "，" }.map(String.init)
    }

    var error: String? {
        for ip in servers where ip.contains("%") || (IPv4Address(ip) == nil && IPv6Address(ip) == nil) {
            return "请填写 IPv4 或 IPv6 地址，以逗号分隔。"
        }
        return nil
    }
}
