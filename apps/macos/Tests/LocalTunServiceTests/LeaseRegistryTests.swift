import Foundation
import LocalTunIPC
import Testing
@testable import LocalTunService

private final class SimulatedDevice: NetworkResources {
    let pipe = Pipe()
    var fd: Int32 { pipe.fileHandleForReading.fileDescriptor }
    let name = "test"
    var activated = false
    var closed = 0
    var conflict = false

    func check(_ plan: NetworkPlan, active: Bool) throws {
        if conflict { throw NetworkFault.changed }
    }

    func configureInterface() throws { activated = true }
    func addRoute(_ arguments: [String]) throws {}
    func publishDNS(_ domains: [String]) throws {}
    func close() { closed += 1 }
}

struct LeaseRegistryTests {
    private let request = TunRequest.prepare(fakeIP: true, domains: ["example.test"], networks: [], exclude: [])
    private let receipt = FileManager.default.temporaryDirectory.appending(path: UUID().uuidString)

    private func leases(_ device: SimulatedDevice) throws -> LeaseRegistry {
        try Data().write(to: receipt, options: .withoutOverwriting)
        return LeaseRegistry(launchRecord: receipt.path) { fake, domains, networks, exclude in
            let plan = try NetworkPlan(fakeIP: fake, domains: domains, networks: networks, exclude: exclude)
            return try NetworkLease(plan: plan, resources: device)
        }
    }

    @Test func onlyTheOwningConnectionCanActivateOrStop() throws {
        let device = SimulatedDevice()
        let registry = try leases(device)
        defer { try? FileManager.default.removeItem(at: receipt) }
        let owner = UUID(), stranger = UUID()
        let (reply, received) = registry.process(request, owner: owner)
        #expect(reply == .prepared("test"))
        let copy = try #require(received)
        #expect(copy.fileDescriptor != device.fd)
        try device.pipe.fileHandleForWriting.write(contentsOf: Data([31]))
        #expect(try copy.read(upToCount: 1) == Data([31]))
        try copy.close()
        for attempt in [request, .activate, .stop, .heartbeat] {
            let (response, descriptor) = registry.process(attempt, owner: stranger)
            if case .failure = response {} else { Issue.record("其他连接不应能操作当前租约") }
            #expect(descriptor == nil)
        }
        registry.close(stranger)
        #expect(!device.activated)
        #expect(device.closed == 0)
        #expect(registry.process(.activate, owner: owner).0 == .done)
        #expect(device.activated)
        #expect(registry.process(.heartbeat, owner: owner).0 == .done)
        #expect(registry.process(.stop, owner: owner).0 == .done)
        registry.close(owner)
        #expect(device.closed == 1)
    }

    @Test func lostHeartbeatAndLateDisconnectDoNotAffectTheReplacement() throws {
        let device = SimulatedDevice()
        let registry = try leases(device)
        defer { try? FileManager.default.removeItem(at: receipt) }
        let first = UUID(), second = UUID()
        _ = registry.process(request, owner: first)
        registry.expire(now: .now + .seconds(21))
        #expect(device.closed == 1)
        #expect(registry.process(request, owner: second).0 == .prepared("test"))
        registry.close(first)
        #expect(registry.process(.status, owner: second).0 == .status(true))
        #expect(device.closed == 1)
        registry.close(second)
        #expect(device.closed == 2)
    }

    @Test func conflictReleasesTheLeaseAndRejectsLateMessages() throws {
        let device = SimulatedDevice()
        let registry = try leases(device)
        defer { try? FileManager.default.removeItem(at: receipt) }
        let id = UUID()
        _ = registry.process(request, owner: id)
        #expect(registry.process(.activate, owner: id).0 == .done)
        device.conflict = true
        for attempt in [TunRequest.heartbeat, .activate] {
            if case .failure = registry.process(attempt, owner: id).0 {} else {
                Issue.record("失去网络归属后不应继续")
            }
        }
        #expect(registry.process(.status, owner: id).0 == .status(false))
        #expect(device.closed == 1)
    }

    @Test func removalAndNetworkPreparationExcludeEachOther() throws {
        let device = SimulatedDevice()
        let registry = try leases(device)
        defer { try? FileManager.default.removeItem(at: receipt) }
        let id = UUID()
        let remover = try FileHandle(forReadingFrom: receipt)
        defer { try? remover.close() }
        #expect(registry.process(.status, owner: id).0 == .status(false))
        try #require(flock(remover.fileDescriptor, LOCK_EX | LOCK_NB) == 0)
        if case .failure = registry.process(request, owner: id).0 {} else {
            Issue.record("卸载中不能获取租约")
        }
        #expect(flock(remover.fileDescriptor, LOCK_UN) == 0)
        #expect(registry.process(request, owner: id).0 == .prepared("test"))
        #expect(flock(remover.fileDescriptor, LOCK_EX | LOCK_NB) == -1)
        #expect(registry.process(.activate, owner: id).0 == .done)
        #expect(flock(remover.fileDescriptor, LOCK_EX | LOCK_NB) == -1)
        registry.close(id)
        #expect(flock(remover.fileDescriptor, LOCK_EX | LOCK_NB) == 0)
    }

    @Test func unknownAndOversizedMessagesDoNotReachTheDevice() {
        let registry = LeaseRegistry(launchRecord: receipt.path) { _, _, _, _ in
            Issue.record("非法请求不应准备网络")
            throw NetworkFault.scope
        }
        let peer = LeaseEndpoint(registry: registry)
        for data in [Data(#"{"launch":{"command":"test"}}"#.utf8), Data(count: TunRequest.byteLimit + 1)] {
            peer.exchange(data) { response, descriptor in
                #expect(response.isEmpty)
                #expect(descriptor == nil)
            }
        }
    }
}
