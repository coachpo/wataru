import Foundation
import Testing
@testable import TwinFerry

@MainActor
struct CenterTests {
    private let epoch = 1_767_225_600_000

    private func fixtures(_ body: ([ProxyEntry], ConnectionCenter) throws -> Void) throws {
        let directory = FileManager.default.temporaryDirectory.appending(path: UUID().uuidString)
        defer { try? FileManager.default.removeItem(at: directory) }
        let base = ConfigStore(directory: directory)
        for (index, store) in [base, base.child(id: UUID())].enumerated() {
            let ep = Endpoint(id: "endpoint", name: "测试出口")
            let route = Route(id: "route", name: "线路 \(index)", endpointID: ep.id, transport: .tcp)
            let config = Configuration(endpoints: [ep], routes: [route], selectedRouteID: route.id)
            _ = try store.save(ConfigRecord(current: config, configRevision: "v1"))
        }
        let collection = EntryCollection(store: base) { AppModel(store: $0, control: SimulatedControl()) }
        try #require(collection.entries.count == 2)
        try body(collection.entries, ConnectionCenter(trackOwners: false))
    }

    private func tunnel(_ id: String, peer: Int = 39000, up: Int = 12, down: Int = 18) -> TunnelRow {
        TunnelRow(tunnelID: id, protocol: "SOCKS5", host: "site.test", port: 443,
                  openedAt: "2026-01-01T00:00:03.000Z", elapsedMs: 1_000, openMs: 3_000,
                  phase: "forwarding", upBytes: up, downBytes: down, action: "proxy",
                  endpointID: "endpoint", routeID: "route", peerHost: "127.0.0.1",
                  peerPort: peer, localHost: "127.0.0.1", localPort: 37000)
    }

    private func frame(_ entry: ProxyEntry, _ seq: Int, run: String = "current",
                       active: [TunnelRow] = [], closed: [TunnelRow] = []) {
        let metrics = Metrics(seq: seq, sampleTimeMs: seq * 1_000, upBytes: seq * 101, downBytes: seq * 102,
                              activeCount: active.count, tunnels: active, recentClosed: closed)
        let model = entry.model
        model.snapshot = ServiceSnapshot(state: .listening, supervisorID: "sup", runID: run,
                                         routeID: "route", configRevision: "v1", boundAddress: "127.0.0.1",
                                         boundPort: entry.isPrimary ? 37000 : 37001, metrics: metrics)
        model.activity.ingest(runID: run, metrics: metrics, events: [], gap: false)
    }

    private func emit(_ center: ConnectionCenter, _ session: UUID, _ entries: [ProxyEntry],
                      _ event: [String: Any]) throws {
        center.ingest(try JSONSerialization.data(withJSONObject: event), session: session, entries: entries)
    }

    @Test func onlyTheLiveUURouteCanDisplayASessionPath() throws {
        try fixtures { entries, center in
            entries[1].model.record.current.routes[0].transport = .uu
            for entry in entries {
                frame(entry, 1, active: [tunnel("same")])
                entry.model.snapshot.transport = UUStatus(session: .connected, identity: .authorized,
                                                          generation: 1, route: .relay)
            }
            center.update(entries)
            let tcp = try #require(center.rows.first { $0.entryID == "primary" })
            let uu = try #require(center.rows.first { $0.entryID == entries[1].localTunID })
            #expect(tcp.carrier == "通用 TCP" && tcp.uuPath == nil)
            #expect(uu.carrier == "UU 远程" && uu.uuPath == "TURN 中继")
        }
    }

    @Test func repeatedIDsAcrossEntriesAndRunsAreNotRepeatedSamples() throws {
        try fixtures { entries, center in
            let row = tunnel("same")
            frame(entries[0], 1, active: [row])
            frame(entries[1], 1, active: [row])
            center.update(entries)
            #expect(center.rows.count == 2 && center.summary.total.upBytes == 24)
            #expect(center.rows.allSatisfy { $0.upload == nil })
            frame(entries[0], 2, active: [tunnel("same", up: 22)])
            center.update(entries)
            #expect(center.summary.total.upload == 10)
            frame(entries[0], 4, active: [tunnel("same", up: 60)])
            center.update(entries)
            #expect(center.summary.total.upload == nil)
            entries[0].model.snapshot = ServiceSnapshot(state: .unknown)
            center.update(entries)
            frame(entries[0], 5, active: [tunnel("same", up: 64)])
            center.update(entries)
            #expect(center.summary.total.upload == nil && center.summary.total.activeCount == 2)
            frame(entries[0], 6, closed: [tunnel("same", up: 105)])
            frame(entries[1], 1, run: "new", active: [row])
            center.update(entries)
            frame(entries[0], 7, closed: [tunnel("same", up: 105)])
            center.update(entries)
            #expect(center.rows.count == 3 && center.summary.total.activeCount == 1)
            #expect(center.summary.total.upBytes == 129)
            #expect(center.applications.count == 1 && center.applications.first?.entryID == nil)
            center.reset()
            #expect(center.rows.isEmpty && center.applications.isEmpty && center.summary.total.upBytes == 0)
        }
    }

    @Test func resetCountersRequireANewBaselineButDoNotErasePriorTotals() throws {
        try fixtures { entries, center in
            frame(entries[0], 1, active: [tunnel("a", up: 100)])
            center.update(entries)
            frame(entries[0], 2, active: [tunnel("a", up: 2)])
            center.update(entries)
            #expect(center.summary.total.upload == nil)
            frame(entries[0], 3, active: [tunnel("a", up: 7)])
            center.update(entries)
            #expect(center.summary.total.upload == 5 && center.summary.total.upBytes == 105)
        }
    }

    @Test func onlyMatchingProxySocketCarriesTheActualDecisionAndItIsCountedOnce() throws {
        try fixtures { entries, center in
            let session = UUID()
            let group = LocalTunGroup(name: "顺序", members: ["primary"])
            let rule = LocalTunRule(value: "site.test", entry: group.target)
            center.beginSession(session, settings: LocalTunSettings(rules: [rule], groups: [group]))
            frame(entries[0], 1, active: [tunnel("first"), tunnel("other", peer: 39001)])
            let send: ([String: Any]) throws -> Void = { try emit(center, session, entries, $0) }
            try send(["id": 8, "event": "decision", "action": "proxy", "ruleID": rule.id, "entryID": "alternate"])
            try send(["id": 8, "event": "flow", "phase": "open", "ip": "198.18.0.6", "port": 443,
                      "proxyPort": 37000, "peerPort": 39000, "sourcePort": 4321,
                      "openedAtMs": epoch, "sampledAtMs": epoch, "upBytes": 12, "downBytes": 18])
            center.update(entries)
            try send(["id": 8, "event": "result", "entryID": "alternate", "success": false])
            try send(["id": 8, "event": "result", "entryID": "primary", "success": true])
            center.updateRules([])
            try send(["id": 8, "event": "origin", "host": "site.test", "process": "App", "bundle": "test.app",
                      "groupID": group.target, "pid": 42, "originStatus": "socket"])
            let matched = try #require(center.rows.first { $0.isLocalTun })
            #expect(matched.tunnelID == "first" && matched.pid == 42 && matched.isFakeIP)
            #expect(matched.sourcePort == 4321 && matched.rule?.contains("site.test") == true)
            #expect(matched.route?.contains("线路 0") == true && matched.group == group.name)
            #expect(center.rows.first { $0.tunnelID == "other" }?.process == nil)
            #expect(center.applications.count == 2 && center.summary.total.upBytes == 24)
            center.endSession(session)
            frame(entries[0], 1, run: "next", active: [tunnel("first")])
            center.update(entries)
            #expect(center.rows.first { $0.isActive }?.process == nil)
        }
    }

    @Test func reusedSocketIsNotEvidenceWithoutTimeTargetAndRun() throws {
        try fixtures { entries, center in
            let session = UUID()
            center.beginSession(session, settings: LocalTunSettings())
            frame(entries[0], 1, active: [tunnel("first")])
            center.update(entries)
            for id in 1...3 {
                let opened = id == 1 ? epoch - 60_000 : epoch
                try emit(center, session, entries, ["event": "decision", "id": id, "action": "proxy"])
                try emit(center, session, entries, ["event": "flow", "id": id, "phase": "open", "ip": "198.18.0.2",
                                                     "port": 443, "peerPort": 39000, "proxyPort": 37000,
                                                     "openedAtMs": opened, "sampledAtMs": opened, "upBytes": 0, "downBytes": 0])
                try emit(center, session, entries, ["event": "result", "id": id, "success": true, "entryID": "primary"])
                if id == 3 {
                    frame(entries[0], 1, run: "next", active: [tunnel("first")])
                    center.update(entries)
                }
                try emit(center, session, entries, ["event": "origin", "id": id,
                                                     "host": id == 2 ? "another.test" : "site.test",
                                                     "bundle": "test.app"])
                #expect(center.rows.first { $0.isActive }?.bundle == nil)
            }
        }
    }

    @Test func directFlowsAndRejectionsDoNotInventProxyBytesOrActiveSessions() throws {
        try fixtures { entries, center in
            let session = UUID()
            center.beginSession(session, settings: LocalTunSettings())
            try emit(center, session, entries, ["event": "decision", "id": 5, "action": "direct"])
            try emit(center, session, entries, ["event": "origin", "id": 5, "host": "app.test",
                                                 "bundle": "app.test", "sourceIP": "198.18.0.1"])
            for (index, phase) in ["open", "sample", "close"].enumerated() {
                try emit(center, session, entries, ["event": "flow", "id": 5, "phase": phase, "ip": "198.18.0.9",
                                                     "port": 443, "realIP": "192.0.2.1", "openedAtMs": epoch,
                                                     "sampledAtMs": epoch + index * 1_000, "upBytes": index * 20,
                                                     "downBytes": index * 30])
                if index == 1 { #expect(center.applications.first?.upload == 20) }
            }
            try emit(center, session, entries, ["event": "decision", "id": 6, "action": "reject", "reason": "rule"])
            try emit(center, session, entries, ["event": "origin", "id": 6, "host": "site.test", "port": 80])
            #expect(center.rows.count == 2 && center.summary.total.activeCount == 0)
            #expect(center.rows.first { $0.action == "direct" }?.realIP == "192.0.2.1")
            #expect(center.rows.first { $0.action == "reject" }?.entryID == nil)
            #expect(center.summary.total.upBytes == 40 && center.summary.total.downBytes == 60)
            center.endSession(session)
            try emit(center, session, entries, ["event": "decision", "id": 7, "action": "reject"])
            #expect(center.rows.count == 2)
        }
    }

    @Test func rollingWindowNeverSubtractsOrRecountsEvictedShortConnections() throws {
        try fixtures { entries, center in
            for batch in 1...6 {
                frame(entries[0], batch, closed: (0..<100).map { tunnel("\(batch)-\($0)", up: 1) })
                center.update(entries)
            }
            #expect(center.rows.count == 512)
            #expect(center.summary.total.upBytes == 600 && center.applications.first?.count == 600)
            #expect(CenterRow.isFakeAddress("::ffff:198.19.1.1"))
            #expect(!CenterRow.isFakeAddress("192.0.2.1"))
        }
    }
}
