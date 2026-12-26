import Foundation
import SwiftUI
import Testing
@testable import TwinFerry

@MainActor
struct LocalTunSettingsTests {
    private func fixtures(_ body: (ConfigStore, EntryCollection) throws -> Void) throws {
        let directory = FileManager.default.temporaryDirectory.appending(path: UUID().uuidString)
        defer { try? FileManager.default.removeItem(at: directory) }
        let store = ConfigStore(directory: directory)
        for (index, destination) in [store, store.child(id: UUID())].enumerated() {
            let ep = Endpoint(name: "测试", serverName: "exit.test", tokenFile: "/fixture/unused")
            let route = Route(name: "已有映射", endpointID: ep.id, dialPort: String(31000 + index))
            var config = Configuration(proxy: ProxyConfig(listenPort: "0"), endpoints: [ep],
                                       routes: [route], selectedRouteID: route.id)
            config.policy.mode = .proxy
            config.routePolicy = .locked
            _ = try destination.save(ConfigRecord(current: config, configRevision: UUID().uuidString))
        }
        let collection = EntryCollection(store: store) { AppModel(store: $0, control: SimulatedControl()) }
        try #require(collection.entries.count == 2)
        for (index, entry) in collection.entries.enumerated() {
            let model = entry.model
            model.snapshot = ServiceSnapshot(state: .listening, supervisorID: UUID().uuidString,
                                             runID: UUID().uuidString, routeID: model.config.selectedRouteID,
                                             configRevision: model.record.configRevision,
                                             boundAddress: "127.0.0.1", boundPort: 37001 + index)
        }
        try body(store, collection)
    }

    @Test func dynamicListenersNotDialPortsAreResolvedByStableIdentity() throws {
        try fixtures { store, collection in
            let second = collection.entries[1].localTunID
            let group = LocalTunGroup(name: "顺序", mode: .fallback, members: [second, "primary"])
            let rule = LocalTunRule(type: .suffix, value: "site.test", entry: group.target)
            let settings = LocalTunSettings(defaultEntry: "direct", fakeIP: true, domains: ["site.test"],
                                            rules: [rule], groups: [group])
            let selected = try settings.resolve(in: collection)
            #expect(selected.count == 2)
            #expect(selected.contains(LocalTunEntry(id: "primary", port: 37001)))
            #expect(selected.contains(LocalTunEntry(id: second, port: 37002)))
            try settings.save(to: store, replacing: LocalTunSettings())
            let reopened = EntryCollection(store: store) { AppModel(store: $0, control: SimulatedControl()) }
            #expect(reopened.entries.map(\.localTunID) == ["primary", second])
            #expect(try LocalTunSettings.load(from: reopened.primary.store) == settings)
            let data = try settings.encoded()
            #expect(try LocalTunSettings.read(data) == settings)
            #expect(!String(decoding: data, as: UTF8.self).contains("/fixture/unused"))
            #expect(throws: ConfigStoreError.conflict) {
                try settings.save(to: store, replacing: LocalTunSettings())
            }
            collection.entries[1].model.snapshot.boundPort = 39222
            #expect(try settings.resolve(in: collection).contains(LocalTunEntry(id: second, port: 39222)))
        }
    }

    @Test func changedListenerOrPolicyCannotBorrowAnotherEntry() throws {
        try fixtures { _, collection in
            let selected = LocalTunSettings(defaultEntry: "primary", fakeIP: true, domains: ["site.test"])
            let model = collection.primary
            let original = model.snapshot
            model.snapshot.configRevision = UUID().uuidString
            #expect(throws: CaptureFailure.self) { try selected.resolve(in: collection) }
            model.snapshot = original
            model.snapshot.boundAddress = "0.0.0.0"
            #expect(throws: CaptureFailure.self) { try selected.resolve(in: collection) }
            model.snapshot = original
            model.record.current.routePolicy = .automatic
            #expect(throws: CaptureFailure.self) { try selected.resolve(in: collection) }
            model.record.current.routePolicy = .locked
            model.record.current.policy.mode = .smart
            #expect(throws: CaptureFailure.self) { try selected.resolve(in: collection) }
            model.record.current.policy.mode = .proxy
            model.record.current.capture.mode = .tun
            #expect(throws: CaptureFailure.self) { try selected.resolve(in: collection) }
            model.record.current.capture.mode = .manual
            model.record.current.proxy.fixedTarget = "host.test:80"
            #expect(throws: CaptureFailure.self) { try selected.resolve(in: collection) }
        }
    }

    @Test func missingGroupMemberIsNotAProxyOrAReasonToChooseDirect() throws {
        try fixtures { _, collection in
            let second = collection.entries[1]
            let group = LocalTunGroup(name: "顺序", mode: .fallback, members: [second.localTunID, "primary"])
            var settings = LocalTunSettings(defaultEntry: "direct", fakeIP: true, domains: ["example.test"], groups: [group])
            #expect(throws: CaptureFailure.self) { try settings.resolve(in: collection) }
            second.model.snapshot = ServiceSnapshot(state: .unknown)
            #expect(throws: CaptureFailure.self) { try settings.resolve(in: collection, additionalTargets: [group.target]) }
            second.model.snapshot = ServiceSnapshot(state: .absent)
            let resolved = try settings.resolve(in: collection, additionalTargets: ["reject", group.target])
            #expect(resolved == [LocalTunEntry(id: "primary", port: 37001)])
            settings.defaultEntry = second.localTunID
            #expect(throws: CaptureFailure.self) { try settings.resolve(in: collection, additionalTargets: [group.target]) }
            settings.defaultEntry = group.target
            collection.primary.snapshot = ServiceSnapshot(state: .absent)
            #expect(throws: CaptureFailure.self) { try settings.resolve(in: collection) }
        }
    }

    @Test func explicitAddressCaptureCannotUseAnOpaqueForwarder() throws {
        try fixtures { _, collection in
            var settings = LocalTunSettings(defaultEntry: "primary", networks: ["1.1.1.1/32"])
            let primary = collection.primary
            let other = collection.entries[1].model
            other.snapshot = ServiceSnapshot(state: .absent)
            for host in ["127.0.0.1", "localhost.", "::1", "::ffff:127.0.0.3", "0.0.0.0", "::", "example.test"] {
                primary.record.current.routes[0].dialHost = host
                #expect(!collection.exactIPReview.needsConfirmation)
                #expect(throws: CaptureFailure.self) { try settings.resolve(in: collection) }
                #expect(throws: CaptureFailure.self) {
                    try LocalTunConfig.exclusions(collection, domains: [], networks: settings.networks)
                }
            }
            primary.record.current.routes[0].dialHost = "192.0.2.21"
            #expect(throws: CaptureFailure.self) { try settings.resolve(in: collection) }
            let review = collection.exactIPReview
            #expect(review.needsConfirmation && review.detail.contains("192.0.2.21:31000"))
            try #require(collection.exactIPReview.confirmDirect(matching: review))
            let resolved = try settings.resolve(in: collection)
            #expect(resolved.count == 1)
            let outside = try LocalTunConfig.exclusions(collection, domains: [], networks: settings.networks)
            #expect(outside.contains("192.0.2.21"))
            primary.record.current.routes[0].dialPort = "31001"
            #expect(throws: CaptureFailure.self) { try settings.resolve(in: collection) }
            #expect(throws: CaptureFailure.self) {
                try LocalTunConfig.exclusions(collection, domains: [], networks: settings.networks, running: true)
            }
            primary.record.current.routes[0].dialHost = "2001:db8::1"
            let ipv6 = collection.exactIPReview
            try #require(collection.exactIPReview.confirmDirect(matching: ipv6))
            #expect(try settings.resolve(in: collection) == resolved)
            settings.networks = ["0.0.0.0/0"]
            #expect(throws: CaptureFailure.self) { try settings.validate() }
            settings.networks = ["::/0"]
            #expect(throws: CaptureFailure.self) { try settings.validate() }
        }
    }

    @Test(arguments: [LegacyRouteJSON.uuMapping, LegacyRouteJSON.cloudflareMapping])
    func legacyDialPointsRemainUsableForSplitDNSButNeverImplyKnownUpstreams(json: String) throws {
        try fixtures { _, collection in
            let primary = collection.primary
            let other = collection.entries[1].model
            let mapped = try JSONDecoder().decode(Route.self, from: Data(json.utf8))
            primary.record.current.routes[0].dialHost = "192.0.2.20"
            let previous = other.snapshot
            other.snapshot = ServiceSnapshot(state: .absent)
            let direct = collection.exactIPReview
            try #require(collection.exactIPReview.confirmDirect(matching: direct))
            other.record.current.routes[0].dialHost = mapped.dialHost
            other.record.current.routes[0].dialPort = mapped.dialPort
            other.snapshot = previous
            let split = LocalTunSettings(defaultEntry: collection.entries[1].localTunID, fakeIP: true,
                                         domains: ["app.test"])
            #expect(try split.resolve(in: collection).map(\.port) == [37002])
            #expect(try LocalTunConfig.exclusions(collection, domains: split.domains, networks: []).contains(mapped.dialHost))

            // 即使转发线路不在策略组内，或者业务选了全局直连，精确路由仍覆盖它的进程。
            var exact = LocalTunSettings(defaultEntry: "primary", networks: ["1.1.1.1/32"])
            #expect(throws: CaptureFailure.self) { try exact.resolve(in: collection) }
            exact.mode = .direct
            #expect(throws: CaptureFailure.self) { try exact.resolve(in: collection) }
            #expect(throws: CaptureFailure.self) {
                try LocalTunConfig.exclusions(collection, domains: [], networks: exact.networks)
            }
            other.snapshot = ServiceSnapshot(state: .absent)
            #expect(try exact.resolve(in: collection).isEmpty)
        }
    }

    @Test(arguments: ["serverName", "caFile", "tokenFile"])
    func confirmingADialPointDoesNotAuthorizeAReplacementIdentity(_ field: String) throws {
        try fixtures { _, collection in
            let primary = collection.primary
            collection.entries[1].model.snapshot = ServiceSnapshot(state: .absent)
            primary.record.current.routes[0].dialHost = "192.0.2.21"
            let settings = LocalTunSettings(defaultEntry: "primary", networks: ["1.1.1.1/32"])
            let initial = collection.exactIPReview
            #expect(initial.detail.contains("exit.test"))
            #expect(!initial.detail.contains("/fixture/unused"))
            try #require(collection.exactIPReview.confirmDirect(matching: initial))
            primary.record.current.endpoints[0].name = "新名称"
            primary.record.current.routes[0].name = "新线路名"
            let resolved = try settings.resolve(in: collection)
            #expect(resolved.map(\.id) == ["primary"])
            let original = primary.config
            var candidate = original
            switch field {
            case "serverName": candidate.endpoints[0].serverName = "another.test"
            case "caFile": candidate.endpoints[0].caFile = "/fixture/another.pem"
            default: candidate.endpoints[0].tokenFile = "/fixture/another.token"
            }
            var transparent = candidate
            transparent.capture.mode = .transparent
            #expect(primary.captureReview(for: transparent).needsConfirmation)
            primary.record.current = candidate
            #expect(throws: CaptureFailure.self) { try settings.resolve(in: collection) }
            primary.record.current = original
            #expect(throws: CaptureFailure.self) { try settings.resolve(in: collection) }
        }
    }

    @Test func exactIPConfirmationDoesNotOutliveTheDisplayedPeer() throws {
        try fixtures { _, collection in
            for entry in collection.entries { entry.model.record.current.routes[0].dialHost = "192.0.2.21" }
            let review = collection.exactIPReview
            try #require(review.needsConfirmation)
            let peer = collection.entries[1].model
            peer.snapshot.runID = UUID().uuidString
            #expect(!collection.exactIPReview.confirmDirect(matching: review))
            let later = collection.exactIPReview
            #expect(later.needsConfirmation)
            #expect(later.detail.contains("192.0.2.21:31000") && later.detail.contains("192.0.2.21:31001"))
            peer.snapshot = ServiceSnapshot(state: .unknown)
            #expect(collection.exactIPReview.blocker != nil)
            #expect(!collection.exactIPReview.needsConfirmation)
        }
    }

    @Test func importRejectsDisabledTargetsAndImplicitDirectFallback() throws {
        let group = LocalTunGroup(name: "仅代理", mode: .balance, members: ["primary"])
        var settings = LocalTunSettings(defaultEntry: group.target, fakeIP: true, domains: ["example.test"], groups: [group])
        for invalid in [["direct"], ["primary", "primary"], [group.target], []] {
            settings.groups[0].members = invalid
            let data = try JSONEncoder().encode(settings)
            #expect(throws: CaptureFailure.self) { try LocalTunSettings.read(data) }
        }
        settings.groups[0] = group
        settings.groups[0].enabled = false
        #expect(throws: CaptureFailure.self) { try settings.validate() }
        settings.defaultEntry = "primary"
        settings.rules = [LocalTunRule(value: "example.test", entry: group.target, enabled: false)]
        try settings.validate()
        settings.rules[0].enabled = true
        #expect(throws: CaptureFailure.self) { try settings.validate() }
        settings.rules[0].entry = "direct"
        try settings.validate()
        for invalid in [["*.example.test"], ["site.local"], ["1.2.3.4"], ["SITE.TEST", "site.test"]] {
            settings.domains = invalid
            #expect(throws: CaptureFailure.self) { try settings.validate() }
        }
    }

    @Test func remotePacketTunnelConfigurationKeepsItsMeaning() throws {
        let mode = try JSONDecoder().decode(CaptureMode.self, from: Data("\"tun\"".utf8))
        #expect(mode == .tun)
        #expect(mode.usesNetworkExtension)
        #expect(try JSONEncoder().encode(mode) == Data("\"tun\"".utf8))
    }

    @Test func stableGroupsAndRejectRulesRoundTripWithoutAcceptingAFutureFormat() throws {
        let group = LocalTunGroup(name: "稳定", mode: .stable, members: ["primary"])
        let rule = LocalTunRule(value: "denied.test", entry: "reject")
        var settings = LocalTunSettings(defaultEntry: group.target, fakeIP: true, domains: ["denied.test"],
                                        rules: [rule], groups: [group])
        let data = try settings.encoded()
        #expect(try LocalTunSettings.read(data) == settings)
        settings.version += 1
        let newer = try JSONEncoder().encode(settings)
        #expect(throws: CaptureFailure.self) { try LocalTunSettings.read(newer) }
    }

    @Test func presetReferencesSurviveExportButCannotOverrideGeneratedMembers() throws {
        try fixtures { _, collection in
            let target = RecommendedGroups.target(.stable)
            let settings = LocalTunSettings(defaultEntry: target, fakeIP: true, domains: ["example.test"])
            let restored = try LocalTunSettings.read(settings.encoded())
            #expect(restored.defaultEntry == target && restored.groups.isEmpty)
            var effective = restored
            effective.groups = collection.recommended.groups(in: collection)
            let resolved = try effective.resolve(in: collection)
            #expect(resolved.count == 2)
            #expect(throws: CaptureFailure.self) { try effective.encoded() }
            let forged = try JSONEncoder().encode(effective)
            #expect(throws: CaptureFailure.self) { try LocalTunSettings.read(forged) }
        }
    }

    @Test func reorderingGroupsInDraftKeepsTheDefaultBoundToItsID() async throws {
        let folder = FileManager.default.temporaryDirectory.appending(path: UUID().uuidString)
        defer { try? FileManager.default.removeItem(at: folder) }
        let collection = EntryCollection(store: ConfigStore(directory: folder)) {
            AppModel(store: $0, control: SimulatedControl())
        }
        let a = LocalTunGroup(name: "顺序", mode: .fallback, members: ["primary"])
        let b = LocalTunGroup(name: "平衡", mode: .balance, members: ["primary"])
        var draft = LocalTunSettings(defaultEntry: a.target, fakeIP: true, domains: ["example.test"], groups: [a, b])
        let binding = Binding(get: { draft }, set: { draft = $0 })
        let view = MountedConsole(collection.primary, content: LocalTunGroups(settings: binding, collection: collection))
        defer { view.unmount() }
        try await view.waitUntil { view.enabled("上移 平衡") }
        #expect(!view.enabled("上移 顺序"))
        try #require(view.button("上移 平衡")?.accessibilityPerformPress?() == true)
        try await view.waitUntil { draft.groups == [b, a] }
        #expect(draft.defaultEntry == a.target)
        #expect(try LocalTunSettings.load(from: collection.base).groups.isEmpty)
    }
}
