import Darwin
import Foundation
import Testing
@testable import LocalTunService

private final class SimulatedInterface: NetworkResources {
    let fd: Int32 = -1
    let name = "simulated"
    var steps = [String]()
    var failure: String?
    var releaseCount = 0
    var beforeRoute: (() throws -> Void)?

    private func attempt(_ operation: String) throws {
        steps.append(operation)
        if failure == operation { throw NetworkFault.changed }
    }

    func check(_ plan: NetworkPlan, active: Bool) throws { try attempt(active ? "active" : "prepare") }
    func configureInterface() throws { try attempt("interface") }
    func addRoute(_ arguments: [String]) throws {
        try beforeRoute?()
        try attempt(arguments.last!)
    }
    func publishDNS(_ domains: [String]) throws { try attempt(domains.joined(separator: ",")) }
    func close() { releaseCount += 1 }
}

struct NetworkLeaseTests {
    private func fake() throws -> NetworkPlan {
        try NetworkPlan(fakeIP: true, domains: ["WWW.Example.test"], networks: [], exclude: ["other.example.test"])
    }

    @Test func explicitProxyDestinationsOnly() throws {
        let outside = ["192.0.2.1"]
        for target in ["0.0.0.0/0", "::/0", "127.0.0.1", "::1", "fe80::1", "172.20.1.1",
                       "198.18.5.1", "fd7a:7761:7461:7275::99", "1.1.1.1/24", "1.1.1.1/32/32",
                       "::ffff:127.0.0.1", "1.1.1.1\u{0}X", "-host", "localhost"] {
            #expect(throws: NetworkFault.self) {
                try NetworkPlan(fakeIP: false, domains: [], networks: [target], exclude: outside)
            }
        }
        let plan = try NetworkPlan(fakeIP: false, domains: [], networks: ["1.1.1.1/32", "2606:4700:4700::1111/128"],
                                   exclude: outside)
        let device = SimulatedInterface()
        let lease = try NetworkLease(plan: plan, resources: device)
        try lease.activate()
        #expect(device.steps == ["prepare", "prepare", "interface", "1.1.1.1", "2606:4700:4700::1111", "active"])
        lease.stop()
        #expect(throws: NetworkFault.self) { try lease.activate() }
    }

    @Test func protectedResolversAndForwarders() throws {
        let fake = try fake()
        try fake.checkDNS(servers: ["192.0.2.1"], suffixes: ["other.example.test"])
        #expect(throws: NetworkFault.self) { try fake.checkDNS(servers: [], suffixes: ["Example.Test."]) }
        #expect(throws: NetworkFault.self) { try fake.checkDNS(servers: ["198.19.0.10"], suffixes: []) }
        for domain in ["", "test", ".", ".example.com", "*.test", "example.LOCAL", "a.arpa", "x.localhost",
                       "edge.example.test", "example.test", "198.51.100.1"] {
            #expect(throws: NetworkFault.self) {
                try NetworkPlan(fakeIP: true, domains: [domain], networks: [], exclude: ["edge.example.test"])
            }
        }
        for protected in [[], ["edge.example.test"], ["2606:4700:4700::0011"]] {
            #expect(throws: NetworkFault.self) {
                try NetworkPlan(fakeIP: false, domains: [], networks: ["2606:4700:4700::11"], exclude: protected)
            }
        }
        let plan = try NetworkPlan(fakeIP: false, domains: [], networks: ["8.8.8.8"], exclude: ["127.0.0.1"])
        #expect(throws: NetworkFault.self) { try plan.checkDNS(servers: ["8.8.8.8"], suffixes: []) }
    }

    @Test func activationAndRecovery() throws {
        let device = SimulatedInterface()
        let lease = try NetworkLease(plan: fake(), resources: device)
        #expect(device.steps == ["prepare"])
        try lease.activate()
        #expect(device.steps == ["prepare", "prepare", "interface", "198.18.0.0/15", "fd7a:7761:7461:7275::/64",
                                 "www.example.test", "active"])
        device.failure = "active"
        #expect(throws: NetworkFault.self) { try lease.validate() }
        #expect(device.releaseCount == 1)
        lease.stop()
        #expect(device.releaseCount == 1)
    }

    @Test func partialFailuresReleaseOnlyOwnedResources() throws {
        for failure in ["prepare", "interface", "198.18.0.0/15", "fd7a:7761:7461:7275::/64", "www.example.test", "active"] {
            let device = SimulatedInterface()
            device.failure = failure
            #expect(throws: NetworkFault.self) {
                let lease = try NetworkLease(plan: fake(), resources: device)
                try lease.activate()
            }
            #expect(device.releaseCount == 1)
            #expect(device.steps.last == failure)
        }
    }

    @Test func activationBudgetIsSharedAcrossRoutes() throws {
        let device = SimulatedInterface()
        let plan = try NetworkPlan(fakeIP: true, domains: ["example.test"],
                                   networks: (1...128).map { "1.1.1." + String($0) }, exclude: ["192.0.2.1"])
        var now = ContinuousClock.now
        device.beforeRoute = { now += .seconds(2) }
        let lease = try NetworkLease(plan: plan, resources: device)
        #expect(throws: NetworkFault.timeout) { try lease.activate(now: { now }) }
        #expect(device.steps.last == "1.1.1.3")
        #expect(!device.steps.contains("example.test"))
        #expect(device.releaseCount == 1)
        #expect(throws: NetworkFault.changed) { try lease.validate() }
    }

    @Test func deadlineReapsTheLastChildBeforeReleasingItsInterface() throws {
        for ignoresTerm in [false, true] {
            let device = SimulatedInterface()
            let lease = try NetworkLease(plan: fake(), resources: device)
            var now = ContinuousClock.now
            var signals = [Int32]()
            var reaped = false
            device.beforeRoute = {
                try NetworkCommand.wait(until: now + .seconds(1), poll: { blocking in
                    if blocking || (!ignoresTerm && !signals.isEmpty) {
                        #expect(device.releaseCount == 0)
                        reaped = true
                        return 0
                    }
                    return nil
                }, send: { signals.append($0) }, now: { now }, pause: { now += .milliseconds(50) })
            }
            #expect(throws: NetworkFault.timeout) { try lease.activate(now: { now }) }
            #expect(signals == (ignoresTerm ? [SIGTERM, SIGKILL] : [SIGTERM]))
            #expect(reaped)
            #expect(device.releaseCount == 1)
            #expect(device.steps.last == "interface")
            device.beforeRoute = nil
        }
    }

    @Test func protectsEffectiveAndActiveManualDNS() throws {
        let plan = try NetworkPlan(fakeIP: false, domains: [], networks: ["8.8.8.8"], exclude: ["192.0.2.1"])
        let manual = "Setup:/Network/Service/fixture/DNS"
        let owned = "State:/Network/Service/lease/DNS"
        let dns: NSDictionary = ["ServerAddresses": ["8.8.8.8"]]
        try DarwinNetwork.checkResolvers(plan, values: [manual: dns, owned: dns], ownedKey: owned)
        for addresses: [String: NSDictionary] in [
            [manual: dns, "State:/Network/Global/IPv4": ["PrimaryService": "fixture"]],
            [manual: dns, "State:/Network/Service/fixture/IPv6": ["InterfaceName": "en0"]],
            ["State:/Network/Global/DNS": dns],
            ["State:/Network/Service/fixture/DNS": dns],
        ] {
            #expect(throws: NetworkFault.conflict) {
                try DarwinNetwork.checkResolvers(plan, values: addresses, ownedKey: owned)
            }
        }
    }

    @Test func routeConflictAndLoss() throws {
        let v4 = NetworkRoute(destination: NetworkIP("198.18.0.0")!, bits: 15, index: 7)
        let v6 = NetworkRoute(destination: NetworkIP("fd7a:7761:7461:7275::")!, bits: 64, index: 7)
        let other = NetworkRoute(destination: NetworkIP("198.19.0.1")!, bits: 32, index: 8)
        let plan = try fake()
        try plan.check(routes: [v4, v6], owner: 7, active: true)
        #expect(throws: NetworkFault.self) { try plan.check(routes: [v4, v6], owner: 7, active: false) }
        #expect(throws: NetworkFault.self) { try plan.check(routes: [v4], owner: 7, active: true) }
        #expect(throws: NetworkFault.self) { try plan.check(routes: [v4, v6, other], owner: 7, active: true) }
    }

    @Test func physicalInterfaceIdentityChanges() throws {
        let snapshot: [NSDictionary] = [["PrimaryInterface": "en0", "PrimaryService": "fixture"]]
        let initial = try DarwinNetwork.uplinks(snapshot, lookup: { _ in 1 })
        let replaced = try DarwinNetwork.uplinks(snapshot, lookup: { _ in 2 })
        #expect(initial != replaced)
        #expect(throws: NetworkFault.self) { try DarwinNetwork.uplinks(snapshot, lookup: { _ in 0 }) }
        #expect(throws: NetworkFault.self) {
            try DarwinNetwork.uplinks([["PrimaryInterface": "utun3"]], lookup: { _ in 3 })
        }
    }

    @Test func routeDumpWithShortMasks() throws {
        var header = rt_msghdr()
        header.rtm_version = UInt8(RTM_VERSION)
        header.rtm_index = 7
        header.rtm_flags = RTF_UP
        header.rtm_addrs = RTA_DST | RTA_GATEWAY | RTA_NETMASK
        let payload = Data([16, UInt8(AF_INET), 0, 0, 198, 18, 0, 0] + [UInt8](repeating: 0, count: 8)
                           + [6, 18, 1, 0, 0, 0, 0, 0, 6, 0, 0, 0, 255, 254, 0, 0])
        header.rtm_msglen = UInt16(MemoryLayout<rt_msghdr>.size + payload.count)
        let input = withUnsafeBytes(of: header) { Data($0) } + payload
        let routes = try NetworkRoute.decode(input + input)
        #expect(routes.count == 2)
        #expect(routes.first?.destination.text == "198.18.0.0")
        #expect(routes.first?.bits == 15)
        #expect(throws: NetworkFault.self) { _ = try NetworkRoute.decode(Data(input.dropLast())) }
    }
}
