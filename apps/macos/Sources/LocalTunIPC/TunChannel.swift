import Foundation

/// Blocking calls are bounded even if launchd accepts the lookup but the service never replies.
/// An ambiguous request retires this connection instead of being retried on a new lease.
public final class TunChannel: @unchecked Sendable {
    private let lock = NSLock()
    private var closed = false
    private let peer: NSXPCConnection

    public convenience init(expectedService: TunSignature) {
        self.init(NSXPCConnection(machServiceName: TunSignature.label, options: .privileged),
                  expectedService: expectedService)
    }

    package init(_ peer: NSXPCConnection, expectedService: TunSignature) {
        self.peer = peer
        peer.remoteObjectInterface = NSXPCInterface(with: TunControl.self)
        peer.setCodeSigningRequirement(expectedService.requirement)
        peer.activate()
    }

    public func invalidate() { lock.withLock { end() } }
    deinit { invalidate() }

    private func end() {
        guard !closed else { return }
        closed = true
        peer.invalidate()
    }

    public func send(_ request: TunRequest) throws -> (TunResponse, FileHandle?) {
        try lock.withLock { try exchange(request) }
    }

    private func exchange(_ request: TunRequest) throws -> (TunResponse, FileHandle?) {
        guard !closed else { throw Self.unavailable }
        let bytes = try JSONEncoder().encode(request)
        guard bytes.count <= TunRequest.byteLimit else { throw TunServiceError("本地 TUN 请求过大。") }
        let box = Reply()
        guard let proxy = peer.remoteObjectProxyWithErrorHandler({ _ in box.complete(nil) }) as? TunControl
        else { throw Self.unavailable }
        proxy.exchange(bytes) { data, fd in box.complete((data, fd)) }
        guard box.signal.wait(timeout: .now() + 15) == .success, let (data, fd) = box.result,
              let reply = try? JSONDecoder().decode(TunResponse.self, from: data) else {
            end()
            throw Self.unavailable
        }
        if case let .failure(message) = reply { throw TunServiceError(message) }
        return (reply, fd)
    }

    private static let unavailable = TunServiceError("本地 TUN 服务无响应或签名不匹配。请检查安装和系统批准状态。")

    /// NSXPCConnection guarantees exactly one of the remote reply and the transport error handler.
    private final class Reply: @unchecked Sendable {
        let signal = DispatchSemaphore(value: 0)
        private(set) var result: (Data, FileHandle?)?
        func complete(_ value: (Data, FileHandle?)?) {
            result = value
            signal.signal()
        }
    }
}
