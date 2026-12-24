import Foundation
import NetworkExtension

struct DNSExchange {
    let config: BridgeConfiguration
    let app: String?
    let component: Bool

    func run(_ flow: NEAppProxyFlow) async throws {
        try await flow.accept()
        if let tcp = flow as? NEAppProxyTCPFlow {
            let endpoint = try tcp.destination()
            var incoming = WireBuffer()
            while let data = try await tcp.receiveData(), !data.isEmpty {
                incoming.append(data)
                while let query = incoming.takeFrame() {
                    let result = try await response(query, using: endpoint, tcp: true)
                    try await tcp.write(WireBuffer.frame(result))
                }
            }
            if !incoming.bytes.isEmpty { throw BridgeFailure.framing }
        } else if let udp = flow as? NEAppProxyUDPFlow {
            while !Task.isCancelled {
                let packets = try await udp.receive()
                if packets.isEmpty { return }
                // Queries sharing a UDP socket need not share a policy or a
                // resolver. A slow exit must not hold back a local reply in
                // this batch. Await all writes before requesting another one.
                try await withThrowingTaskGroup(of: (Data, Destination).self) { batch in
                    for (query, endpoint) in packets {
                        batch.addTask { (try await response(query, using: endpoint, tcp: false), endpoint) }
                    }
                    for try await (result, endpoint) in batch {
                        try await udp.deliver(result, from: endpoint)
                    }
                }
            }
        } else { throw BridgeFailure.endpoint }
    }

    func response(_ query: Data, using endpoint: Destination, tcp: Bool) async throws -> Data {
        do {
            return try await resolve(query, using: endpoint, tcp: tcp)
        } catch {
            try Task.checkCancellation()
            return try Self.serverFailure(for: query)
        }
    }

    /// Only a standard single question, optionally with one EDNS(0) OPT, is
    /// safe to answer locally on a transport error. Preserve the transaction,
    /// not arbitrary extra records or a signature that would no longer match.
    static func serverFailure(for query: Data) throws -> Data {
        let bytes = [UInt8](query)
        guard bytes.count >= 17, bytes[2] & 0xfa == 0,
              bytes[4...10].elementsEqual([0, 1, 0, 0, 0, 0, 0]), bytes[11] <= 1 else {
            throw BridgeFailure.framing
        }
        var index = 12
        while bytes[index] != 0 {
            let size = Int(bytes[index])
            index += 1 + size
            guard size <= 63, index < 12 + 255, index < bytes.count else { throw BridgeFailure.framing }
        }
        let end = index + 5 // root label, QTYPE, QCLASS
        guard end <= bytes.count else { throw BridgeFailure.framing }
        var answer = Data(bytes.prefix(end))
        answer[2] = 0x80 | (bytes[2] & 1)     // QR + RD
        answer[3] = 0x82 | (bytes[3] & 0x10)  // RA + SERVFAIL + CD
        if bytes[11] == 1 {
            guard bytes.count >= end + 11, bytes[end...end + 2].elementsEqual([0, 0, 41]),
                  bytes[end + 6] == 0 else { throw BridgeFailure.framing }
            let length = Int(bytes[end + 9]) << 8 | Int(bytes[end + 10])
            guard bytes.count == end + 11 + length else { throw BridgeFailure.framing }
            // RFC 6891 §7 minimum OPT, with the original DNSSEC OK bit.
            answer.append(contentsOf: [0, 0, 41, 2, 0, 0, 0, bytes[end + 7] & 0x80, 0, 0, 0])
        } else if bytes.count != end { throw BridgeFailure.framing }
        return answer
    }

    func resolve(_ query: Data, using endpoint: Destination, tcp: Bool) async throws -> Data {
        guard query.count >= 12 else { throw BridgeFailure.framing }
        if !component {
            let bridge = Channel(config)
            defer { bridge.cancel() }
            let request = BridgeRequest(.dns, destination: endpoint, app: app,
                                        transport: tcp ? "tcp" : "udp", query: query)
            let decision = try await bridge.open(request)
            if let answer = decision.answer {
                return try checked(answer, for: query)
            }
            guard decision.direct == true else { throw BridgeFailure.framing }
        }
        // Only the DNS provider makes the local resolver connection. A new
        // port-53 request from the companion process would re-enter us.
        let resolver = try Channel(resolver: endpoint, tcp: tcp)
        defer { resolver.cancel() }
        return try await checked(resolver.resolve(query, tcp: tcp), for: query)
    }

    private func checked(_ reply: Data, for query: Data) throws -> Data {
        guard reply.count >= 12, reply.prefix(2) == query.prefix(2),
              reply[reply.startIndex + 2] & 0x80 != 0 else { throw BridgeFailure.framing }
        return reply
    }
}
