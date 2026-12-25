import Foundation
import Network
import NetworkExtension
import Testing
import os
@testable import TwinFerryNetwork

@Test func registeredClassesMatchEmbeddedProviders() throws {
    let package = URL(filePath: #filePath).deletingLastPathComponent().deletingLastPathComponent().deletingLastPathComponent()
    let bytes = try Data(contentsOf: package.appending(path: "Extensions/Info.plist"))
    let plist = try #require(PropertyListSerialization.propertyList(from: bytes, format: nil) as? [String: Any])
    let extensionInfo = try #require(plist["NetworkExtension"] as? [String: Any])
    let classes = try #require(extensionInfo["NEProviderClasses"] as? [String: String])
    let expected: [String: NEProvider.Type] = ["packet-tunnel": PacketTunnelProvider.self,
                                              "app-proxy": TransparentProxyProvider.self,
                                              "dns-proxy": DNSProxyProvider.self]
    for (name, type) in expected {
        let value = try #require(classes["com.apple.networkextension." + name])
        #expect(NSClassFromString(value) === type)
    }
}

@Test func transparentRulesAndSourceMetadata() throws {
    let rule = NENetworkRule.outbound
    #expect(rule.matchProtocol == .any)
    #expect(rule.matchDirection == .outbound)
    #expect(ComponentIdentity.contains("local.twinferry.app.uu-client"))
    #expect(ComponentIdentity.contains("local.twinferry.loopback.cloudflared"))
    #expect(!ComponentIdentity.contains("local.twinferry.app.uu-client.other"))
    // 升级应用后，以前的后台可能仍在运行，它的内核使用旧标识。
    for core in ["app.twinferry-core", "loopback.twinferry-core", "app.node", "loopback.node"] {
        #expect(ComponentIdentity.contains("local.twinferry." + core))
    }
    #expect(!ComponentIdentity.contains(""))
    for host in ["2001:db8::11", "203.0.113.1", "example.test"] {
        let destination = try Destination(Network.NWEndpoint.hostPort(host: .init(host), port: 443))
        #expect(destination == Destination(host: host, port: 443))
    }
    #expect(throws: BridgeFailure.endpoint) { try Destination(Network.NWEndpoint.unix(path: "/tmp/example")) }
}

@Test(.timeLimit(.minutes(1)))
func stopCancelsInFlightStartupBeforeReturning() async throws {
    let coordinator = ProviderStartup()
    let (begin, signal) = AsyncStream<Void>.makeStream()
    let (gate, release) = AsyncStream<Void>.makeStream()
    defer { release.finish() }
    let replies = OSAllocatedUnfairLock(initialState: [Bool]())
    let parameters = try CoreFixture.sampleParameters()
    _ = try BridgeConfiguration(parameters)
    coordinator.run(parameters, reply: { error in
        replies.withLock { $0.append(error is CancellationError) }
    }) { _ in
        signal.yield()
        signal.finish()
        for await _ in gate {}
    }
    for await _ in begin {}
    await coordinator.stop()
    #expect(replies.withLock { $0 } == [true])
}
