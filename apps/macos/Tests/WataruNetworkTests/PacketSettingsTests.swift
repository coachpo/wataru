import Foundation
import NetworkExtension
import Testing
@testable import WataruNetwork

@Test func splitRoutesAndTunnelDNS() throws {
    let reply = try JSONDecoder().decode(BridgeReply.self, from: Data("""
    {"ok":true,"mtu":1380,"includedRoutes":["0.0.0.0/0","::/0"],
     "excludedRoutes":["192.168.0.0/16","fd00::/8","203.0.113.1/32","2001:db8::1/128"],
     "dnsServers":["192.0.2.1","2001:db8::2"]}
    """.utf8))
    let network = try PacketSettings(reply).network
    #expect(network.mtu == 1380)
    #expect(network.ipv4Settings?.addresses == ["10.77.0.2"])
    #expect(network.ipv6Settings?.addresses == ["fd77:7761:7461:7275::2"])
    #expect(network.ipv4Settings?.includedRoutes?.first?.destinationSubnetMask == "0.0.0.0")
    #expect(network.ipv6Settings?.includedRoutes?.first?.destinationNetworkPrefixLength == 0)
    #expect(network.ipv4Settings?.excludedRoutes?.map(\.destinationSubnetMask) == ["255.255.0.0", "255.255.255.255"])
    #expect(network.ipv6Settings?.excludedRoutes?.map(\.destinationNetworkPrefixLength) == [8, 128])
    #expect(network.dnsSettings?.servers == ["192.0.2.1", "2001:db8::2"])
    #expect(network.dnsSettings?.matchDomains == [""])
}

@Test func dnsProxyLeavesResolverSelectionWithTheSystem() throws {
    let reply = BridgeReply(ok: true, code: nil, direct: nil, answer: nil,
                            mtu: 1280, includedRoutes: ["0.0.0.0/0", "::/0"],
                            excludedRoutes: ["192.0.2.1/32", "2001:db8::2/128"], dnsServers: [])
    let network = try PacketSettings(reply).network
    #expect(network.dnsSettings == nil)
    #expect(network.ipv4Settings?.excludedRoutes?.first?.destinationAddress == "192.0.2.1")
    #expect(network.ipv6Settings?.excludedRoutes?.first?.destinationAddress == "2001:db8::2")
    #expect(throws: BridgeFailure.endpoint) {
        try Channel(resolver: .init(host: "recursive.test", port: 53), tcp: false)
    }
}

@Test func malformedSettingsAreNotInstalled() throws {
    func settings(_ mtu: Int, _ cidr: String) throws -> PacketSettings {
        try PacketSettings(BridgeReply(ok: true, code: nil, direct: nil, answer: nil,
                                       mtu: mtu, includedRoutes: ["::/0"], excludedRoutes: [cidr], dnsServers: []))
    }
    #expect(throws: BridgeFailure.settings) { try settings(1279, "10.0.0.0/8") }
    #expect(throws: BridgeFailure.settings) { try settings(9001, "10.0.0.0/8") }
    #expect(throws: BridgeFailure.settings) { try settings(1380, "203.0.113.1/33") }
    #expect(throws: BridgeFailure.settings) { try settings(1380, "::/129") }
    #expect(throws: BridgeFailure.settings) { try settings(1380, "example.test/24") }
}

@Test func fragmentsAreNotTransportParsed() throws {
    var ip4 = Data([0x45, 0, 0, 28, 1, 2, 0x20, 1, 60, 17])
    ip4.append(Data(repeating: 0, count: 18))
    var ip6 = Data([0x60, 0, 0, 0, 0, 8, 44, 60])
    ip6.append(Data(repeating: 0, count: 40))
    #expect(try IPDatagram.family(ip4, mtu: 1280) == AF_INET)
    #expect(try IPDatagram.family(ip6, mtu: 1280) == AF_INET6)
    #expect(throws: BridgeFailure.packet) { try IPDatagram.family(ip4, mtu: 27) }
    ip6.removeLast()
    #expect(throws: BridgeFailure.packet) { try IPDatagram.family(ip6, mtu: 1280) }
    ip4[0] = 0x4f
    #expect(throws: BridgeFailure.packet) { try IPDatagram.family(ip4, mtu: 1280) }
}
