import Foundation

/// 一条控制错误只拒绝本次请求里的相应输入。定位用的线路不一定是该输入的所有者。
final class RejectedField {
    enum Owner { case route, endpoint, routes, policy, settings(SettingsTab) }

    private enum Input: Equatable {
        case runtime(RuntimeConfig)
        case fixedSupport(RuntimeConfig, String?)
        case uuSupport(RuntimeConfig)
        case destination(routeID: String, value: String)
        case identity(endpointID: String, value: String)
        case forwarding(routeID: String, host: String, port: String, listenHost: String, listenPort: String)
        case endpointChoice(routeID: String, endpointID: String)
        case bind(host: String, port: String)
        case target(String?)
        case limit(String)
        case capture(CaptureProfile, Bool)
        case bypass(CaptureMode, [String])
        case dns([String])
        case policy(PolicyProfile, CaptureMode, RoutePolicy, String?)
    }

    let field: String
    let routeID: String?
    private let input: Input?
    private enum Capability { case fixed, uu }
    private let capability: Capability?
    var requiresSupport: Bool { capability != nil }

    init(_ field: String, error: DesktopError, candidate: Configuration?, routeID: String?) {
        self.field = field
        self.routeID = error.routeID ?? candidate?.selectedRouteID ?? routeID
        let support: Capability? = error.code == "ERR_FIXED_UNSUPPORTED" ? .fixed : error.capability == "uu" ? .uu : nil
        capability = support
        var target = candidate
        if let route = error.routeID { target?.selectedRouteID = route }
        input = target.flatMap { Self.input(field, in: $0, capability: support) }
    }

    var owner: Owner? {
        switch field {
        case "tokenFile", "caFile", "serverName": .endpoint
        case "dialPort", "dialHost", "hostname", "endpointID", "device", "exitHost", "exitPort": .route
        case "listenPort", "listenHost", "fixedTarget", "capture", "mtu", "bypass": .settings(.proxy)
        case "routes", "routePolicy", "selectedRouteID": .routes
        case "policy", "dnsServers": .policy
        case "nodePath", "projectPath", "connectSeconds", "heartbeatSeconds", "stallSeconds", "maxConnections":
            .settings(.advanced)
        default: nil
        }
    }

    private static func identity(_ field: String, _ endpoint: Endpoint) -> Input? {
        let value: String
        switch field {
        case "tokenFile": value = endpoint.tokenFile
        case "caFile": value = endpoint.caFile
        case "serverName": value = endpoint.serverName
        default: return nil
        }
        return .identity(endpointID: endpoint.id, value: value)
    }

    private static func input(_ field: String, in config: Configuration, capability: Capability?) -> Input? {
        let proxy = config.proxy
        switch field {
        case "nodePath", "projectPath":
            switch capability {
            case .fixed: return .fixedSupport(config.runtime, proxy.fixedTarget)
            case .uu: return config.selectedRoute?.transport == .uu ? .uuSupport(config.runtime) : nil
            case nil: return .runtime(config.runtime)
            }
        case "device", "exitHost", "exitPort":
            guard let route = config.selectedRoute, route.transport == .uu else { return nil }
            let uu = route.uu ?? UUDestination()
            let value = field == "device" ? uu.deviceID : field == "exitHost" ? uu.host : uu.port
            return .destination(routeID: route.id, value: value)
        case "hostname":
            guard let route = config.selectedRoute, route.transport == .cloudflare else { return nil }
            return .destination(routeID: route.id, value: route.cloudflareHost)
        case "dialPort", "dialHost":
            guard let route = config.selectedRoute, route.transport == .tcp else { return nil }
            return .forwarding(routeID: route.id, host: route.dialHost, port: route.dialPort,
                               listenHost: proxy.listenHost, listenPort: proxy.listenPort)
        case "endpointID":
            guard let route = config.selectedRoute else { return nil }
            return .endpointChoice(routeID: route.id, endpointID: route.endpointID)
        case "listenPort", "listenHost": return .bind(host: proxy.listenHost, port: proxy.listenPort)
        case "fixedTarget": return .target(proxy.fixedTarget)
        case "capture", "mtu": return .capture(config.capture, proxy.isFixed)
        case "bypass": return .bypass(config.capture.mode, config.bypass)
        case "dnsServers": return .dns(config.dnsServers)
        case "policy": return .policy(config.policy, config.capture.mode, config.routePolicy, config.selectedRouteID)
        case "connectSeconds": return .limit(config.limits.connectSeconds)
        case "heartbeatSeconds": return .limit(config.limits.heartbeatSeconds)
        case "stallSeconds": return .limit(config.limits.stallSeconds)
        case "maxConnections": return .limit(config.limits.maxConnections)
        default: return config.selectedEndpoint.flatMap { identity(field, $0) }
        }
    }

    func matches(_ candidate: Configuration) -> Bool {
        guard let input else { return false }
        return input == Self.input(field, in: candidate, capability: capability)
    }

    // 预检不绑定端口，也不能排除实际分配地址与转发地址冲突。
    var requiresListener: Bool {
        switch input {
        case .bind, .forwarding: true
        default: false
        }
    }

    func checkedByFiles(runtime: RuntimeConfig, endpoint: Endpoint?) -> Bool {
        guard let input else { return false }
        if let endpoint { return input == Self.identity(field, endpoint) }
        return input == .runtime(runtime)
    }
}

extension AppModel {
    func draftChanged(to candidate: Configuration) {
        guard let rejectedField, showWizard || showingFailedForm else { return }
        // 从切换失败进入的编辑器会修改被拒绝的线路，但不能同时改变已选线路。
        var edited = candidate
        if !showWizard { edited.selectedRouteID = rejectedField.routeID }
        if !rejectedField.matches(edited) { formErrors = [:] }
    }

    // 安装包可能已更新。重新检查后仍由下一次完整预检确认目标支持。
    func reselectRuntime() {
        if rejectedField?.requiresSupport == true { formErrors = [:] }
    }

    func acceptPreflight(_ candidate: Configuration) {
        guard let rejectedField, !rejectedField.requiresListener, rejectedField.matches(candidate) else { return }
        formErrors = [:]
    }

    func acceptFileCheck(_ observed: RejectedField?, runtime: RuntimeConfig, endpoint: Endpoint?) {
        guard let observed, observed === rejectedField,
              observed.checkedByFiles(runtime: runtime, endpoint: endpoint) else { return }
        formErrors = [:]
    }
}
