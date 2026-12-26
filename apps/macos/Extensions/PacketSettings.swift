import Foundation
import Network
import NetworkExtension

/// Only CIDR decisions made before capture belong here. Once delivered by
/// packetFlow, a packet has one destination: the remote IP tunnel.
struct PacketSettings {
    let network: NEPacketTunnelNetworkSettings
    let mtu: Int

    init(_ response: BridgeReply) throws {
        guard let mtu = response.mtu, (1280...9000).contains(mtu),
              let included = response.includedRoutes, let excluded = response.excludedRoutes,
              let servers = response.dnsServers,
              servers.allSatisfy({ IPv4Address($0) != nil || IPv6Address($0) != nil }) else {
            throw BridgeFailure.settings
        }
        let routes = try Routes(included)
        let outside = try Routes(excluded)
        let ipv4 = NEIPv4Settings(addresses: ["10.77.0.2"], subnetMasks: ["255.255.255.252"])
        let ipv6 = NEIPv6Settings(addresses: ["fd77:7761:7461:7275::2"], networkPrefixLengths: [126])
        ipv4.includedRoutes = routes.v4
        ipv4.excludedRoutes = outside.v4
        ipv6.includedRoutes = routes.v6
        ipv6.excludedRoutes = outside.v6

        self.mtu = mtu
        network = NEPacketTunnelNetworkSettings(tunnelRemoteAddress: "10.77.0.1")
        network.ipv4Settings = ipv4
        network.ipv6Settings = ipv6
        network.mtu = NSNumber(value: mtu)
        if !servers.isEmpty {
            let dns = NEDNSSettings(servers: servers)
            dns.matchDomains = [""]
            network.dnsSettings = dns
        }
    }

    private struct Routes {
        var v4: [NEIPv4Route] = []
        var v6: [NEIPv6Route] = []

        init(_ routes: [String]) throws {
            for value in routes {
                let pair = value.split(separator: "/", omittingEmptySubsequences: false)
                guard pair.count == 2, let prefix = Int(pair[1]) else { throw BridgeFailure.settings }
                let address = String(pair[0])
                if IPv4Address(address) != nil, (0...32).contains(prefix) {
                    let bits = UInt32.max << (32 - prefix)
                    let mask = [24, 16, 8, 0].map { String((bits >> $0) & 255) }.joined(separator: ".")
                    v4.append(NEIPv4Route(destinationAddress: address, subnetMask: mask))
                } else if IPv6Address(address) != nil, (0...128).contains(prefix) {
                    v6.append(NEIPv6Route(destinationAddress: address, networkPrefixLength: NSNumber(value: prefix)))
                } else {
                    throw BridgeFailure.settings
                }
            }
        }
    }
}

enum IPDatagram {
    /// Validate the outer datagram only. Fragment headers, transport protocols
    /// and reassembly belong to the network stacks at either end.
    static func family(_ packet: Data, mtu: Int) throws -> Int32 {
        guard packet.count <= mtu, packet.count >= 20, let first = packet.first else { throw BridgeFailure.packet }
        let base = packet.startIndex
        switch first >> 4 {
        case 4:
            let header = Int(first & 15) * 4
            let total = Int(packet[base + 2]) << 8 | Int(packet[base + 3])
            guard header >= 20, header <= total, total == packet.count else { throw BridgeFailure.packet }
            return AF_INET
        case 6:
            let payload = Int(packet[base + 4]) << 8 | Int(packet[base + 5])
            guard packet.count == 40 + payload else { throw BridgeFailure.packet }
            return AF_INET6
        default: throw BridgeFailure.packet
        }
    }
}
