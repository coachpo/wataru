import Foundation
import SwiftUI
import Testing
@testable import Wataru

struct PolicyTests {
    private func configured() -> Configuration {
        var config = Configuration()
        config.upsert(Endpoint(id: "e", name: "测试出口", serverName: "exit.test", tokenFile: "/fixture/test.token"))
        config.upsert(Route(id: "a", name: "线路 A", endpointID: "e", dialPort: "57725"))
        config.upsert(Route(id: "b", name: "线路 B", endpointID: "e", transport: .cloudflare, hostname: "edge.test"))
        return config
    }

    @Test func profileImportIsOrderedAndDoesNotCarryLocalCredentialsOrCaptureState() throws {
        let config = configured()
        var draft = config.policy
        #expect(draft.mode == .smart)
        #expect(draft.unknownAction == .auto)
        #expect(draft.defaultAction == .proxy)
        let first = PolicyRule(id: "1", type: .app, value: "test.client", endpointID: "e", routeID: "b")
        var second = PolicyRule(id: "2", type: .suffix, value: "example.test", action: .direct)
        draft.insertOrReplace(second)
        draft.insertOrReplace(first)
        second.enabled = false
        draft.insertOrReplace(second)
        #expect(draft.rules == [first, second])
        let data = try draft.data()
        let object = try #require(JSONSerialization.jsonObject(with: data) as? [String: Any])
        #expect(Set(object.keys) == ["mode", "defaultAction", "unknownAction", "rules"])
        let supported = try PolicyProfile.read(from: data)
        #expect(supported == draft)
        #expect(supported.references(route: config.routes[1]))
        #expect(supported.references(endpoint: config.endpoints[0]))
        #expect(supported.referenceError(in: config) == nil)
        var updated = config
        updated.policy = supported
        #expect(updated.launchConfig?.configuration.policy == supported)
        let malformed = try PolicyProfile(rules: [first, first]).data()
        #expect(throws: DesktopError.self) { try PolicyProfile.read(from: malformed) }
        #expect(throws: DecodingError.self) { try PolicyProfile.read(from: Data("{}".utf8)) }
    }

    @Test func importedRuleWithUnknownOrMismatchedRouteCannotUseAnotherExit() {
        var config = configured()
        config.upsert(Endpoint(id: "other", name: "不同出口"))
        var rule = PolicyRule(type: .domain, value: "example.test", action: .proxy, endpointID: "other", routeID: "b")
        #expect(rule.referenceError(in: config) != nil)
        rule.endpointID = "e"
        rule.routeID = "missing"
        #expect(rule.referenceError(in: config) != nil)
        config.policy.rules = [rule]
        #expect(config.launchConfig == nil)
    }

    @Test func resolversAreAddressesOnly() throws {
        var config = configured()
        var draft = ResolverDraft(config.dnsServers)
        draft.text = "192.0.2.1，2001:db8::1"
        #expect(draft.error == nil && draft.servers == ["192.0.2.1", "2001:db8::1"])
        config.dnsServers = draft.servers
        #expect(config.launchConfig?.configuration.dnsServers == ["192.0.2.1", "2001:db8::1"])
        draft.text = "resolver.test, 2001:db8::1"
        #expect(draft.error != nil)
        config.dnsServers = draft.servers
        #expect(config.launchConfig == nil && config.errors["dnsServers"] != nil)
    }

    @Test func rejectRulesNeverNameAnExit() throws {
        let config = configured()
        var rule = PolicyRule(value: "blocked.test", action: .reject)
        #expect(rule.referenceError(in: config) == nil && rule.destination(in: config) == "拒绝")
        rule.endpointID = "e"
        #expect(rule.referenceError(in: config)?.contains("拒绝规则") == true)
        let forced = PolicyRule(value: "forced.test", action: .proxy)
        #expect(forced.destination(in: config) == "默认出口")
    }

    @Test func observedRouteIsIndependentOfSelectedRouteAndComponentReadiness() throws {
        let raw = #"""
        {"seq":1,"sampleTimeMs":100,"upBytes":1220,"downBytes":45,"activeCount":1,
         "tunnels":[{"tunnelID":"t","protocol":"UDP","host":"2001:db8::1","port":443,
           "openedAt":"2026-03-01T04:05:06.789Z","elapsedMs":75,"openMs":16,"phase":"forwarding",
           "upBytes":1220,"downBytes":45,"app":"app.test","capture":"transparent","action":"proxy",
           "reason":"规则命中","endpointID":"e","routeID":"b"}],
         "routes":[{"id":"a","kind":"tcp","state":"ready","endpointID":"e"},
                   {"id":"b","kind":"cloudflare","state":"ready","endpointID":"e","stage":"AUTH",
                    "checkedAt":"2026-03-01T04:05:06.789Z","healthy":true,"latencyMs":16}],
         "activeRouteID":"b","routePolicy":"preferCloudflare","networkID":"wifi/network1",
         "directUpBytes":0,"directDownBytes":0,"proxyUpBytes":1220,"proxyDownBytes":45}
        """#
        let config = configured()
        let metrics = try JSONDecoder().decode(Metrics.self, from: Data(raw.utf8))
        #expect(metrics.routes?.first?.summary == "未检查")
        #expect(metrics.routes?.last?.summary.contains("客户端认证 · 通过") == true)
        #expect(metrics.routingTitle == "Wi-Fi · Cloudflare 优先")
        #expect(metrics.directUpBytes == 0 && metrics.proxyUpBytes == 1220)
        let row = try #require(metrics.tunnels.first)
        #expect(row.captureLabel == "透明代理")
        #expect(config.selectedRouteID == "a")
        #expect(row.pathLabel(config) == "代理 · 测试出口 · 线路 B")
        #expect(row.ruleLabel(config) == "规则命中")
        #expect(ConnectionFilter(method: "UDP", search: "app.test", action: "proxy").apply([row]) == [row])
        #expect(ConnectionFilter(search: "命中", action: "direct").apply([row]).isEmpty)
        let old = TunnelRow(tunnelID: "old", protocol: "HTTP", host: "example.test", port: 80, openedAt: "",
                            elapsedMs: 1, openMs: 1, phase: "forwarding", upBytes: 0, downBytes: 0)
        #expect(old.actionLabel == "未知" && old.captureLabel == "未知" && old.pathLabel(config) == "未知")
    }

    @Test func promoteOnlyObservedActionsAndPreserveTargetType() throws {
        for host in ["192.0.2.1", "2001:db8::1", "www.example.test"] {
            let item = LearnedPath(host: host, port: 443, action: "proxy", networkID: "n",
                                   expiresAt: "2026-03-01T04:05:06.789Z")
            let rule = try #require(item.rule)
            #expect(rule.value == host)
            #expect(rule.type == (host.hasSuffix(".test") ? .domain : .ip))
            #expect(rule.action == .proxy && rule.routeID == nil)
        }
        let unknown = LearnedPath(host: "example.test", port: 443, action: "unknown", networkID: "n", expiresAt: "")
        #expect(unknown.rule == nil)
    }

    @Test func closedConnectionCanSeedAnExactRuleWithoutLeakingEventFields() throws {
        let raw = #"""
        {"supervisorID":"supervisor","seq":9,"at":"2026-03-01T04:05:06.789Z","source":"client",
         "level":"INFO","kind":"tunnel.closed","message":"real user message","tunnelID":"t",
         "target":"[2001:db8::7]:443","protocol":"TCP","capture":"transparent","action":"direct",
         "reason":"rule-private-match","app":"private.application","ruleID":"private-rule"}
        """#
        var event = try JSONDecoder().decode(LogEvent.self, from: Data(raw.utf8))
        let rule = try #require(event.targetRule)
        #expect(rule.type == .ip && rule.value == "2001:db8::7" && rule.action == .direct)
        #expect(LogFilter(search: "private.application").apply([event]) == [event])
        #expect(!event.redactedSummary.contains("private") && !event.redactedSummary.contains("2001:db8"))
        event.capture = "manual"
        #expect(event.targetRule == nil)
        event.protocol = "UDP"
        event.stage = "DNS"
        event.code = "ERR_TARGET_DNS"
        #expect(event.redactedSummary.contains("UDP · DNS · ERR_TARGET_DNS"))
        #expect(event.displayMessage.contains("解析"))
        event.stage = "RESPONSE"
        event.code = "ERR_PACKET_CANCELLED"
        #expect(event.redactedSummary.contains("ERR_PACKET_CANCELLED"))
        #expect(event.displayMessage.contains("取消"))
    }

    @MainActor
    @Test(.enabled(if: TestCore.isAvailable))
    func connectionSeedStaysInDraftUntilSavedByTheNativeEditor() async throws {
        let directory = FileManager.default.temporaryDirectory.appending(path: UUID().uuidString)
        defer { try? FileManager.default.removeItem(at: directory) }
        let store = ConfigStore(directory: directory, runtime: .init(corePath: try TestCore.path()))
        let config = configured()
        _ = try store.save(ConfigRecord(current: config))
        let model = AppModel(store: store)
        model.snapshot = ServiceSnapshot(state: .absent)
        let seed = PolicyRule.target("www.example.test", action: .proxy)
        model.navigate(.policy) { model.policySeed = seed }
        let ui = MountedConsole(model, content: PolicyView())
        defer { ui.unmount(); model.toastTimer?.cancel() }
        try await ui.waitUntil { model.dirty && ui.enabled("保存更改") }
        #expect(model.policySeed == nil)
        #expect(try store.load().current.policy.rules.isEmpty)
        let save = try #require(ui.button("保存更改"))
        try #require(save.accessibilityPerformPress?() == true)
        try await ui.waitUntil { !model.dirty }
        #expect(try store.load().current.policy.rules == [seed])
        #expect(model.snapshot.state == .absent && model.config.capture.mode == .manual)
    }

    @MainActor
    @Test func switchingFromMenuRespectsPendingDraftAndFixedMapping() async throws {
        try await LifecycleTests().withFixture { model, control in
            var config = model.config
            config.proxy.fixedTarget = "127.0.0.1:8080"
            model.apply(config)
            model.chooseCapture(.transparent)
            #expect(model.config.capture.mode == .manual)
            model.dirty = true
            model.changeNetworkSettings { $0.routePolicy = .locked }
            #expect(model.confirmation != nil)
            #expect(model.config.routePolicy == .automatic)
            try await LifecycleTests().confirm(model)
            #expect(model.config.routePolicy == .locked)
            #expect(try model.store.load().current.routePolicy == .locked)
            #expect(!control.actions.contains(.start))
        }
    }

    @MainActor
    @Test(.enabled(if: TestCore.isAvailable))
    func nativePreviewUsesTheCoreEngineWithoutActivatingCapture() async throws {
        let directory = FileManager.default.temporaryDirectory.appending(path: UUID().uuidString)
        defer { try? FileManager.default.removeItem(at: directory) }
        let store = ConfigStore(directory: directory, runtime: .init(corePath: try TestCore.path()))
        let model = AppModel(store: store)
        var config = configured()
        config.runtime = store.runtime
        config.policy = PolicyProfile(mode: .custom, defaultAction: .direct, rules: [
            .init(id: "app", type: .app, value: "app.test", action: .proxy, endpointID: "e", routeID: "b"),
            .init(id: "broad", type: .suffix, value: "example.test", action: .direct),
            .init(id: "exact", type: .domain, value: "www.example.test", action: .proxy),
        ])
        let result = try await model.preview(config, host: "www.example.test", app: "app.test")
        #expect(!result.version.isEmpty && !result.conflicts.isEmpty)
        #expect(result.decision?.ruleID == "app" && result.decision?.action == .proxy)
        #expect(result.decision?.routeIDs == ["b"] && result.decision?.endpointID == "e")
        let unowned = try await model.preview(config, host: "www.example.test", app: nil)
        #expect(unowned.decision?.ruleID == "broad" && unowned.decision?.action == .direct)

        // 预览使用整份配置：默认出口改变后，没有指定出口的结论随之改变，明确的规则不变。
        config.policy = PolicyProfile(mode: .proxy, rules: [
            .init(id: "block", type: .domain, value: "blocked.test", action: .reject),
            .init(id: "force", type: .domain, value: "forced.test", action: .proxy, endpointID: "e"),
        ])
        #expect(try await model.preview(config, host: "plain.test", app: nil).decision?.routeIDs == ["a", "b"])
        config.choose(.local)
        #expect(try await model.preview(config, host: "plain.test", app: nil).decision?.action == .direct)
        #expect(try await model.preview(config, host: "blocked.test", app: nil).decision?.action == .reject)
        let forced = try await model.preview(config, host: "forced.test", app: nil).decision
        #expect(forced?.action == .proxy && forced?.endpointID == "e")
        #expect(model.snapshot.instance == nil)
        #expect(!FileManager.default.fileExists(atPath: store.stateDirectory.appending(path: "client.pid").path))
        #expect(try store.load().version == nil)
    }
}
