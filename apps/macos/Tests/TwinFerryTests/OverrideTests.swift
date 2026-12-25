import AppKit
import Testing
@testable import TwinFerry

@MainActor
struct OverrideTests {
    private func flow() -> CenterRow {
        CenterRow(id: "flow", entryID: "primary", host: "www.example.test", port: 443, ip: "198.18.0.4",
                  sourcePort: 51789, process: "Browser Helper", bundle: "test.browser.helper",
                  action: "proxy", capture: "localTun", method: "SOCKS5",
                  openedAt: .distantPast, sampledAt: .now)
    }

    @Test func seedsUseTheObservedIdentityAndDoNotSaveAFakeAddress() throws {
        var row = flow()
        let seed = try #require(CenterOverrideSeed(row: row))
        #expect(seed.host == row.host)
        #expect(seed.choices.map(\.id) == [.local(.domain), .local(.suffix), .local(.port),
                                           .local(.bundle), .local(.process)])
        #expect(!seed.choices.contains { $0.value == "198.18.0.4" })
        #expect(seed.choices.first { $0.id == .local(.port) }?.value == "443")
        #expect(seed.sourcePort == 51789)
        row.realIP = "192.0.2.7"
        let withIP = try #require(CenterOverrideSeed(row: row))
        #expect(withIP.choices.first { $0.id == .local(.cidr) }?.value == "192.0.2.7/32")
        row.realIP = "2001:db8::7"
        let v6 = try #require(CenterOverrideSeed(row: row))
        #expect(v6.choices.first { $0.id == .local(.cidr) }?.value == "2001:db8::7/128")
        let app = try #require(CenterOverrideSeed(app: CenterApp(row)))
        #expect(app.choices.map(\.id) == [.local(.bundle), .local(.process)])
        #expect(app.host == nil && app.port == nil)
        var unresolved = row
        unresolved.originStatus = "forwarder"
        let noOwner = try #require(CenterOverrideSeed(row: unresolved))
        #expect(noOwner.bundle == nil && noOwner.process == nil)
        unresolved.bundle = nil
        #expect(CenterOverrideSeed(app: CenterApp(unresolved)) == nil)

        row.capture = "manual"
        row.signingID = "unverified"
        row.ip = nil
        let ordinary = try #require(CenterOverrideSeed(row: row))
        #expect(ordinary.choices.map(\.id) == [.entry(.domain), .entry(.suffix), .entry(.ip), .entry(.cidr)])
        let future = try #require(CenterOverrideSeed(app: CenterApp(row)))
        #expect(future.isLocalTun && future.futureTunOnly)
        #expect(future.choices.map(\.id) == [.local(.bundle), .local(.process)])
        #expect(!future.choices.contains { $0.value == "unverified" })
        row.process = nil
        row.bundle = nil
        #expect(CenterOverrideSeed(app: CenterApp(row)) == nil)
        row.capture = "transparent"
        let signed = try #require(CenterOverrideSeed(app: CenterApp(row)))
        #expect(signed.choices.map(\.id) == [.entry(.app)])
        #expect(signed.choices.first?.value == row.signingID)
        row.capture = "tun"
        #expect(CenterOverrideSeed(row: row) == nil)
    }

    @Test func filteringPreservesPriorityAndShowsOnlyEnabledIdenticalConditionsAsShadowed() {
        let first = LocalTunRule(type: .domain, value: "site.test", entry: "direct", enabled: false)
        let second = LocalTunRule(type: .domain, value: "site.test", entry: "primary")
        let third = LocalTunRule(type: .domain, value: "site.test", entry: "reject")
        let rules = [first, second, third]
        let filter = LocalTunRuleFilter(search: "Reject", scope: .covered)
        let rows = filter.rows(rules) { $0 }
        #expect(rows.map(\.id) == [third.id])
        #expect(rows.first?.rank == 3)
        #expect(rows.first?.conflict?.contains("第 2 条") == true)
        let disabled = LocalTunRuleFilter(scope: .disabled).rows(rules) { $0 }
        #expect(disabled.map(\.id) == [first.id])
        #expect(disabled.first?.conflict == nil)
    }

    private func withFixture(_ body: (EntryCollection, LocalTunSettings) async throws -> Void) async throws {
        let root = try #require(ProcessInfo.processInfo.environment["SIMPLE_TUNNEL_FIXTURE_ROOT"])
        let node = try #require(ProcessInfo.processInfo.environment["SIMPLE_TUNNEL_TEST_NODE"])
        let directory = FileManager.default.temporaryDirectory.appending(path: UUID().uuidString)
        defer { try? FileManager.default.removeItem(at: directory) }
        let store = ConfigStore(directory: directory, runtime: .init(nodePath: node, projectPath: root))
        let ep = Endpoint(name: "测试", serverName: "exit.test", tokenFile: "/fixture/unused")
        let route = Route(name: "测试路径", endpointID: ep.id, dialPort: "38001")
        var config = Configuration(proxy: ProxyConfig(listenPort: "0"), endpoints: [ep],
                                   routes: [route], selectedRouteID: route.id)
        config.policy.mode = .proxy
        config.routePolicy = .locked
        _ = try store.save(ConfigRecord(current: config))
        let existing = LocalTunRule(type: .suffix, value: "example.test", entry: "direct")
        let settings = LocalTunSettings(defaultEntry: "primary", fakeIP: true,
                                        domains: ["example.test"], rules: [existing])
        try settings.save(to: store)
        let entries = EntryCollection(store: store)
        defer {
            entries.primary.toastTimer?.cancel()
            entries.endMonitoring()
        }
        entries.primary.snapshot = ServiceSnapshot(state: .absent)
        try await body(entries, settings)
    }

    @Test(.enabled(if: ProcessInfo.processInfo.environment["SIMPLE_TUNNEL_FIXTURE_ROOT"] != nil))
    func localPreviewExplainsCoverageAndRequiresConfirmationForPersistence() async throws {
        try await withFixture { entries, original in
            let row = flow()
            let seed = try #require(CenterOverrideSeed(row: row))
            let override = LocalTunRule(type: .suffix, value: "example.test", entry: "reject")
            let outside = try await CenterOverrideReview.local(override, original: original, seed: seed,
                                                                host: "other.test", port: 443, in: entries)
            #expect(!outside.matchesSample)
            #expect(outside.warnings.contains { $0.contains("不在本地 TUN") })
            let review = try await CenterOverrideReview.local(override, original: original, seed: seed,
                                                               host: row.host, port: row.port, in: entries)
            #expect(review.matchesSample)
            #expect(review.before?.contains("直连") == true)
            #expect(review.after.contains("拒绝连接"))
            #expect(review.warnings.contains { $0.contains("覆盖") })
            #expect(try LocalTunSettings.load(from: entries.base) == original)
            try await review.confirm(in: entries)
            let saved = try LocalTunSettings.load(from: entries.base)
            #expect(saved.rules == [override] + original.rules)
            #expect(saved.domains == original.domains)
            #expect(try entries.base.load().current.policy.rules.isEmpty)
            #expect(entries.subscriptions.sources.isEmpty)
            #expect(!entries.localTun.isRunning)
            await #expect(throws: ConfigStoreError.conflict) { try await outside.confirm(in: entries) }
            #expect(try LocalTunSettings.load(from: entries.base) == saved)
        }
    }

    @Test(.enabled(if: ProcessInfo.processInfo.environment["SIMPLE_TUNNEL_FIXTURE_ROOT"] != nil))
    func manualApplicationRequiresReviewAndExplicitlyTargetsFutureTunConnections() async throws {
        try await withFixture { entries, original in
            var row = flow()
            row.capture = "manual"
            let seed = try #require(CenterOverrideSeed(app: CenterApp(row)))
            var closed = false
            let sheet = CenterOverrideSheet(seed: seed, collection: entries) { closed = true }
            let ui = MountedConsole(entries.primary, content: sheet)
            defer { ui.unmount() }
            try await ui.waitUntil { ui.enabled("预览变更") }
            #expect(ui.button("仅为本地 TUN 保存") == nil)
            try #require(ui.button("预览变更")?.accessibilityPerformPress?() == true)
            try await ui.waitUntil { ui.enabled("仅为本地 TUN 保存") }
            #expect(try LocalTunSettings.load(from: entries.base) == original)
            try await ui.replace("example.test", with: "api.example.test")
            try await ui.waitUntil { ui.enabled("预览变更") }
            #expect(ui.button("仅为本地 TUN 保存") == nil)
            try #require(ui.button("预览变更")?.accessibilityPerformPress?() == true)
            try await ui.waitUntil { ui.enabled("仅为本地 TUN 保存") }
            try #require(ui.button("仅为本地 TUN 保存")?.accessibilityPerformPress?() == true)
            try await ui.waitUntil { closed }
            let saved = try LocalTunSettings.load(from: entries.base)
            #expect(saved.rules.first?.type == .bundle && saved.rules.first?.value == row.bundle)
            #expect(saved.rules.first?.entry == "primary")
            #expect(saved.domains == original.domains)
            #expect(try entries.base.load().current.policy.rules.isEmpty)
            #expect(!entries.localTun.isRunning)
        }
    }

    @Test(.enabled(if: ProcessInfo.processInfo.environment["SIMPLE_TUNNEL_FIXTURE_ROOT"] != nil))
    func ordinaryPreviewOnlyHandsOffADraftAndCannotRestartTheEntry() async throws {
        try await withFixture { entries, original in
            var row = flow()
            row.capture = "manual"
            row.ip = nil
            let seed = try #require(CenterOverrideSeed(row: row))
            let rule = PolicyRule(type: .domain, value: row.host, action: .direct)
            let review = try await CenterOverrideReview.entry(rule, seed: seed, in: entries)
            #expect(review.matchesSample)
            #expect(entries.primary.policySeed == nil)
            try await review.confirm(in: entries)
            #expect(entries.primary.policySeed == rule)
            #expect(entries.primary.page == .policy)
            #expect(try entries.base.load().current.policy.rules.isEmpty)
            #expect(try LocalTunSettings.load(from: entries.base) == original)
            #expect(entries.primary.snapshot.state == .absent)
        }
    }
}
