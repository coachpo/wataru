import Foundation
import NetworkExtension
import Testing
@testable import TwinFerry

/// 只在本测试进程的 NotificationCenter 模拟状态流，不接触 NEVPNManager 或系统偏好。
@MainActor
private final class ConnectionFixture: NSObject, TunnelConnection {
    var status: NEVPNStatus = .disconnected
    var onStop: (() -> Void)?
    var stops = 0

    func startVPNTunnel() throws {}

    func stopVPNTunnel() {
        stops += 1
        onStop?()
    }

    func change(to state: NEVPNStatus) {
        status = state
        NotificationCenter.default.post(name: .NEVPNStatusDidChange, object: self)
    }
}

@MainActor
struct CaptureTunnelTests {
    @Test(arguments: [NEVPNStatus.connected, .connecting, .reasserting, .disconnected])
    func waitsForTheOriginalConnectionEvenWhenStartIsPending(_ initial: NEVPNStatus) async throws {
        let connection = ConnectionFixture()
        connection.status = initial
        let lifecycle = TunnelLifecycle(connection)
        if initial == .disconnected { try lifecycle.start() }
        let (stopping, ready) = AsyncStream<Void>.makeStream()
        connection.onStop = { ready.finish() }
        var steps: [String] = []
        let stop = Task {
            defer { ready.finish() }
            try await lifecycle.stopAndRemove {
                steps.append("reload")
                return connection.status
            } remove: {
                steps.append("remove")
            }
        }
        for await _ in stopping {}
        #expect(connection.stops == 1)
        #expect(steps.isEmpty)
        let other = ConnectionFixture()
        other.change(to: .disconnected)
        if initial == .disconnected { connection.change(to: .connecting) }
        connection.change(to: .disconnecting)
        #expect(steps.isEmpty)
        connection.change(to: .disconnected)
        try await stop.value
        #expect(steps == ["reload", "remove"])
    }

    @Test(arguments: [NEVPNStatus.disconnecting, .disconnected])
    func noTerminalAcknowledgementCannotCountAsStopped(_ initial: NEVPNStatus) async throws {
        let connection = ConnectionFixture()
        connection.status = initial
        let lifecycle = TunnelLifecycle(connection)
        if initial == .disconnected { try lifecycle.start() }
        var touched = false
        await #expect(throws: CaptureFailure.self) {
            try await lifecycle.stopAndRemove(timeout: .zero) {
                touched = true
                return .disconnected
            } remove: { touched = true }
        }
        #expect(!touched)
        #expect(!lifecycle.isStopped)
        #expect(connection.stops == (initial == .disconnecting ? 0 : 1))
    }

    @Test(arguments: [false, true])
    func staleOwnershipOrReactivationDuringReloadCannotDeletePreferences(_ ownerLost: Bool) async throws {
        let connection = ConnectionFixture()
        let lifecycle = TunnelLifecycle(connection)
        var removed = false
        try await lifecycle.stopAndRemove { nil } remove: { removed = true }
        #expect(!removed)
        await #expect(throws: CaptureFailure.changed) {
            try await lifecycle.stopAndRemove {
                connection.change(to: .connecting)
                return ownerLost ? nil : .connecting
            } remove: { removed = true }
        }
        #expect(!removed)
        #expect(connection.stops == 0)
    }

    @Test func stopTimeoutRetainsTheLedgerAndBlocksReplacementUntilVerifiedRetry() async throws {
        let directory = FileManager.default.temporaryDirectory.appending(path: "capture-\(UUID())")
        defer { try? FileManager.default.removeItem(at: directory) }
        let manager = ExtensionFixture()
        let capture = CaptureController(directory: directory,
                                        system: SystemProxyDriver(preferences: ProxyFixture(), verify: { _ in }),
                                        extensions: manager)
        let running = ServiceSnapshot(state: .listening, supervisorID: "sup", runID: "first", routeID: "route",
                                      configRevision: "rev", bridge: try CaptureBridge.fixture())
        try await capture.start(CaptureProfile(mode: .tun), snapshot: running, fixed: false)
        let previous = try #require(try capture.activeLease())
        let connection = ConnectionFixture()
        connection.status = .connected
        let lifecycle = TunnelLifecycle(connection)
        var removed = false
        manager.beforeStop = {
            try await lifecycle.stopAndRemove(timeout: .zero) { connection.status } remove: { removed = true }
        }
        await #expect(throws: CaptureFailure.self) { try await capture.stop(expected: running.instance) }
        #expect(!removed)
        #expect(connection.stops == 1)
        #expect(manager.stopped.isEmpty)
        #expect(capture.issue?.contains("断开超时") == true)
        #expect(!capture.statusText.contains("已关闭"))
        let recovering = try #require(try capture.activeLease())
        #expect(recovering.owner == previous.owner && recovering.restoring)
        await #expect(throws: CaptureFailure.self) { try await capture.prepareToLaunch() }
        connection.change(to: .invalid)
        try await capture.stop(expected: running.instance, owner: previous.owner)
        #expect(removed)
        #expect(connection.stops == 1)
        #expect(manager.stopped == [previous.owner])
        let after = try capture.activeLease()
        #expect(after == nil)
    }
}
