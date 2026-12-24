import Foundation
import Network

/// One reader owns stream framing. A concurrent writer never waits for a read
/// to finish: a peer may not send another byte until it receives our upload.
actor Channel {
    private let connection: NWConnection
    private let bridgeToken: Data?
    private var buffer = WireBuffer()
    private var eof = false
    private var sentEnd = false
    private var receivedEnd = false

    init(_ config: BridgeConfiguration) {
        connection = BridgeTLS.socket(config)
        bridgeToken = config.token
    }

    init(resolver: Destination, tcp: Bool) throws {
        bridgeToken = nil
        let host = NWEndpoint.Host(resolver.host)
        // Never feed a second name lookup back into the DNS provider.
        if case .name = host { throw BridgeFailure.endpoint }
        guard let port = NWEndpoint.Port(rawValue: resolver.port) else { throw BridgeFailure.endpoint }
        let parameters = tcp ? NWParameters.tcp : .udp
        parameters.preferNoProxies = true
        connection = NWConnection(host: host, port: port, using: parameters)
        connection.start(queue: .global(qos: .userInitiated))
    }

    nonisolated func cancel() { connection.cancel() }

    nonisolated func send(_ bytes: Data) async throws {
        try await withTaskCancellationHandler {
            try Task.checkCancellation()
            try await withCheckedThrowingContinuation { (continuation: CheckedContinuation<Void, Error>) in
                connection.send(content: bytes, completion: .contentProcessed { error in
                    if let error { continuation.resume(throwing: error) }
                    else { continuation.resume() }
                })
            }
        } onCancel: { cancel() }
    }

    nonisolated private func receive(datagram: Bool = false) async throws -> (Data, Bool) {
        try await withTaskCancellationHandler {
            try Task.checkCancellation()
            return try await withCheckedThrowingContinuation { continuation in
                let result: @Sendable (Data?, NWConnection.ContentContext?, Bool, NWError?) -> Void = {
                    data, _, complete, error in
                    if let error { continuation.resume(throwing: error) }
                    else { continuation.resume(returning: (data ?? Data(), complete)) }
                }
                if datagram { connection.receiveMessage(completion: result) }
                else { connection.receive(minimumIncompleteLength: 1, maximumLength: 65536, completion: result) }
            }
        } onCancel: { cancel() }
    }

    private func fill() async throws {
        let (data, complete) = try await receive()
        buffer.append(data)
        eof = complete
    }

    private func readReply() async throws -> BridgeReply {
        while true {
            if let reply = try buffer.takeReply() { return reply }
            guard !eof else { throw buffer.bytes.isEmpty ? BridgeFailure.closed : .framing }
            try await fill()
        }
    }

    func sendStream(_ data: Data?) async throws {
        guard !sentEnd else { throw BridgeFailure.framing }
        if let data {
            guard !data.isEmpty else { throw BridgeFailure.framing }
            try await send(WireBuffer.streamData(data))
        } else {
            sentEnd = true
            try await send(Data([1, 0, 0]))
        }
    }

    func readStream() async throws -> Data? {
        guard !receivedEnd else { throw BridgeFailure.framing }
        while true {
            switch try buffer.takeStream() {
            case .data(let data): return data
            case .end:
                receivedEnd = true
                return nil
            case nil: break
            }
            guard !eof else { throw BridgeFailure.framing }
            try await fill()
        }
    }

    func waitForClose() async throws {
        while !eof {
            try await fill()
            guard buffer.bytes.isEmpty else { throw BridgeFailure.framing }
        }
        guard sentEnd, receivedEnd else { throw BridgeFailure.framing }
    }

    func readFrame() async throws -> Data {
        while true {
            if let data = buffer.takeFrame() { return data }
            guard !eof else { throw buffer.bytes.isEmpty ? BridgeFailure.closed : .framing }
            try await fill()
        }
    }

    func readBatch() async throws -> [Data] {
        var frames = [try await readFrame()]
        while let next = buffer.takeFrame() { frames.append(next) }
        return frames
    }

    nonisolated func open(_ request: BridgeRequest) async throws -> BridgeReply {
        guard let bridgeToken else { throw BridgeFailure.configuration }
        return try await limited(seconds: request.kind == .dns ? 15 : 75) {
            try await BridgeTLS.authenticate(self.connection)
            // No target, source app, query or control request is sent until
            // both peers have proved they belong to the same local session.
            do {
                try await self.send(bridgeToken)
                let (ack, complete) = try await self.receive()
                guard !complete, ack == Data([0]) else { throw BridgeFailure.identity }
            } catch {
                try Task.checkCancellation()
                throw BridgeFailure.identity
            }
            try await self.send(request.line())
            return try await self.readReply()
        }
    }

    /// Full snapshots, never deltas. A new endpoint set may have arrived
    /// between the IP handshake and registration of this control channel.
    func watchRoutes(after initial: BridgeReply,
                     apply: @Sendable (BridgeReply) async throws -> Void) async throws {
        var current = initial
        while !Task.isCancelled {
            let next = try await readReply()
            guard next.mtu == current.mtu else { throw BridgeFailure.settings }
            if next != current {
                try Task.checkCancellation()
                try await apply(next)
                current = next
            }
        }
    }

    nonisolated func resolve(_ query: Data, tcp: Bool) async throws -> Data {
        try await limited(seconds: 15) {
            try await self.send(tcp ? WireBuffer.frame(query) : query)
            if tcp { return try await self.readFrame() }
            return try await self.receive(datagram: true).0
        }
    }
}

private func limited<Result: Sendable>(seconds: Int, _ operation: @escaping @Sendable () async throws -> Result) async throws -> Result {
    try await withThrowingTaskGroup(of: Result.self) { group in
        group.addTask(operation: operation)
        group.addTask {
            try await Task.sleep(for: .seconds(seconds))
            throw BridgeFailure.timeout
        }
        defer { group.cancelAll() }
        return try await group.next()!
    }
}
