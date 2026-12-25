import Foundation
import SwiftUI
import Testing
@testable import TwinFerry

@MainActor
struct LocalTunDNSTests {
    private let scope = LocalTunSettings(defaultEntry: "primary", fakeIP: true, domains: ["example.test"])

    private func fixtures(_ body: (ConfigStore, URL) async throws -> Void) async throws {
        let directory = FileManager.default.temporaryDirectory.appending(path: UUID().uuidString)
        try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: false)
        defer { try? FileManager.default.removeItem(at: directory) }
        try await body(ConfigStore(directory: directory), directory.appending(path: "dns-control.json"))
    }

    @Test func workspaceKeepsOnlyDNSPreferencesAndDetectsConcurrentChanges() async throws {
        try await fixtures { store, _ in
            let initial = try LocalTunDNSSettings.load(from: store)
            #expect(initial.mode == .local && initial.ttl == 30)
            let custom = LocalTunDNSSettings(
                mode: .proxy, upstreams: ["192.0.2.1", "2001:db8::1"], exclude: ["printer.example.test"],
                rules: [.init(suffix: "printer.example.test", mode: .local),
                        .init(suffix: "example.test", mode: .custom)], ttl: 75, poolSize: 512
            )
            try custom.save(to: store, replacing: initial, scope: scope)
            let reopened = ConfigStore(directory: store.directory)
            #expect(try LocalTunDNSSettings.load(from: reopened) == custom)
            #expect(try LocalTunSettings.load(from: reopened) == LocalTunSettings())
            #expect(throws: ConfigStoreError.conflict) {
                try initial.save(to: store, replacing: initial, scope: scope)
            }
            #expect(try LocalTunDNSSettings.load(from: reopened) == custom)
            #expect(try LocalTunDNSSettings.load(from: store.child(id: UUID())) == initial)
        }
    }

    @Test func invalidSettingsFailBeforePublishing() async throws {
        try await fixtures { store, _ in
            let initial = LocalTunDNSSettings()
            func rejects(_ candidate: LocalTunDNSSettings) throws {
                #expect(throws: CaptureFailure.self) {
                    try candidate.save(to: store, replacing: initial, scope: scope)
                }
                #expect(try LocalTunDNSSettings.load(from: store) == initial)
            }
            for server in ["127.0.0.1", "0.0.0.0", "169.254.1.1", "198.19.0.34", "localhost",
                           "::", "::1", "fe80::17", "ff02::1", "::ffff:127.0.0.1", "fd7a:7477:696e::1"] {
                try rejects(.init(mode: .custom, upstreams: [server]))
            }
            try rejects(.init(mode: .custom))
            try rejects(.init(rules: [.init(suffix: "example.test", mode: .custom)]))
            try rejects(.init(exclude: ["EXAMPLE.TEST"]))
            try rejects(.init(upstreams: ["2001:db8::1", "2001:db8:0::1"]))
            try rejects(.init(rules: [.init(suffix: "sub.example.test"), .init(suffix: "SUB.EXAMPLE.TEST")]))
            try rejects(.init(ttl: 4))
            try rejects(.init(ttl: 3601))
            try rejects(.init(poolSize: 255))
            try rejects(.init(poolSize: 65533))
            #expect(throws: CaptureFailure.self) {
                try LocalTunDNSSettings(upstreams: ["2001:db8::53"])
                    .validate(domains: [], networks: ["2001:db8:0::53/128"])
            }
            #expect(throws: CaptureFailure.self) {
                try LocalTunDNSSettings(exclude: ["example.test"])
                    .validate(domains: ["site.example.test"], networks: [])
            }
        }
    }

    @Test func anUnreadableWorkspaceCanBeResetWithoutOverwritingAnotherRepair() async throws {
        try await fixtures { store, _ in
            let file = store.directory.appending(path: "local-tun-dns.json")
            try Data("invalid".utf8).write(to: file)
            #expect(throws: ConfigStoreError.invalid) { try LocalTunDNSSettings.load(from: store) }
            try LocalTunDNSSettings.resetInvalid(in: store)
            let repaired = LocalTunDNSSettings(mode: .proxy)
            try repaired.save(to: store, replacing: LocalTunDNSSettings(), scope: scope)
            #expect(throws: ConfigStoreError.conflict) { try LocalTunDNSSettings.resetInvalid(in: store) }
            #expect(try LocalTunDNSSettings.load(from: store) == repaired)
        }
    }

    private func command(_ file: URL, action: String, offset: Int) throws -> Int {
        let raw = try Data(contentsOf: file)
        let object = try #require(JSONSerialization.jsonObject(with: raw) as? [String: Any])
        #expect(Set(object.keys) == ["serial", "action", "offset"])
        #expect(object["action"] as? String == action)
        #expect(object["offset"] as? Int == offset)
        return try #require(object["serial"] as? Int)
    }

    private func reply(_ serial: Int, address: String = "198.18.0.55") throws -> Data {
        try JSONSerialization.data(withJSONObject: [
            "event": "dnsCache", "id": 0, "serial": serial, "cleared": false, "offset": 32, "total": 33,
            "entries": [["host": "alpha.test", "ip": address, "ttl": 21]]
        ])
    }

    @Test func pagingClearingAndReattachingDiscardUnrelatedReplies() async throws {
        try await fixtures { _, file in
            let cache = LocalTunDNSCache()
            cache.refresh()
            #expect(!FileManager.default.fileExists(atPath: file.path))
            cache.attach(to: file)
            cache.refresh(offset: 32)
            let serial = try command(file, action: "list", offset: 32)
            let frame = try reply(serial)
            cache.receive(data: try reply(serial + 1))
            #expect(cache.busy && cache.page == nil)
            cache.receive(data: frame)
            #expect(cache.page?.entries.first?.host == "alpha.test")
            #expect(cache.page?.total == 33)
            cache.clear()
            let next = try command(file, action: "clear", offset: 0)
            cache.receive(data: frame)
            #expect(cache.busy && cache.page?.cleared == false)
            cache.hide()
            cache.refresh()
            #expect(cache.page == nil && cache.busy)
            #expect(try command(file, action: "clear", offset: 0) == next)
            let cleared = try JSONSerialization.data(withJSONObject: [
                "event": "dnsCache", "id": 0, "serial": next, "cleared": true, "offset": 0, "total": 0, "entries": []
            ])
            cache.receive(data: cleared)
            #expect(cache.page?.cleared == true && cache.page?.entries.isEmpty == true)
            cache.refresh(offset: 32)
            let stale = try command(file, action: "list", offset: 32)
            cache.detach()
            cache.attach(to: file)
            cache.refresh(offset: 32)
            cache.receive(data: try reply(stale))
            #expect(cache.page == nil && cache.busy)
            let current = try command(file, action: "list", offset: 32)
            cache.receive(data: try reply(current, address: "203.0.113.1"))
            #expect(cache.page == nil && cache.issue != nil)
            cache.detach()
            #expect(!cache.busy && !cache.attached && cache.issue == nil)
        }
    }

    @Test func mountedCacheAndNodeExchangePrivateRequestsForBothFamilies() async throws {
        try await fixtures { store, file in
            let model = AppModel(store: store, control: SimulatedControl())
            let cache = LocalTunDNSCache()
            let view = MountedConsole(model, content: LocalTunDNSCacheView(cache: cache))
            defer { view.unmount() }
            #expect(!view.enabled("刷新缓存"))
            cache.attach(to: file)
            try await view.waitUntil { view.enabled("刷新缓存") }
            try #require(view.button("刷新缓存")?.accessibilityPerformPress?() == true)
            try await view.waitUntil { cache.busy }
            _ = try command(file, action: "list", offset: 0)
            let page = try await Self.fixturePage(file: file)
            cache.receive(data: page)
            try await view.waitUntil { view.labels.contains("alpha.test") }
            let entries = try #require(cache.page?.entries)
            #expect(entries.count == 2 && entries.allSatisfy { $0.ttl == 81 })
            #expect(entries.first?.ip.hasPrefix("198.") == true)
            #expect(entries.last?.ip.hasPrefix("fd7a:7477:696e:") == true)
            cache.clear()
            let cleared = try await Self.fixturePage(file: file)
            cache.receive(data: cleared)
            try await view.waitUntil { view.enabled("刷新缓存") && !view.labels.contains("alpha.test") }
            #expect(cache.page?.cleared == true && cache.page?.total == 0)
            cache.detach()
            try await view.waitUntil { !view.enabled("刷新缓存") }
        }
    }

    // Only synthetic DNS questions on a private pipe; no resolver or interface is used.
    private nonisolated static func fixturePage(file: URL) async throws -> Data {
        let env = ProcessInfo.processInfo.environment
        let config = LocalTunDNSSettings(mode: .proxy, ttl: 81, poolSize: 256)
        let encoded = String(decoding: try JSONEncoder().encode(config), as: UTF8.self)
        let runtime = RuntimeConfig(nodePath: try #require(env["SIMPLE_TUNNEL_TEST_NODE"]),
                                    projectPath: try #require(env["SIMPLE_TUNNEL_FIXTURE_ROOT"]))
        let programs = LocalTunPrograms(runtime)
        let script = #"""
        const { createNames } = require('./names.js');
        const { dnsCommands } = require('./dns-cache.js');
        const config = { fakeIP: true, domains: ['alpha.test'], dns: JSON.parse(process.argv[2]) };
        const names = createNames(config, { now: () => 0, resolve: () => { throw Error('unexpected lookup'); } });
        (async () => {
          for (const type of ['0001', '001c']) {
            await names.query(Buffer.from('00000100000100000000000005616c706861047465737400' + type + '0001', 'hex'));
          }
          const limit = setTimeout(() => process.exit(1), 3000);
          const stop = dnsCommands(process.argv[1], names, result => {
            stop(); clearTimeout(limit); console.log(JSON.stringify(result));
          });
        })();
        """#
        let child = Process()
        let pipe = Pipe()
        child.executableURL = programs.node
        child.currentDirectoryURL = programs.policy.deletingLastPathComponent()
        child.environment = programs.environment
        child.arguments = ["-e", script, file.path, encoded]
        child.standardOutput = pipe
        try child.run()
        let output = try pipe.fileHandleForReading.readToEnd() ?? Data()
        child.waitUntilExit()
        try #require(child.terminationStatus == 0)
        return output
    }
}
