import Foundation
import NetworkExtension

@MainActor
protocol TunnelConnection: AnyObject {
    var status: NEVPNStatus { get }
    func startVPNTunnel() throws
    func stopVPNTunnel()
}

extension NEVPNConnection: TunnelConnection {}

/// 只观察同一条连接。start/stop 返回都不代表系统已完成对应操作。
@MainActor
final class TunnelLifecycle: NSObject {
    private let connection: any TunnelConnection
    private var startPending = false
    private var update: AsyncStream<Void>.Continuation?

    init(_ connection: any TunnelConnection) {
        self.connection = connection
        super.init()
        NotificationCenter.default.addObserver(self, selector: #selector(statusChanged),
                                               name: .NEVPNStatusDidChange, object: connection)
    }

    deinit { NotificationCenter.default.removeObserver(self) }

    @objc nonisolated private func statusChanged(_ notification: Notification) {
        Task { @MainActor [weak self] in
            self?.startPending = false
            self?.update?.yield()
        }
    }

    private static func stopped(_ status: NEVPNStatus) -> Bool {
        status == .disconnected || status == .invalid
    }

    var isStopped: Bool { !startPending && Self.stopped(connection.status) }

    func start() throws {
        try connection.startVPNTunnel()
        // 这里可能仍是上一次的 disconnected。直到收到本次状态变化，不能用它提前删除配置。
        startPending = Self.stopped(connection.status)
    }

    func stopAndRemove(timeout: Duration = .seconds(15), reload: () async throws -> NEVPNStatus?,
                       remove: () async throws -> Void) async throws {
        try Task.checkCancellation()
        if !Self.stopped(connection.status) { startPending = false }
        if !isStopped { try await disconnect(timeout: timeout) }
        // 系统断开是异步的；等待期间配置可能已由用户更改或删除。重新读取本 manager 再核对。
        let current = try await reload()
        try Task.checkCancellation()
        guard isStopped else { throw CaptureFailure.changed }
        guard let current else { return }
        guard Self.stopped(current) else { throw CaptureFailure.changed }
        try await remove()
    }

    private func disconnect(timeout: Duration) async throws {
        let (events, signal) = AsyncStream<Void>.makeStream(bufferingPolicy: .bufferingNewest(1))
        update = signal
        let timer = Task {
            try await Task.sleep(for: timeout)
            signal.finish()
        }
        defer {
            timer.cancel()
            signal.finish()
            update = nil
        }
        if connection.status != .disconnecting { connection.stopVPNTunnel() }
        if isStopped { return }
        for await _ in events {
            if isStopped { return }
        }
        try Task.checkCancellation()
        throw CaptureFailure("等待网络扩展断开超时，已保留恢复记录，请检查系统状态后重试停止。")
    }
}
