import Foundation
import NetworkExtension
import os

final class TransparentProxyProvider: NETransparentProxyProvider, @unchecked Sendable {
    private let startup = ProviderStartup()
    private let flows = FlowRegistry()

    override func startProxy(options: [String: Any]? = nil, completionHandler: @escaping (Error?) -> Void) {
        let transport = protocolConfiguration as? NETunnelProviderProtocol
        startup.run(transport?.providerConfiguration, reply: completionHandler) { [self] config in
            try await flows.start(config)
            let settings = NETransparentProxyNetworkSettings(tunnelRemoteAddress: "127.0.0.1")
            settings.includedNetworkRules = [.outbound]
            do { try await setTunnelNetworkSettings(settings) }
            catch {
                await flows.stop()
                throw error
            }
        }
    }

    override func handleNewFlow(_ flow: NEAppProxyFlow) -> Bool {
        let transfer = FlowTransfer(flow)
        // false here grants direct network access. Errors in the bridge,
        // policy engine or exit must never take this branch.
        if transfer.component { return false }
        flows.accept(transfer, dns: false)
        return true
    }

    override func stopProxy(with reason: NEProviderStopReason) async {
        await startup.stop()
        await clearSettings()
        await flows.stop()
    }
}

final class DNSProxyProvider: NEDNSProxyProvider, @unchecked Sendable {
    private let startup = ProviderStartup()
    private let flows = FlowRegistry()

    override func startProxy(options: [String: Any]? = nil, completionHandler: @escaping (Error?) -> Void) {
        startup.run(options, reply: completionHandler) { [self] config in
            try await flows.start(config)
        }
    }

    override func handleNewFlow(_ flow: NEAppProxyFlow) -> Bool {
        // Unlike a transparent proxy, false would terminate a DNS flow.
        flows.accept(FlowTransfer(flow), dns: true)
        return true
    }

    override func stopProxy(with reason: NEProviderStopReason) async {
        await startup.stop()
        await flows.stop()
    }
}

private final class FlowRegistry: Sendable {
    private struct State: Sendable {
        var config: BridgeConfiguration?
        var active: [UUID: Task<Void, Never>] = [:]
    }
    private let state = OSAllocatedUnfairLock(initialState: State())

    func start(_ config: BridgeConfiguration) async throws {
        let probe = Channel(config)
        defer { probe.cancel() }
        _ = try await probe.open(BridgeRequest(.probe))
        try Task.checkCancellation()
        state.withLock { $0.config = config }
    }

    func accept(_ transfer: FlowTransfer, dns: Bool) {
        let id = UUID()
        let accepted = state.withLock { current -> Bool in
            guard let config = current.config else { return false }
            current.active[id] = Task {
                await transfer.run(config, dns: dns)
                state.withLock { $0.active[id] = nil }
            }
            return true
        }
        if !accepted { transfer.abort() }
    }

    func stop() async {
        let snapshot = state.withLock { current in
            let snapshot = current
            current = State()
            return snapshot
        }
        for task in snapshot.active.values { task.cancel() }
        for task in snapshot.active.values { await task.value }
    }
}
