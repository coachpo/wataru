import Foundation
import Testing
@testable import TwinFerryNetwork

/// 使用内核真实的扩展桥、策略、TCP 和 UDP 入口。这里只验证 SDK 之前的
/// 双向契约，不创建虚拟接口、设置 DNS 或启动扩展。
@Test(.enabled(if: nativeBridgeTesting), .timeLimit(.minutes(1)))
func extensionClientTalksToNodeCore() async throws {
    try await NodeFixture.run(scripted: false) { fixture in
        let config = fixture.config
        func request(_ hello: BridgeRequest, using session: BridgeConfiguration? = nil) async throws -> BridgeReply {
            let channel = Channel(session ?? config)
            defer { channel.cancel() }
            return try await channel.open(hello)
        }

        #expect(try await request(BridgeRequest(.probe)).ok)
        var stale = config.token
        stale[0] ^= 1
        let wrong = try BridgeConfiguration(["bridgePort": Int(config.port), "token": stale.base64EncodedString(),
                                             "certificate": config.certificate.base64EncodedString()])
        await #expect(throws: BridgeFailure.identity) {
            try await request(BridgeRequest(.probe), using: wrong)
        }
        for key in ["wrongCertificate", "missingALPN", "badAck", "eofAck", "joinedAck"] {
            let other = try BridgeConfiguration(["bridgePort": Int(try #require(fixture.ports[key])),
                                                 "token": config.token.base64EncodedString(),
                                                 "certificate": config.certificate.base64EncodedString()])
            await #expect(throws: BridgeFailure.identity) {
                try await request(BridgeRequest(.tcp, destination: .init(host: "127.0.0.1", port: 1),
                                                domain: "not-sent.test", app: "org.example.private"), using: other)
            }
        }
        await #expect(throws: BridgeFailure.rejected("ERR_CAPTURE_MODE")) {
            try await request(BridgeRequest(.ip))
        }

        let resolver = Destination(host: "127.0.0.1", port: 53)
        let query = Data([37, 13, 1, 0, 0, 1, 0, 0, 0, 0, 0, 0, 1, 97, 0, 0, 1, 0, 1])
        let local = try await request(BridgeRequest(.dns, destination: resolver, transport: "udp", query: query))
        #expect(local.direct == true && local.answer == nil)
        await #expect(throws: BridgeFailure.rejected("ERR_ROUTE_UNAVAILABLE")) {
            try await request(BridgeRequest(.dns, destination: resolver, app: "org.example.proxy",
                                            transport: "udp", query: query))
        }

        // TUN 使用独立 DNS 代理时，出口断开不能阻断引导查询，也不能让同名业务请求改走直连。
        let tun = try #require(fixture.dnsTunnel)
        let bootstrap = Data([37, 15, 1, 0, 0, 1, 0, 0, 0, 0, 0, 0, 9]) +
            Data("bootstrap".utf8) + Data([4]) + Data("test".utf8) + Data([0, 0, 28, 0, 1])
        for source in [nil, "com.apple.mDNSResponder"] {
            let hello = BridgeRequest(.dns, destination: resolver, app: source, transport: "udp", query: bootstrap)
            #expect(try await request(hello, using: tun).direct == true)
        }
        await #expect(throws: BridgeFailure.rejected("ERR_ROUTE_UNAVAILABLE")) {
            try await request(BridgeRequest(.dns, destination: resolver, app: "org.example.client",
                                            transport: "udp", query: bootstrap), using: tun)
        }
        await #expect(throws: BridgeFailure.rejected("ERR_ROUTE_UNAVAILABLE")) {
            try await request(BridgeRequest(.dns, destination: resolver, transport: "udp", query: query), using: tun)
        }

        let tcp = Channel(config)
        defer { tcp.cancel() }
        let server = Destination(host: "127.0.0.1", port: try #require(fixture.ports["tcp"]))
        _ = try await tcp.open(BridgeRequest(.tcp, destination: server, app: "org.example.client"))
        let payload = Data(repeating: 0x7f, count: 130000)
        try await tcp.sendStream(payload)
        try await tcp.sendStream(nil)
        var received = Data()
        while let chunk = try await tcp.readStream() { received.append(chunk) }
        try await tcp.waitForClose()
        #expect(received == Data("welcome:".utf8) + payload)

        let udp = Channel(config)
        defer { udp.cancel() }
        let peer = Destination(host: "127.0.0.1", port: try #require(fixture.ports["udp"]))
        _ = try await udp.open(BridgeRequest(.udp, destination: peer, app: "org.example.client"))
        for data in [Data(), Data([1]), Data(repeating: 0x80, count: 1280)] {
            try await udp.send(WireBuffer.frame(data))
            #expect(try await udp.readFrame() == data)
        }
    }
}
