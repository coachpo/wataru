import Foundation
import NetworkExtension
import SystemExtensions

struct ExtensionStatus: Sendable {
    enum Phase { case connected, connecting, reconnecting, stopping, disconnected, missing }
    let phase: Phase
    let dnsEnabled: Bool
    var detail: String?
    var matchesBridge = false

    func title(for profile: CaptureProfile) -> String {
        let state = switch phase {
        case .connected: "已连接"
        case .connecting: "连接中"
        case .reconnecting: "正在恢复"
        case .stopping: "正在停止"
        case .disconnected: "已断开"
        case .missing: "未启用"
        }
        let dns = profile.dnsProxy ? (dnsEnabled ? " · DNS 配置已启用" : " · DNS 未启用") : ""
        return "\(profile.mode.title) · \(state)\(dns)"
    }
}

@MainActor
protocol ExtensionManaging {
    func preflight() throws
    func checkResume(_ profile: CaptureProfile) async throws
    func activate() async throws
    func start(_ lease: CaptureLease, bridge: CaptureBridge) async throws
    func status(_ lease: CaptureLease, matching bridge: CaptureBridge) async throws -> ExtensionStatus
    func stop(_ lease: CaptureLease) async throws
}

/// 请求明确在主队列上回调。等待用户批准时不阻塞服务的停止或退出；批准后由用户重试连接。
@MainActor
private final class Activation: NSObject, @preconcurrency OSSystemExtensionRequestDelegate {
    private var result: CheckedContinuation<Void, Error>?

    func submit(_ identifier: String) async throws {
        let request = OSSystemExtensionRequest.activationRequest(forExtensionWithIdentifier: identifier, queue: .main)
        // OSSystemExtensionRequest.delegate 是弱引用；必须保留到系统回调。
        defer { withExtendedLifetime(self) {} }
        request.delegate = self
        try await withCheckedThrowingContinuation { continuation in
            result = continuation
            OSSystemExtensionManager.shared.submitRequest(request)
        }
    }

    private func complete(_ error: Error? = nil) {
        guard let result else { return }
        self.result = nil
        if let error { result.resume(throwing: error) }
        else { result.resume() }
    }

    func request(_ request: OSSystemExtensionRequest, actionForReplacingExtension existing: OSSystemExtensionProperties,
                 withExtension ext: OSSystemExtensionProperties) -> OSSystemExtensionRequest.ReplacementAction {
        .replace
    }

    func requestNeedsUserApproval(_ request: OSSystemExtensionRequest) {
        complete(CaptureFailure("请在系统设置中批准 TwinFerry 网络扩展，然后重试接管。"))
    }

    func request(_ request: OSSystemExtensionRequest, didFinishWithResult result: OSSystemExtensionRequest.Result) {
        if result == .completed { complete() }
        else { complete(CaptureFailure("重启 Mac 后网络扩展才会生效。")) }
    }

    func request(_ request: OSSystemExtensionRequest, didFailWithError error: Error) { complete(error) }
}

@MainActor
final class CaptureExtensions: ExtensionManaging {
    private var identifier: String { (Bundle.main.bundleIdentifier ?? "") + ".network" }
    private var launched: (owner: String, manager: NEVPNManager, lifecycle: TunnelLifecycle)?

    func preflight() throws {
        guard Bundle.main.object(forInfoDictionaryKey: "TwinFerryNetworkProvisioned") as? Bool == true,
              Bundle.main.bundleIdentifier != nil else {
            throw CaptureFailure("当前构建没有网络扩展签名和配置描述文件。请安装具备相应能力的 TwinFerry。")
        }
    }

    func activate() async throws {
        let request = Activation()
        try await request.submit(identifier)
    }

    func checkResume(_ profile: CaptureProfile) async throws {
        // 这些 manager 只能枚举本应用的配置。其他企业 VPN / DNS 代理的互斥影响须在暂停前告知用户。
        let candidates = try await managers(for: profile.mode)
        guard !candidates.contains(where: { $0.isEnabled }) else { throw CaptureFailure.changed }
        if profile.dnsProxy {
            let dns = NEDNSProxyManager.shared()
            try await dns.loadFromPreferences()
            guard !dns.isEnabled, dns.providerProtocol == nil else { throw CaptureFailure.changed }
        }
    }

    func providerProtocol(_ lease: CaptureLease, bridge: CaptureBridge) -> NETunnelProviderProtocol {
        let provider = NETunnelProviderProtocol()
        provider.providerBundleIdentifier = identifier
        provider.providerConfiguration = bridge.configuration(owner: lease.owner)
        provider.serverAddress = "127.0.0.1"
        // 仅地址式 TUN 需要让显式包含/排除路由优先于系统更具体的路由。includeAllNetworks 会使其失效。
        provider.includeAllNetworks = false
        if lease.profile.mode == .tun { provider.enforceRoutes = true }
        return provider
    }

    func dnsProtocol(_ lease: CaptureLease, bridge: CaptureBridge) -> NEDNSProxyProviderProtocol? {
        guard lease.profile.mode.usesNetworkExtension, lease.profile.dnsProxy else { return nil }
        let dnsProvider = NEDNSProxyProviderProtocol()
        dnsProvider.providerBundleIdentifier = identifier
        dnsProvider.providerConfiguration = bridge.configuration(owner: lease.owner)
        return dnsProvider
    }

    func start(_ lease: CaptureLease, bridge: CaptureBridge) async throws {
        let manager: NEVPNManager = lease.profile.mode == .tun ? NETunnelProviderManager() : NETransparentProxyManager()
        manager.protocolConfiguration = providerProtocol(lease, bridge: bridge)
        manager.localizedDescription = "TwinFerry · \(lease.profile.mode.title)"
        manager.isEnabled = true
        try await manager.saveToPreferences()
        try await manager.loadFromPreferences()
        guard owns(manager, lease), manager.isEnabled,
              bridge.matches((manager.protocolConfiguration as? NETunnelProviderProtocol)?.providerConfiguration)
        else { throw CaptureFailure.changed }

        // 需要独立 DNS 的外层通路必须在 TUN 路由生效前具备解析配置。
        if let dnsProvider = dnsProtocol(lease, bridge: bridge) {
            let dns = NEDNSProxyManager.shared()
            try await dns.loadFromPreferences()
            guard dns.providerProtocol == nil || owns(dns, lease) else { throw CaptureFailure.changed }
            dns.providerProtocol = dnsProvider
            dns.localizedDescription = "TwinFerry · DNS"
            dns.isEnabled = true
            try await dns.saveToPreferences()
            try await dns.loadFromPreferences()
            guard owns(dns, lease), dns.isEnabled, bridge.matches(dns.providerProtocol?.providerConfiguration)
            else { throw CaptureFailure.changed }
        }
        try Task.checkCancellation()
        let lifecycle = TunnelLifecycle(manager.connection)
        try lifecycle.start()
        launched = (lease.owner, manager, lifecycle)
    }

    func status(_ lease: CaptureLease, matching bridge: CaptureBridge) async throws -> ExtensionStatus {
        var dnsEnabled = false
        var matchesDNS = true
        if lease.profile.dnsProxy {
            let dns = NEDNSProxyManager.shared()
            try await dns.loadFromPreferences()
            dnsEnabled = owns(dns, lease) && dns.isEnabled
            matchesDNS = bridge.matches(dns.providerProtocol?.providerConfiguration)
        }
        guard let manager = try await find(lease), manager.isEnabled else {
            return ExtensionStatus(phase: .missing, dnsEnabled: dnsEnabled)
        }
        let phase: ExtensionStatus.Phase
        var detail: String?
        switch manager.connection.status {
        case .connected: phase = .connected
        case .connecting: phase = .connecting
        case .reasserting: phase = .reconnecting
        case .disconnecting: phase = .stopping
        case .invalid: phase = .missing
        case .disconnected:
            phase = .disconnected
            do { try await manager.connection.fetchLastDisconnectError() }
            catch { detail = error.localizedDescription }
        @unknown default: phase = .missing
        }
        let provider = manager.protocolConfiguration as? NETunnelProviderProtocol
        return ExtensionStatus(phase: phase, dnsEnabled: dnsEnabled, detail: detail,
                               matchesBridge: matchesDNS && bridge.matches(provider?.providerConfiguration))
    }

    func stop(_ lease: CaptureLease) async throws {
        // 透明代理或 TUN 仍在处理流量时不能先撤掉配套 DNS。超时或取消保留两项配置及恢复记录。
        try await disconnect(lease)
        if lease.profile.dnsProxy {
            let dns = NEDNSProxyManager.shared()
            try await dns.loadFromPreferences()
            if owns(dns, lease) { try await dns.removeFromPreferences() }
        }
    }

    private func disconnect(_ lease: CaptureLease) async throws {
        let manager: NEVPNManager
        let lifecycle: TunnelLifecycle
        if let launched, launched.owner == lease.owner {
            manager = launched.manager
            lifecycle = launched.lifecycle
            try await manager.loadFromPreferences()
            guard owns(manager, lease) else {
                guard lifecycle.isStopped else { throw CaptureFailure.changed }
                self.launched = nil
                return
            }
        } else {
            guard let saved = try await find(lease) else { return }
            manager = saved
            lifecycle = TunnelLifecycle(manager.connection)
        }
        try await lifecycle.stopAndRemove {
            try await manager.loadFromPreferences()
            guard owns(manager, lease) else { return nil }
            return manager.connection.status
        } remove: {
            try await manager.removeFromPreferences()
        }
        if launched?.owner == lease.owner { launched = nil }
    }

    private func managers(for mode: CaptureMode) async throws -> [NEVPNManager] {
        if mode == .tun { return try await NETunnelProviderManager.loadAllFromPreferences() }
        return try await NETransparentProxyManager.loadAllFromPreferences()
    }

    private func find(_ lease: CaptureLease) async throws -> NEVPNManager? {
        try await managers(for: lease.profile.mode).first { owns($0, lease) }
    }

    private func owns(_ manager: NEVPNManager, _ lease: CaptureLease) -> Bool {
        guard let provider = manager.protocolConfiguration as? NETunnelProviderProtocol else { return false }
        return provider.providerBundleIdentifier == identifier && provider.providerConfiguration?["owner"] as? String == lease.owner
    }

    private func owns(_ manager: NEDNSProxyManager, _ lease: CaptureLease) -> Bool {
        manager.providerProtocol?.providerBundleIdentifier == identifier &&
            manager.providerProtocol?.providerConfiguration?["owner"] as? String == lease.owner
    }
}
