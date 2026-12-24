import Darwin
import Foundation
import Security
import SystemConfiguration

struct ProxyServiceChoice: Identifiable {
    let id: String
    let name: String
}

typealias ProxyServices = [String: [String: Any]]
enum ProxyEdit { case install, rebind, restore }

/// 读取、计算差异和提交必须处于同一个 SCPreferences 锁内。换代和恢复也要查找已不在当前网络位置的服务。
protocol ProxyPreferences: Sendable {
    func read(_ ids: Set<String>) throws -> ProxyServices
    func edit(_ ids: Set<String>, operation: ProxyEdit, _ change: (inout ProxyServices) throws -> Void) throws
}

struct SystemProxyPreferences: ProxyPreferences {
    static func services() throws -> [ProxyServiceChoice] {
        let services = try available(preferences(), allLocations: false)
        return services.compactMap { service in
            guard let id = SCNetworkServiceGetServiceID(service) as String?,
                  let name = SCNetworkServiceGetName(service) as String?,
                  let proxies = SCNetworkServiceCopyProtocol(service, kSCNetworkProtocolTypeProxies),
                  SCNetworkServiceGetEnabled(service), SCNetworkProtocolGetEnabled(proxies)
            else { return nil }
            return ProxyServiceChoice(id: id, name: name)
        }
    }

    private static func preferences() throws -> SCPreferences {
        guard let session = SCPreferencesCreate(nil, "TwinFerry" as CFString, nil) else { throw failure() }
        return session
    }

    private static func failure() -> CaptureFailure {
        CaptureFailure("无法读写系统代理（\(SCError())），请检查授权与网络服务。")
    }

    private static func available(_ prefs: SCPreferences, allLocations: Bool) throws -> [SCNetworkService] {
        if allLocations {
            guard let services = SCNetworkServiceCopyAll(prefs) as? [SCNetworkService] else { throw failure() }
            return services
        }
        guard let location = SCNetworkSetCopyCurrent(prefs),
              let services = SCNetworkSetCopyServices(location) as? [SCNetworkService] else { throw failure() }
        return services
    }

    private func proxies(_ prefs: SCPreferences, ids: Set<String>, allLocations: Bool) throws -> [String: SCNetworkProtocol] {
        var result: [String: SCNetworkProtocol] = [:]
        for service in try Self.available(prefs, allLocations: allLocations) {
            guard let id = SCNetworkServiceGetServiceID(service) as String?, ids.contains(id),
                  let item = SCNetworkServiceCopyProtocol(service, kSCNetworkProtocolTypeProxies),
                  allLocations || (SCNetworkServiceGetEnabled(service) && SCNetworkProtocolGetEnabled(item))
            else { continue }
            result[id] = item
        }
        return result
    }

    private func settings(_ item: SCNetworkProtocol) throws -> [String: Any] {
        // GetConfiguration 同时用 nil 表示「未配置」和「读取失败」。不能把后者当成可覆盖的空字典。
        guard let raw = SCNetworkProtocolGetConfiguration(item) else {
            guard SCError() == kSCStatusNoKey || SCError() == kSCStatusOK else { throw Self.failure() }
            return [:]
        }
        guard let value = raw as? [String: Any] else { throw Self.failure() }
        return value
    }

    func read(_ ids: Set<String>) throws -> ProxyServices {
        try proxies(Self.preferences(), ids: ids, allLocations: false).mapValues(settings)
    }

    func edit(_ ids: Set<String>, operation: ProxyEdit, _ change: (inout ProxyServices) throws -> Void) throws {
        var authorization: AuthorizationRef?
        let code = AuthorizationCreate(nil, nil, [.interactionAllowed, .extendRights], &authorization)
        guard code == errAuthorizationSuccess, let authorization else {
            throw CaptureFailure("系统代理授权失败（\(code)）。")
        }
        defer { AuthorizationFree(authorization, []) }
        guard let prefs = SCPreferencesCreateWithAuthorization(nil, "TwinFerry" as CFString, nil, authorization),
              SCPreferencesLock(prefs, false) else { throw Self.failure() }
        defer { SCPreferencesUnlock(prefs) }
        let items = try proxies(prefs, ids: ids, allLocations: operation != .install)
        guard operation != .install || items.count == ids.count else {
            throw CaptureFailure("所选网络服务已变更，请刷新后重新选择。")
        }
        let original = try items.mapValues(settings)
        var updated = original
        try change(&updated)
        var changed = false
        for (id, item) in items {
            guard let next = updated[id], !(next as NSDictionary).isEqual(original[id]) else { continue }
            guard SCNetworkProtocolSetConfiguration(item, next as CFDictionary) else { throw Self.failure() }
            changed = true
        }
        if changed && !SCPreferencesCommitChanges(prefs) { throw Self.failure() }
        // 上一次提交可能已写入偏好但未成功应用。保留恢复记录，直至运行配置也确认收到变更。
        if (changed || operation == .restore) && !SCPreferencesApplyChanges(prefs) { throw Self.failure() }
    }
}

/// 使用监管者返回的实际绑定地址，动态端口不能回退至用户输入的 0。
struct ProxyListener: Codable, Equatable, Sendable {
    let host: String
    let port: Int

    init(host: String, port: Int) throws {
        guard !host.isEmpty, (1...65535).contains(port) else { throw CaptureFailure.offline }
        self.host = switch host {
        case "0.0.0.0": "127.0.0.1"
        case "::": "::1"
        default: host
        }
        self.port = port
    }

    /// 获得系统写锁（可能刚经历授权弹窗）后再次确认端口。只尝试数字地址，不查 DNS 或发业务请求。
    func verify() throws {
        var hints = addrinfo()
        hints.ai_flags = AI_NUMERICHOST | AI_NUMERICSERV
        hints.ai_socktype = SOCK_STREAM
        var answer: UnsafeMutablePointer<addrinfo>?
        guard getaddrinfo(host, String(port), &hints, &answer) == 0, let answer else { throw CaptureFailure.offline }
        defer { freeaddrinfo(answer) }
        let address = answer.pointee
        let fd = socket(address.ai_family, SOCK_STREAM, IPPROTO_TCP)
        guard fd >= 0 else { throw CaptureFailure.offline }
        defer { close(fd) }
        guard fcntl(fd, F_SETFL, O_NONBLOCK) == 0 else { throw CaptureFailure.offline }
        if connect(fd, address.ai_addr, address.ai_addrlen) == 0 { return }
        guard errno == EINPROGRESS else { throw CaptureFailure.offline }
        var descriptor = pollfd(fd: fd, events: Int16(POLLOUT), revents: 0)
        var error: Int32 = 0
        var len = socklen_t(MemoryLayout.size(ofValue: error))
        guard poll(&descriptor, 1, 2000) == 1, descriptor.revents & Int16(POLLOUT) != 0,
              getsockopt(fd, SOL_SOCKET, SO_ERROR, &error, &len) == 0, error == 0 else {
            throw CaptureFailure.offline
        }
    }
}
