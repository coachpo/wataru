import Darwin
import Foundation
import Testing
import os
@testable import TwinFerryNetwork

// 只在隔离源码副本中连接当前测试自己创建的回环监听。不启动系统扩展。
@Suite(.enabled(if: nativeBridgeTesting),
       .timeLimit(.minutes(1)))
struct ChannelTests {
    @Test func streamPreservesBothEndsOfAHalfClose() async throws {
        try await CoreFixture.run(scripted: true) { server in
            let config = server.config
            async let served: Void = server.serve { peer in
                let request = try peer.request()
                #expect(request["app"] as? String == "org.example.client")
                #expect(request["domain"] as? String == "mail.example.test")
                #expect(request["host"] as? String == "2001:db8::33")
                #expect(request["port"] as? Int == 25)
                #expect(request["kind"] as? String == "tcp")
                #expect(request["token"] == nil)
                #expect(request["certificate"] == nil)
                try peer.write(Data("{\"ok\":true}\n".utf8) + Data([0, 0, 8]) + Data("220 hi\r\n".utf8))
                let bytes = try peer.read(12)
                #expect(bytes == Data([0, 0, 6]) + Data("QUIT\r\n".utf8) + Data([1, 0, 0]))
                try peer.write(Data([0, 0, 9]) + Data("221 bye\r\n".utf8) + Data([1, 0, 0]))
            }
            let channel = Channel(config)
            defer { channel.cancel() }
            let target = Destination(host: "2001:db8::33", port: 25)
            _ = try await channel.open(BridgeRequest(.tcp, destination: target,
                                                    domain: "mail.example.test", app: "org.example.client"))
            #expect(try await channel.readStream() == Data("220 hi\r\n".utf8))
            try await channel.sendStream(Data("QUIT\r\n".utf8))
            try await channel.sendStream(nil)
            var goodbye = Data()
            while let more = try await channel.readStream() { goodbye.append(more) }
            try await channel.waitForClose()
            #expect(goodbye == Data("221 bye\r\n".utf8))
            try await served
        }
    }

    @Test func targetCanFinishFirstAndStillReceiveAllUploads() async throws {
        try await CoreFixture.run(scripted: true) { server in
            async let served: Void = server.serve { peer in
                _ = try peer.request()
                try peer.write(Data("{\"ok\":true}\n".utf8) + Data([0, 0, 1, 41, 1, 0, 0]))
                #expect(try peer.read(7) == Data([0, 0, 1, 42, 1, 0, 0]))
            }
            let channel = Channel(server.config)
            defer { channel.cancel() }
            _ = try await channel.open(BridgeRequest(.tcp, destination: .init(host: "192.0.2.1", port: 25)))
            #expect(try await channel.readStream() == Data([41]))
            #expect(try await channel.readStream() == nil)
            try await channel.sendStream(Data([42]))
            try await channel.sendStream(nil)
            try await channel.waitForClose()
            await #expect(throws: BridgeFailure.framing) { try await channel.sendStream(Data([43])) }
            try await served
        }
    }

    @Test(arguments: [true, false])
    func tlsCloseBeforeBothEndsIsTruncation(peerEnded: Bool) async throws {
        try await CoreFixture.run(scripted: true) { server in
            async let served: Void = server.serve { peer in
                _ = try peer.request()
                let tail = peerEnded ? Data([1, 0, 0]) : Data([0, 0, 2, 55])
                try peer.write(Data("{\"ok\":true}\n".utf8) + tail)
            }
            let channel = Channel(server.config)
            defer { channel.cancel() }
            _ = try await channel.open(BridgeRequest(.tcp, destination: .init(host: "192.0.2.1", port: 25)))
            if peerEnded {
                #expect(try await channel.readStream() == nil)
                await #expect(throws: BridgeFailure.framing) { try await channel.waitForClose() }
            } else {
                await #expect(throws: BridgeFailure.framing) { try await channel.readStream() }
            }
            try await served
        }
    }

    @Test func truncatedDatagramNeverLooksLikeACompleteOne() async throws {
        try await CoreFixture.run(scripted: true) { server in
            let config = server.config
            async let served: Void = server.serve { peer in
                let request = try peer.request()
                #expect(request["kind"] as? String == "udp")
                try peer.write(Data("{\"ok\":true}\n".utf8) + Data([0, 0, 0, 2, 1, 2, 0, 4, 3]))
            }
            let channel = Channel(config)
            defer { channel.cancel() }
            _ = try await channel.open(BridgeRequest(.udp, destination: .init(host: "192.0.2.1", port: 443)))
            #expect(try await channel.readFrame() == Data())
            #expect(try await channel.readFrame() == Data([1, 2]))
            await #expect(throws: BridgeFailure.framing) { try await channel.readFrame() }
            try await served
        }
    }

    @Test func cancellingHandshakeReleasesTheBridge() async throws {
        try await CoreFixture.run(scripted: true) { server in
            let config = server.config
            let (greeting, accepted) = AsyncStream<Void>.makeStream()
            async let served: Void = server.serve { peer in
                defer { accepted.finish() }
                _ = try peer.request()
                accepted.yield()
                #expect(try peer.read(1).isEmpty)
            }
            let channel = Channel(config)
            defer { channel.cancel() }
            let opening = Task { try await channel.open(BridgeRequest(.probe)) }
            for await _ in greeting { break }
            opening.cancel()
            if case .success = await opening.result { Issue.record("取消握手不能报告成功") }
            try await served
        }
    }

    @Test func packetBurstMayShareAReadWithTheRouteTable() async throws {
        try await CoreFixture.run(scripted: true) { server in
            let config = server.config
            let packets = [Data([0x45, 0, 4, 255]) + Data(repeating: 0, count: 1275),
                           Data([0x60, 0, 0, 0, 4, 236]) + Data(repeating: 0, count: 1294)]
            async let served: Void = server.serve { peer in
                let request = try peer.request()
                #expect(request["kind"] as? String == "ip")
                var reply = Data("{\"ok\":true,\"mtu\":1300,\"includedRoutes\":[\"0.0.0.0/0\",\"::/0\"],".utf8)
                reply += Data("\"excludedRoutes\":[],\"dnsServers\":[]}\n".utf8)
                for packet in packets { reply.append(try WireBuffer.frame(packet)) }
                try peer.write(reply)
            }
            let channel = Channel(config)
            defer { channel.cancel() }
            let reply = try await channel.open(BridgeRequest(.ip))
            #expect(try PacketSettings(reply).mtu == 1300)
            var result: [Data] = []
            while result.count < packets.count { result += try await channel.readBatch() }
            #expect(result == packets)
            #expect(try result.map { try IPDatagram.family($0, mtu: 1300) } == [AF_INET, AF_INET6])
            try await served
        }
    }

    @Test(arguments: [true, false])
    func routeFeedReplacesTheWholeTableThenReportsFailure(changeMTU: Bool) async throws {
        try await CoreFixture.run(scripted: true) { server in
            let config = server.config
            let initial = #"{"ok":true,"mtu":1280,"includedRoutes":["::/0"],"excludedRoutes":[],"dnsServers":[]}"#
            let changed = #"{"ok":true,"mtu":1280,"includedRoutes":["0.0.0.0/0"],"excludedRoutes":["203.0.113.1/32"],"dnsServers":["192.0.2.1"]}"#
            async let served: Void = server.serve { peer in
                let request = try peer.request()
                #expect(request["kind"] as? String == "routes")
                var message = "{\"ok\":true}\n\(initial)\n\(changed)\n\(changed)\n"
                if changeMTU { message += changed.replacingOccurrences(of: "1280", with: "1500") + "\n" }
                try peer.write(Data(message.utf8))
            }
            let channel = Channel(config)
            defer { channel.cancel() }
            _ = try await channel.open(BridgeRequest(.routes))
            let applied = OSAllocatedUnfairLock(initialState: [BridgeReply]())
            let start = try JSONDecoder().decode(BridgeReply.self, from: Data(initial.utf8))
            await #expect(throws: changeMTU ? BridgeFailure.settings : .closed) {
                try await channel.watchRoutes(after: start) { update in
                    _ = try PacketSettings(update)
                    applied.withLock { $0.append(update) }
                }
            }
            try await served
            let expected = try JSONDecoder().decode(BridgeReply.self, from: Data(changed.utf8))
            #expect(applied.withLock { $0 } == [expected])
        }
    }

    private let query = Data([13, 37, 1, 0, 0, 1, 0, 0, 0, 0, 0, 0, 1, 97, 0, 0, 28, 0, 1])
    private var answer: Data {
        var response = query
        response[2] = 0x81
        response[3] = 0x83
        return response
    }

    @Test(arguments: [true, false])
    func dnsProxyNeverTriesOriginalResolverOnSuccessOrFailure(success: Bool) async throws {
        let resolver = try LocalPeer()
        try await CoreFixture.run(scripted: true) { bridge in
            let exchange = DNSExchange(config: bridge.config, app: "org.example.client", component: false)
            let query = query
            let answer = answer
            async let served: Void = bridge.serve { peer in
                let request = try peer.request()
                #expect(request["kind"] as? String == "dns")
                #expect(request["protocol"] as? String == "tcp")
                #expect(request["query"] as? String == query.base64EncodedString())
                let reply = success ? "{\"ok\":true,\"answer\":\"\(answer.base64EncodedString())\"}\n" :
                                      "{\"ok\":false,\"code\":\"ERR_UNAVAILABLE\"}\n"
                try peer.write(Data(reply.utf8))
            }
            if success {
                #expect(try await exchange.resolve(query, using: resolver.destination, tcp: true) == answer)
            } else {
                await #expect(throws: BridgeFailure.rejected("ERR_UNAVAILABLE")) {
                    try await exchange.resolve(query, using: resolver.destination, tcp: true)
                }
            }
            try await served
            #expect(!resolver.hasRequest())
        }
    }

    @Test func dnsDirectSendsTheOriginalMessage() async throws {
        let resolver = try LocalPeer()
        try await CoreFixture.run(scripted: true) { bridge in
            let exchange = DNSExchange(config: bridge.config, app: nil, component: false)
            let query = query
            let answer = answer
            async let decision: Void = bridge.serve { peer in
                _ = try peer.request()
                try peer.write(Data("{\"ok\":true,\"direct\":true}\n".utf8))
            }
            async let resolved: Void = resolver.serve { peer in
                let message = try WireBuffer.frame(query)
                var received = Data()
                while received.count < message.count,
                      let bytes = try peer.read(upToCount: message.count - received.count) { received.append(bytes) }
                #expect(received == message)
                try peer.write(contentsOf: WireBuffer.frame(answer))
            }
            #expect(try await exchange.resolve(query, using: resolver.destination, tcp: true) == answer)
            try await decision
            try await resolved
        }
    }

    @Test func offlineExitFailsOnlyTheDNSQuestionWithoutLocalFallback() async throws {
        let resolver = try LocalPeer(udp: true)
        try await CoreFixture.run(scripted: true) { bridge in
            let exchange = DNSExchange(config: bridge.config, app: "org.example.proxy", component: false)
            async let denied: Void = bridge.serve { peer in
                _ = try peer.request()
                try peer.write(Data("{\"ok\":false,\"code\":\"ERR_ROUTE_UNAVAILABLE\"}\n".utf8))
            }
            let failure = try await exchange.response(query, using: resolver.destination, tcp: false)
            try await denied
            #expect(failure.prefix(4) == Data([13, 37, 0x81, 0x82]))
            #expect(failure.dropFirst(4) == query.dropFirst(4))
            #expect(!resolver.hasRequest())
        }
    }

    @Test func componentDNSUsesAnActualUDPDatagramAndNoBridge() async throws {
        let resolver = try LocalPeer(udp: true)
        let bridge = try LocalPeer()
        let exchange = try DNSExchange(config: bridge.config(), app: "local.twinferry.app.uu-client", component: true)
        async let resolved: Void = resolver.replyToUDP(query: query, answer: answer)
        #expect(try await exchange.resolve(query, using: resolver.destination, tcp: false) == answer)
        try await resolved
        #expect(!bridge.hasRequest())
    }
}

private final class LocalPeer: Sendable {
    let destination: Destination
    private let listener: FileHandle

    init(udp: Bool = false) throws {
        let descriptor = Darwin.socket(AF_INET, udp ? SOCK_DGRAM : SOCK_STREAM, 0)
        try #require(descriptor >= 0)
        listener = FileHandle(fileDescriptor: descriptor, closeOnDealloc: true)
        var address = sockaddr_in()
        var length = socklen_t(MemoryLayout<sockaddr_in>.size)
        address.sin_len = UInt8(length)
        address.sin_family = sa_family_t(AF_INET)
        address.sin_addr = in_addr(s_addr: inet_addr("127.0.0.1"))
        try withUnsafeMutablePointer(to: &address) {
            try $0.withMemoryRebound(to: sockaddr.self, capacity: 1) {
                try #require(Darwin.bind(descriptor, $0, length) == 0)
                if !udp { try #require(Darwin.listen(descriptor, 1) == 0) }
                try #require(getsockname(descriptor, $0, &length) == 0)
            }
        }
        destination = Destination(host: "127.0.0.1", port: UInt16(bigEndian: address.sin_port))
    }

    func config() throws -> BridgeConfiguration {
        try BridgeConfiguration(CoreFixture.sampleParameters(port: Int(destination.port)))
    }

    func hasRequest(timeout: Int32 = 0) -> Bool {
        var descriptor = pollfd(fd: listener.fileDescriptor, events: Int16(POLLIN), revents: 0)
        return poll(&descriptor, 1, timeout) > 0
    }

    func replyToUDP(query: Data, answer: Data) async throws {
        try await withCheckedThrowingContinuation { (continuation: CheckedContinuation<Void, Error>) in
            DispatchQueue.global().async { [self] in
                do {
                    try #require(hasRequest(timeout: 5000))
                    var source = sockaddr()
                    var length = socklen_t(MemoryLayout<sockaddr>.size)
                    var bytes = [UInt8](repeating: 0, count: 1500)
                    let n = recvfrom(listener.fileDescriptor, &bytes, 1500, 0, &source, &length)
                    try #require(n == query.count)
                    #expect(Data(bytes.prefix(n)) == query)
                    let written = answer.withUnsafeBytes {
                        sendto(listener.fileDescriptor, $0.baseAddress, $0.count, 0, &source, length)
                    }
                    #expect(written == answer.count)
                    continuation.resume()
                } catch { continuation.resume(throwing: error) }
            }
        }
    }

    func serve(_ operation: @escaping @Sendable (FileHandle) throws -> Void) async throws {
        try await withCheckedThrowingContinuation { (continuation: CheckedContinuation<Void, Error>) in
            DispatchQueue.global().async { [self] in
                do {
                    try #require(hasRequest(timeout: 5000))
                    let fd = Darwin.accept(listener.fileDescriptor, nil, nil)
                    try #require(fd >= 0)
                    let handle = FileHandle(fileDescriptor: fd, closeOnDealloc: true)
                    defer { try? handle.close() }
                    var timeout = timeval(tv_sec: 5, tv_usec: 0)
                    var yes: Int32 = 1
                    try #require(setsockopt(fd, SOL_SOCKET, SO_RCVTIMEO, &timeout, socklen_t(MemoryLayout<timeval>.size)) == 0)
                    try #require(setsockopt(fd, SOL_SOCKET, SO_NOSIGPIPE, &yes, socklen_t(MemoryLayout<Int32>.size)) == 0)
                    try operation(handle)
                    continuation.resume()
                } catch { continuation.resume(throwing: error) }
            }
        }
    }
}
