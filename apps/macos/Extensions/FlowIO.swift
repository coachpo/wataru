import Foundation
import Network
import NetworkExtension

// The SDK's NWHostEndpoint.h exposes the macOS 14 wrappers to Swift 6
// with a "__" prefix. macOS 15+ uses Network.framework endpoints.
extension Destination {
    init(_ endpoint: Network.NWEndpoint) throws {
        guard case let .hostPort(host, port) = endpoint, port.rawValue > 0 else {
            throw BridgeFailure.endpoint
        }
        switch host {
        case .ipv4(let address): self.init(host: try Self.numeric(address, family: AF_INET), port: port.rawValue)
        case .ipv6(let address): self.init(host: try Self.numeric(address, family: AF_INET6), port: port.rawValue)
        case .name(let name, _): self.init(host: name, port: port.rawValue)
        @unknown default: throw BridgeFailure.endpoint
        }
    }

    private static func numeric(_ address: some IPAddress, family: Int32) throws -> String {
        var buffer = [CChar](repeating: 0, count: Int(INET6_ADDRSTRLEN))
        let host = buffer.withUnsafeMutableBufferPointer { output in
            address.rawValue.withUnsafeBytes { bytes in
                inet_ntop(family, bytes.baseAddress, output.baseAddress, socklen_t(output.count)).map(String.init(cString:))
            }
        }
        guard let host else { throw BridgeFailure.endpoint }
        if family == AF_INET6, address.isLinkLocal, let interface = address.interface {
            return host + "%" + interface.name
        }
        return host
    }

    @available(macOS, obsoleted: 15.0)
    init(_ endpoint: __NWEndpoint) throws {
        guard let host = endpoint as? __NWHostEndpoint, let port = UInt16(host.port), port > 0 else {
            throw BridgeFailure.endpoint
        }
        self.init(host: host.hostname, port: port)
    }
}

extension NEAppProxyFlow {
    func accept() async throws {
        if #available(macOS 15.0, *) { try await open(withLocalFlowEndpoint: nil) }
        else { try await __open(withLocalEndpoint: nil) }
    }
}

extension NEAppProxyTCPFlow {
    func destination() throws -> Destination {
        if #available(macOS 15.0, *) { return try Destination(remoteFlowEndpoint) }
        else { return try Destination(__remoteEndpoint) }
    }

    func receiveData() async throws -> Data? {
        try await withCheckedThrowingContinuation { continuation in
            readData { bytes, error in
                if let error { continuation.resume(throwing: error) }
                else { continuation.resume(returning: bytes) }
            }
        }
    }
}

extension NEAppProxyUDPFlow {
    func receive() async throws -> [(Data, Destination)] {
        if #available(macOS 15.0, *) {
            let (packets, error) = await readDatagrams()
            if let error { throw error }
            return try (packets ?? []).map { ($0.0, try Destination($0.1)) }
        } else {
            return try await withCheckedThrowingContinuation { continuation in
                __readDatagrams { data, endpoints, error in
                    if let error { continuation.resume(throwing: error); return }
                    do {
                        let packets = try zip(data ?? [], endpoints ?? []).map { ($0, try Destination($1)) }
                        continuation.resume(returning: packets)
                    } catch { continuation.resume(throwing: error) }
                }
            }
        }
    }

    func deliver(_ data: Data, from source: Destination) async throws {
        if #available(macOS 15.0, *) {
            let endpoint = Network.NWEndpoint.hostPort(host: .init(source.host), port: .init(rawValue: source.port)!)
            try await writeDatagrams([(data, endpoint)])
        } else {
            let endpoint = __NWHostEndpoint(hostname: source.host, port: String(source.port))
            try await __writeDatagrams([data], sentBy: [endpoint])
        }
    }
}

extension NENetworkRule {
    static var outbound: NENetworkRule {
        if #available(macOS 15.0, *) {
            return NENetworkRule(remoteNetworkEndpoint: nil, remotePrefix: 0, localNetworkEndpoint: nil,
                                 localPrefix: 0, protocol: .any, direction: .outbound)
        } else {
            return NENetworkRule(__remoteNetwork: nil, remotePrefix: 0, localNetwork: nil,
                                 localPrefix: 0, protocol: .any, direction: .outbound)
        }
    }
}
