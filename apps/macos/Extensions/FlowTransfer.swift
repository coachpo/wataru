import Foundation
import NetworkExtension
import os

enum ComponentIdentity {
    static func contains(_ identifier: String) -> Bool {
        for base in ["local.twinferry.app", "local.twinferry.loopback"] {
            // 升级应用不会停止仍在运行的 1.0.0 后台，它的内核签名为 .node。
            for suffix in ["", ".network", ".twinferry-core", ".node", ".uu-client", ".cloudflared"] {
                if identifier == base + suffix { return true }
            }
        }
        return false
    }
}

// NEAppProxyFlow is thread-safe. Each flow has one pending read, and a
// separate writer can finish even after the app has closed its upload.
final class FlowTransfer: @unchecked Sendable {
    private struct Direction: OptionSet {
        let rawValue: UInt8
        static let read = Direction(rawValue: 1)
        static let write = Direction(rawValue: 2)
    }

    private let flow: NEAppProxyFlow
    private let closed = OSAllocatedUnfairLock(initialState: Direction())
    let app: String?
    let component: Bool

    init(_ flow: NEAppProxyFlow) {
        self.flow = flow
        let signingID = flow.metaData.sourceAppSigningIdentifier
        app = signingID.isEmpty ? nil : signingID
        component = ComponentIdentity.contains(signingID)
    }

    private func close(_ directions: Direction, error: Error? = nil) {
        let remaining = closed.withLock { done in
            let remaining = directions.subtracting(done)
            done.formUnion(directions)
            return remaining
        }
        if remaining.contains(.read) { flow.closeReadWithError(error) }
        if remaining.contains(.write) { flow.closeWriteWithError(error) }
    }

    func abort() {
        close([.read, .write], error: NEAppProxyFlowError(.aborted))
    }

    func run(_ config: BridgeConfiguration, dns: Bool) async {
        await withTaskCancellationHandler {
            do {
                try Task.checkCancellation()
                if dns {
                    try await DNSExchange(config: config, app: app, component: component).run(flow)
                } else if let tcp = flow as? NEAppProxyTCPFlow {
                    try await stream(config, tcp)
                } else if let udp = flow as? NEAppProxyUDPFlow {
                    try await datagrams(config, udp)
                } else { throw BridgeFailure.endpoint }
                close([.read, .write])
            } catch { abort() }
        } onCancel: { abort() }
    }

    private func stream(_ config: BridgeConfiguration, _ tcp: NEAppProxyTCPFlow) async throws {
        let request = try BridgeRequest(.tcp, destination: tcp.destination(), domain: flow.remoteHostname, app: app)
        let channel = Channel(config)
        defer { channel.cancel() }
        _ = try await channel.open(request)
        try await tcp.accept()
        try await withThrowingTaskGroup(of: Void.self) { group in
            group.addTask { try await self.upload(channel) }
            group.addTask { try await self.download(channel) }
            do {
                while try await group.next() != nil {}
            } catch {
                abort()
                group.cancelAll()
                throw error
            }
        }
    }

    private func upload(_ channel: Channel) async throws {
        guard let tcp = flow as? NEAppProxyTCPFlow else { throw BridgeFailure.endpoint }
        while let data = try await tcp.receiveData(), !data.isEmpty {
            try await channel.sendStream(data)
        }
        close(.read)
        try await channel.sendStream(nil)
    }

    private func download(_ channel: Channel) async throws {
        guard let tcp = flow as? NEAppProxyTCPFlow else { throw BridgeFailure.endpoint }
        while let data = try await channel.readStream() { try await tcp.write(data) }
        close(.write)
        try await channel.waitForClose()
    }

    private func datagrams(_ config: BridgeConfiguration, _ udp: NEAppProxyUDPFlow) async throws {
        let paths = DatagramPaths()
        try await udp.accept()
        do {
            var first: Destination?
            while !Task.isCancelled {
                let packets = try await udp.receive()
                if packets.isEmpty { break }
                for (bytes, target) in packets {
                    if first == nil { first = target }
                    let request = BridgeRequest(.udp, destination: target,
                                                domain: target == first ? flow.remoteHostname : nil, app: app)
                    try await paths.send(bytes, to: target, config: config, request: request, transfer: self)
                }
            }
        } catch {
            await paths.stop()
            throw error
        }
        await paths.stop()
    }

    fileprivate func deliver(_ bytes: Data, from source: Destination) async throws {
        guard let udp = flow as? NEAppProxyUDPFlow else { throw BridgeFailure.endpoint }
        try await udp.deliver(bytes, from: source)
    }
}

/// A single unconnected UDP socket can address multiple peers. Every return
/// datagram retains its own peer, not the initial destination of the flow.
private actor DatagramPaths {
    private var paths: [Destination: (Channel, Task<Void, Never>)] = [:]

    func send(_ bytes: Data, to target: Destination, config: BridgeConfiguration,
              request: BridgeRequest, transfer: FlowTransfer) async throws {
        let channel: Channel
        if let (existing, _) = paths[target] {
            channel = existing
        } else {
            channel = Channel(config)
            do { _ = try await channel.open(request) }
            catch {
                channel.cancel()
                throw error
            }
            let reader = Task {
                do {
                    while !Task.isCancelled {
                        let reply = try await channel.readFrame()
                        try await transfer.deliver(reply, from: target)
                    }
                } catch {
                    // Idle expiration only retires this peer. The next new
                    // datagram starts a fresh association, without replay.
                }
                channel.cancel()
                if paths[target]?.0 === channel { paths[target] = nil }
            }
            paths[target] = (channel, reader)
        }
        try await channel.send(WireBuffer.frame(bytes))
    }

    func stop() async {
        let old = paths
        paths.removeAll()
        for (channel, reader) in old.values {
            reader.cancel()
            channel.cancel()
        }
        for (_, reader) in old.values { await reader.value }
    }
}
