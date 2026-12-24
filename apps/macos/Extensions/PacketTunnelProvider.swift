import Foundation
import NetworkExtension

// NETunnelProvider is thread-safe. All mutable transport state lives in
// PacketSession; Network Extension retains the provider until stop completes.
final class PacketTunnelProvider: NEPacketTunnelProvider, @unchecked Sendable {
    private let startup = ProviderStartup()
    private let session = PacketSession()

    override func startTunnel(options: [String: NSObject]? = nil, completionHandler: @escaping (Error?) -> Void) {
        let transport = protocolConfiguration as? NETunnelProviderProtocol
        startup.run(transport?.providerConfiguration, reply: completionHandler) { [self] config in
            try await session.start(config, provider: self)
        }
    }

    override func stopTunnel(with reason: NEProviderStopReason) async {
        await startup.stop()
        await session.stop()
        await clearSettings()
    }

    override func wake() {
        Task { await session.refresh() }
    }
}

private actor PacketSession {
    private weak var provider: PacketTunnelProvider?
    private var connection: Channel?
    private var updates: Channel?
    private var watcher: Task<Void, Never>?
    private var forwarding: Task<Void, Never>?
    private var mtu: Int?
    private var reading = false

    func start(_ config: BridgeConfiguration, provider: PacketTunnelProvider) async throws {
        self.provider = provider
        do {
            try await establish(config)
            forwarding = Task { await supervise(config) }
        } catch {
            self.provider = nil
            throw error
        }
    }

    func stop() async {
        provider = nil
        forwarding?.cancel()
        await disconnect()
        await forwarding?.value
        forwarding = nil
    }

    func refresh() {
        // A sleeping transport may look writable long after the route has gone.
        // Closing the old channel wakes the sole recovery loop.
        mtu = nil
        connection?.cancel()
        updates?.cancel()
    }

    private func disconnect() async {
        mtu = nil
        connection?.cancel()
        connection = nil
        let task = watcher
        watcher = nil
        task?.cancel()
        updates?.cancel()
        updates = nil
        // Do not let a previous generation's settings complete after the
        // replacement network has already been applied.
        await task?.value
    }

    private func establish(_ config: BridgeConfiguration) async throws {
        guard let provider else { throw CancellationError() }
        let channel = Channel(config)
        connection = channel
        do {
            let reply = try await channel.open(BridgeRequest(.ip))
            guard connection === channel else { throw CancellationError() }
            let settings = try PacketSettings(reply)
            let events = Channel(config)
            updates = events
            _ = try await events.open(BridgeRequest(.routes))
            try Task.checkCancellation()
            try await provider.setTunnelNetworkSettings(settings.network)
            guard connection === channel else { throw CancellationError() }
            mtu = settings.mtu
            provider.reasserting = false
            watcher = Task {
                do {
                    try await events.watchRoutes(after: reply) { snapshot in
                        let updated = try PacketSettings(snapshot)
                        try Task.checkCancellation()
                        try await provider.setTunnelNetworkSettings(updated.network)
                    }
                } catch {
                    // Continuing with stale exclusions could route our own
                    // transport back into the tunnel.
                    if self.connection === channel, mtu != nil {
                        ProviderDiagnostics.failure("更新隧道路由", error)
                        refresh()
                    }
                }
            }
            requestPackets()
        } catch {
            if connection === channel { await disconnect() }
            throw error
        }
    }

    private func supervise(_ config: BridgeConfiguration) async {
        var delay = 1
        while !Task.isCancelled, provider != nil {
            do {
                if let connection {
                    guard let mtu else { throw BridgeFailure.closed }
                    let frames = try await connection.readBatch()
                    guard self.connection === connection, let provider else { return }
                    guard self.mtu != nil else { throw BridgeFailure.closed }
                    let families = try frames.map { NSNumber(value: try IPDatagram.family($0, mtu: mtu)) }
                    guard provider.packetFlow.writePackets(frames, withProtocols: families) else {
                        throw BridgeFailure.packet
                    }
                    delay = 1
                } else {
                    try await establish(config)
                }
            } catch {
                await disconnect()
                guard !Task.isCancelled, provider != nil else { return }
                ProviderDiagnostics.failure("恢复 IP 隧道", error)
                // Retain the routes while reconnecting. Never re-send a batch
                // whose delivery to the previous tunnel is uncertain.
                provider?.reasserting = true
                do { try await Task.sleep(for: .seconds(delay)) } catch { return }
                delay = min(delay * 2, 30)
            }
        }
    }

    private func requestPackets() {
        guard !reading, mtu != nil, let provider else { return }
        reading = true
        provider.packetFlow.readPackets { [weak self] packets, protocols in
            let families = protocols.map(\.int32Value)
            Task { await self?.upload(packets, families: families) }
        }
    }

    private func upload(_ packets: [Data], families: [Int32]) async {
        defer {
            reading = false
            requestPackets()
        }
        guard let connection, let mtu else { return }
        do {
            guard packets.count == families.count else { throw BridgeFailure.packet }
            var batch = Data()
            for (packet, family) in zip(packets, families) {
                guard try IPDatagram.family(packet, mtu: mtu) == family else { throw BridgeFailure.packet }
                batch.append(try WireBuffer.frame(packet))
            }
            if !batch.isEmpty { try await connection.send(batch) }
        } catch {
            if self.connection === connection {
                self.mtu = nil
                connection.cancel()
            }
        }
    }
}
