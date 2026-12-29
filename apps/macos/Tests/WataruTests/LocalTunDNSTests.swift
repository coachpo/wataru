import Foundation
import Network
import SwiftUI
import Testing
@testable import Wataru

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
                           "::", "::1", "fe80::17", "ff02::1", "::ffff:127.0.0.1", "fd7a:7761:7461:7275::1"] {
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

    @Test func mountedCacheAndCoreExchangePrivateRequestsForBothFamilies() async throws {
        let directory = FileManager.default.temporaryDirectory.appending(path: UUID().uuidString)
        defer { try? FileManager.default.removeItem(at: directory) }
        let store = ConfigStore(directory: directory, runtime: RuntimeConfig(corePath: try TestCore.path()))
        let settings = LocalTunSettings(defaultEntry: "primary", fakeIP: true, domains: ["alpha.test"])
        try LocalTunDNSSettings(mode: .proxy, ttl: 81, poolSize: 256)
            .save(to: store, replacing: LocalTunDNSSettings(), scope: settings)
        let collection = EntryCollection(store: store) { AppModel(store: $0, control: SimulatedControl()) }
        defer { collection.endMonitoring() }
        let config = try LocalTunConfig(settings, in: collection, preview: true)
        let programs = LocalTunPrograms(store.runtime)
        // 只在测试持有的数据报套接字上提出合成的 DNS 问题，不使用系统的解析器或接口。
        let lease = try FixtureLease()
        let handle = try await Task.detached {
            try LocalTunHandle.prepare(config: config, programs: programs, uplink: lease.network) { lease }
        }.value
        defer { #expect(throws: Never.self) { try handle.close() } }

        let cache = LocalTunDNSCache()
        let view = MountedConsole(collection.primary, content: LocalTunDNSCacheView(cache: cache))
        defer { view.unmount() }
        #expect(!view.enabled("刷新缓存"))
        cache.attach(to: handle.files.dnsControl)
        try await view.waitUntil { view.enabled("刷新缓存") }
        let asked = ContinuousClock.now
        let v4 = try await Self.answer(1, from: lease.driver), v6 = try await Self.answer(28, from: lease.driver)
        #expect(v4.ttl == 81 && v6.ttl == 81)
        try #require(view.button("刷新缓存")?.accessibilityPerformPress?() == true)
        try await view.waitUntil { cache.busy }
        _ = try command(handle.files.dnsControl, action: "list", offset: 0)
        let page = try await Self.event(from: handle.worker.events)
        cache.receive(data: page)
        try await view.waitUntil { view.labels.contains("alpha.test") }
        let entries = try #require(cache.page?.entries)
        #expect(entries.count == 2 && entries.allSatisfy { $0.host == "alpha.test" })
        #expect(entries.first?.ip.hasPrefix("198.") == true)
        #expect(entries.last?.ip.hasPrefix("fd7a:7761:7461:7275:") == true)
        #expect(entries.first.flatMap { IPv4Address($0.ip) }?.rawValue == v4.address)
        #expect(entries.last.flatMap { IPv6Address($0.ip) }?.rawValue == v6.address)
        // 剩余秒数向上取整，只能少掉提问以来已经过去的整秒。
        let age = asked.duration(to: .now)
        #expect(entries.allSatisfy { $0.ttl <= 81 && .seconds(81 - $0.ttl) <= age })
        cache.clear()
        let cleared = try await Self.event(from: handle.worker.events)
        cache.receive(data: cleared)
        try await view.waitUntil { view.enabled("刷新缓存") && !view.labels.contains("alpha.test") }
        #expect(cache.page?.cleared == true && cache.page?.total == 0)
        cache.detach()
        try await view.waitUntil { !view.enabled("刷新缓存") }
    }

    private nonisolated static func ready(_ file: FileHandle) throws {
        var state = pollfd(fd: file.fileDescriptor, events: Int16(POLLIN), revents: 0)
        try #require(poll(&state, 1, 8000) == 1)
    }

    /// 协议栈的下一行输出。
    private nonisolated static func event(from output: FileHandle) async throws -> Data {
        try await Task.detached {
            var line = Data()
            while line.last != 10 {
                try ready(output)
                let chunk = output.availableData
                try #require(!chunk.isEmpty)
                line.append(chunk)
            }
            return line
        }.value
    }

    /// 从虚拟接口向本轮解析器查询 `alpha.test`，返回应答里的地址和有效期。
    private nonisolated static func answer(_ type: UInt8, from driver: FileHandle) async throws -> (address: Data, ttl: Int) {
        try await Task.detached {
            let name = [5] + Data("alpha".utf8) + [4] + Data("test".utf8) + [0]
            let question = Data([0, 77, 1, 0, 0, 1, 0, 0, 0, 0, 0, 0]) + name + [0, type, 0, 1]
            // IPv4 的 UDP 校验和可以省略，首部的不能。
            let datagram = Data([0xd7, 0x3c, 0, 53, 0, UInt8(8 + question.count), 0, 0]) + question
            let addresses = Data([10, 0, 0, 2, 198, 18, 0, 1])
            var header = Data([0x45, 0, 0, UInt8(20 + datagram.count), 0, 1, 0, 0, 64, 17, 0, 0]) + addresses
            let sum = stride(from: 0, to: header.count, by: 2).reduce(0) { $0 + (Int(header[$1]) << 8) + Int(header[$1 + 1]) }
            let checksum = ~UInt16((sum >> 16) + (sum & 0xffff))
            header.replaceSubrange(10..<12, with: [UInt8(checksum >> 8), UInt8(checksum & 0xff)])
            // 接口的每个包以地址族开头。
            try driver.write(contentsOf: Data([0, 0, 0, UInt8(AF_INET)]) + header + datagram)

            try ready(driver)
            let reply = driver.availableData
            let size = type == 1 ? 4 : 16
            try #require(reply.count == 32 + question.count + 12 + size)
            #expect(reply[16..<24] == addresses.suffix(4) + addresses.prefix(4))
            #expect(reply[24..<28] == Data([0, 53, 0xd7, 0x3c]) && reply[32..<34] == question.prefix(2))
            #expect(reply[38..<40] == Data([0, 1]))
            let ttl = reply.suffix(size + 6).prefix(4).reduce(0) { ($0 << 8) + Int($1) }
            return (Data(reply.suffix(size)), ttl)
        }.value
    }
}
