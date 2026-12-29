import Foundation
import Network

/// 用测试输入代替系统交付的流、应用标识或 packetFlow。只构造设置，不应用到系统。
@main
struct PacketPeer {
    private static let application = "test.pair.via-exit"

    static func main() async {
        do {
            try await exercise()
        } catch {
            FileHandle.standardError.write(Data("PacketPeer: \(error)\n".utf8))
            exit(1)
        }
    }

    static func exercise() async throws {
        guard let line = readLine() else { throw BridgeFailure.configuration }
        let parameters = try JSONSerialization.jsonObject(with: Data(line.utf8)) as? [String: Any]
        let config = try BridgeConfiguration(parameters)
        let channel = Channel(config)
        defer { channel.cancel() }
        switch Array(CommandLine.arguments.dropFirst()) {
        case ["--probe"]:
            _ = try await channel.open(BridgeRequest(.probe))
            print("OK")
        case ["--probe-rejected"]:
            try await expectTokenRejection(config)
            print("REJECTED")
        case ["--flows"]:
            try await flows(config)
            print("OK")
        case ["--udp4"], ["--udp6"]:
            let host = CommandLine.arguments.last == "--udp4" ? "v4.pair.test" : "v6.pair.test"
            let target = Destination(host: host, port: 38443)
            _ = try await channel.open(BridgeRequest(.udp, destination: target, app: application))
            try await pump(channel, mtu: nil)
        case []:
            try await packets(config, channel: channel)
        default:
            throw BridgeFailure.configuration
        }
    }

    // Channel.open 将拒绝和握手中断统一为 identity；这里要区分两者，且不能发送探测请求。
    static func expectTokenRejection(_ config: BridgeConfiguration) async throws {
        let connection = BridgeTLS.socket(config)
        defer { connection.cancel() }
        try await BridgeTLS.authenticate(connection)
        try await withCheckedThrowingContinuation { (sent: CheckedContinuation<Void, Error>) in
            connection.send(content: config.token, completion: .contentProcessed { error in
                if let error { sent.resume(throwing: error) }
                else { sent.resume() }
            })
        }
        // 对无消息边界的 TLS 流，receiveMessage 等到对方关闭才返回完整内容。
        try await withCheckedThrowingContinuation { (reply: CheckedContinuation<Void, Error>) in
            connection.receiveMessage { bytes, _, complete, error in
                if let error { reply.resume(throwing: error) }
                else if complete && bytes == Data([1]) { reply.resume() }
                else { reply.resume(throwing: BridgeFailure.framing) }
            }
        }
    }

    struct Targets: Decodable {
        let tag: Data
        let questions: [[Data]]
    }

    static func flows(_ config: BridgeConfiguration) async throws {
        guard let line = readLine() else { throw BridgeFailure.configuration }
        let targets = try JSONDecoder().decode(Targets.self, from: Data(line.utf8))
        let tcp = Channel(config)
        defer { tcp.cancel() }
        let target = Destination(host: "v4.pair.test", port: 8080)
        _ = try await tcp.open(BridgeRequest(.tcp, destination: target, app: application))
        let body = Data("transparent".utf8)
        try await tcp.sendStream(body)
        try await tcp.sendStream(nil)
        var result = Data()
        while let chunk = try await tcp.readStream() { result.append(chunk) }
        try await tcp.waitForClose()
        guard result == targets.tag + body else { throw BridgeFailure.framing }

        let resolver = Destination(host: "127.0.0.1", port: 53)
        for pair in targets.questions {
            for app in ["test.pair.local", application] {
                let dns = Channel(config)
                defer { dns.cancel() }
                let reply = try await dns.open(BridgeRequest(.dns, destination: resolver, app: app,
                                                             transport: "udp", query: pair[0]))
                if app == application {
                    guard reply.answer == pair[1], reply.direct != true else { throw BridgeFailure.framing }
                } else {
                    // 本地分支只确认决策，不向 Mac 上的实际解析端点发送报文。
                    guard reply.direct == true, reply.answer == nil else { throw BridgeFailure.framing }
                }
            }
        }
    }

    static func packets(_ config: BridgeConfiguration, channel: Channel) async throws {
        let reply = try await channel.open(BridgeRequest(.ip))
        let settings = try PacketSettings(reply)
        let mtu = settings.mtu
        guard mtu == 1280, settings.network.ipv4Settings?.includedRoutes?.isEmpty == false,
              settings.network.ipv6Settings?.includedRoutes?.isEmpty == false,
              settings.network.dnsSettings?.servers == ["10.77.0.1", "fd77:7761:7461:7275::1"] else {
            throw BridgeFailure.settings
        }
        let updates = Channel(config)
        defer { updates.cancel() }
        _ = try await updates.open(BridgeRequest(.routes))
        try await pump(channel, mtu: mtu)
    }

    static func pump(_ channel: Channel, mtu: Int?) async throws {
        FileHandle.standardOutput.write(Data("READY\n".utf8))

        try await withThrowingTaskGroup(of: Void.self) { tasks in
            defer { tasks.cancelAll() }
            tasks.addTask {
                var buffer = WireBuffer()
                while true {
                    let bytes = FileHandle.standardInput.availableData
                    if bytes.isEmpty {
                        guard buffer.bytes.isEmpty else { throw BridgeFailure.framing }
                        return
                    }
                    buffer.append(bytes)
                    while let packet = buffer.takeFrame() {
                        if let mtu { _ = try IPDatagram.family(packet, mtu: mtu) }
                        try await channel.send(WireBuffer.frame(packet))
                    }
                }
            }
            tasks.addTask {
                while true {
                    for packet in try await channel.readBatch() {
                        if let mtu { _ = try IPDatagram.family(packet, mtu: mtu) }
                        try FileHandle.standardOutput.write(contentsOf: WireBuffer.frame(packet))
                    }
                }
            }
            try await tasks.next()
        }
    }
}
