import Foundation

/// 交给内核的业务配置，格式与 `wataru-config` 一致，凭据只以文件引用出现。
///
/// 全部出口和线路都原样交出。哪些会用到、要读取哪些身份、哪些组合不能同时成立由内核决定，控制台不推算。
/// 名称只供界面显示，不交给内核，改名因此不影响运行。
struct KernelConfiguration: Codable, Equatable, Sendable {
    struct Inbound: Codable, Equatable, Sendable {
        var listenHost: String
        var listenPort: Int
        var fixedTarget: String?
        var connectTimeoutMs: Int
        var heartbeatTimeoutMs: Int
        var stallTimeoutMs: Int
        var maxConnections: Int
    }

    struct Endpoint: Codable, Equatable, Sendable {
        var id: String
        var serverName: String
        var caFile: String?
        var tokenFile: String
    }

    struct UU: Codable, Equatable, Sendable {
        var deviceID: String
        var exitHost: String
        var exitPort: Int
    }

    struct Cloudflare: Codable, Equatable, Sendable {
        var hostname: String
    }

    struct Route: Codable, Equatable, Sendable {
        enum Kind: String, Codable, Sendable { case tcp, uu, cloudflare }
        var id: String
        var endpointID: String
        var kind: Kind
        var dialHost: String?
        var dialPort: Int?
        var uu: UU?
        var cloudflare: Cloudflare?
    }

    struct Selection: Codable, Equatable, Sendable {
        var direct: Bool
        var routeID: String?
        var policy: RoutePolicy
    }

    struct Capture: Codable, Equatable, Sendable {
        var mode: CaptureMode
        /// 只有 TUN 使用。
        var mtu: Int?
        var dnsProxy: Bool
    }

    var version = 2
    var inbound: Inbound
    var endpoints: [Endpoint]
    var routes: [Route]
    var selection: Selection
    var routePolicies: [String: RoutePolicy]
    var policy: PolicyProfile
    var capture: Capture
    var dnsServers: [String]
    var bypass: [String]
}

/// 一次预检、启动或切换的全部输入。
struct LaunchConfig: Codable, Equatable, Sendable {
    /// 组件和登录目录随应用位置变化，发送时才补入，不参与配置比较。
    struct Component: Codable, Equatable, Sendable {
        var helper: String
        var stateDir: String
    }

    struct Components: Codable, Equatable, Sendable {
        var uu: Component
        var cloudflare: Component
    }

    var configuration: KernelConfiguration
    var components: Components?
    var networkID: String?
}

/// 内核对一份配置的答复：它实际会用到的出口和线路。
struct RunPlan: Codable, Equatable, Sendable {
    /// 默认出口所选的线路，本机直连时为空串。
    var routeID: String
    var direct = false
    /// 会用到的线路，所选线路在最前。
    var routes: [String]
    var endpoints: [String] = []
    var needsRoutes = false
    var fixedTarget: String?
}

extension Configuration {
    /// 没有填完的闲置线路也要交出，由内核指出真正缺少的内容。端口不是数字时按未填写处理。
    private func kernelRoute(_ route: Route) -> KernelConfiguration.Route {
        let port = { (text: String) in UInt16(text).map(Int.init) ?? 0 }
        var next = KernelConfiguration.Route(id: route.id, endpointID: route.endpointID, kind: .tcp)
        switch route.transport {
        case .tcp:
            next.dialHost = route.dialHost
            next.dialPort = port(route.dialPort)
        case .uu:
            let uu = route.uu ?? UUDestination()
            next.kind = .uu
            next.uu = .init(deviceID: uu.deviceID, exitHost: uu.host, exitPort: port(uu.port))
        case .cloudflare:
            next.kind = .cloudflare
            next.cloudflare = .init(hostname: route.cloudflareHost)
        }
        return next
    }

    /// 表单内容可以交给内核时才有。能否运行由内核判断。
    var launchConfig: LaunchConfig? {
        guard errors.isEmpty,
              let port = Int(proxy.listenPort),
              let connect = Limits.milliseconds(limits.connectSeconds),
              let heartbeat = Limits.milliseconds(limits.heartbeatSeconds),
              let stall = Limits.milliseconds(limits.stallSeconds),
              let count = Int(limits.maxConnections) else { return nil }
        return LaunchConfig(configuration: KernelConfiguration(
            inbound: .init(listenHost: proxy.listenHost, listenPort: port, fixedTarget: proxy.fixedTarget,
                           connectTimeoutMs: connect, heartbeatTimeoutMs: heartbeat, stallTimeoutMs: stall,
                           maxConnections: count),
            endpoints: endpoints.map {
                .init(id: $0.id, serverName: $0.serverName, caFile: $0.caFile.isEmpty ? nil : $0.caFile,
                      tokenFile: $0.tokenFile)
            },
            routes: routes.map(kernelRoute),
            selection: .init(direct: usesLocal, routeID: selectedRouteID, policy: routePolicy),
            routePolicies: routePolicies, policy: policy,
            capture: .init(mode: capture.mode, mtu: capture.mode == .tun ? capture.mtu : nil, dnsProxy: capture.dnsProxy),
            dnsServers: dnsServers, bypass: bypass
        ))
    }
}
