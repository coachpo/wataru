import SwiftUI
import Testing
@testable import TwinFerry

@MainActor
struct LocalTunRuleTests {
    private func withEntries(_ body: (EntryCollection) async throws -> Void) async throws {
        let directory = FileManager.default.temporaryDirectory.appending(path: UUID().uuidString)
        defer { try? FileManager.default.removeItem(at: directory) }
        let store = ConfigStore(directory: directory)
        _ = try store.save(ConfigRecord(current: Configuration(), entryName: "测试入口"))
        let collection = EntryCollection(store: store) { AppModel(store: $0, control: SimulatedControl()) }
        defer { collection.endMonitoring() }
        try await body(collection)
    }

    @Test func ruleValuesSurviveSaveInOrderAndInvalidValuesCannotBeReenabledLater() throws {
        let valid: [(LocalTunRuleKind, String)] = [
            (.domain, "api.example.test."), (.suffix, "example.test"), (.keyword, "example"),
            (.cidr, "2001:db8::/32"), (.cidr, "192.0.2.0/24"), (.ip, "2001:db8::a"),
            (.geoip, "cn"), (.geosite, "foreign"), (.port, "65535"), (.port, "1-443"),
            (.process, "Example Helper"), (.bundle, "org.example.app")
        ]
        let rules = valid.map { LocalTunRule(type: $0.0, value: $0.1, entry: "direct") }
        var config = LocalTunSettings(defaultEntry: "primary", fakeIP: true, domains: ["example.test"])
        for rule in rules.reversed() { config.insertOrReplace(rule) }
        #expect(config.rules == rules)
        var edited = rules[1]
        edited.enabled = false
        edited.entry = "primary"
        config.insertOrReplace(edited)
        let reopened = try LocalTunSettings.read(config.encoded())
        #expect(reopened.rules[1] == edited)
        #expect(reopened.rules.map(\.id) == rules.map(\.id))
        let invalid: [(LocalTunRuleKind, String)] = [
            (.port, "443-80"), (.port, "0"), (.port, "65536"), (.port, "80-"), (.port, "1-2-3"),
            (.port, "000443"), (.domain, "https://example.test/"), (.suffix, "*.test"), (.suffix, "a..b"),
            (.ip, "192.0.2.0/24"), (.ip, "fe80::1%lo0"), (.cidr, "192.0.2.2/33"),
            (.cidr, "2001:db8::/129"), (.cidr, "2001:db8::/"), (.cidr, "192.0.2.2/01"),
            (.geoip, "missing"), (.geosite, "other"), (.keyword, "\n"), (.process, " "), (.bundle, "")
        ]
        for (type, value) in invalid {
            let rule = LocalTunRule(type: type, value: value, entry: "primary", enabled: false)
            #expect(rule.validationError != nil, "\(type) \(value)")
            config.rules = [rule]
            #expect(throws: CaptureFailure.self) { try config.encoded() }
        }
    }

    @Test func rulePriorityCanBeChangedInTheMountedDraftWithoutChangingTheEntry() async throws {
        try await withEntries { collection in
            let first = LocalTunRule(type: .domain, value: "site.test", entry: "primary")
            let second = LocalTunRule(type: .port, value: "443", entry: "direct")
            var config = LocalTunSettings(defaultEntry: "primary", fakeIP: true, domains: ["site.test"],
                                          rules: [first, second])
            let draft = Binding(get: { config }, set: { config = $0 })
            let view = MountedConsole(collection.primary, content: LocalTunRulesSection(
                settings: draft, collection: collection
            ))
            defer { view.unmount() }
            try await view.waitUntil { view.enabled("上移 443") }
            #expect(!view.enabled("上移 site.test"))
            #expect(view.enabled("规则预览"))
            let up = try #require(view.button("上移 443"))
            try #require(up.accessibilityPerformPress?() == true)
            try await view.waitUntil { config.rules.first?.id == second.id }
            #expect(config.rules == [second, first])
            #expect(try LocalTunSettings.load(from: collection.base).rules.isEmpty)
            #expect(collection.primary.config.policy.rules.isEmpty)
        }
    }

    @Test func editingAPortRuleRejectsReversedRangesAndPreservesItsDestination() async throws {
        try await withEntries { collection in
            let rule = LocalTunRule(type: .port, value: "443", entry: "primary")
            let settings = LocalTunSettings(defaultEntry: "direct", rules: [rule])
            var received: LocalTunRule?
            let editor = LocalTunRuleEditor(rule: rule, settings: settings, collection: collection) { received = $0 }
            let view = MountedConsole(collection.primary, content: editor)
            defer { view.unmount() }
            try await view.waitUntil { view.input("443") != nil }
            try await view.replace("443", with: "9000-8000")
            try await view.waitUntil { view.input("9000-8000") != nil }
            #expect(!view.enabled("更新草稿"))
            #expect(received == nil)
            try await view.replace("9000-8000", with: "8000-9000")
            try await view.waitUntil { view.enabled("更新草稿") }
            try #require(view.button("更新草稿")?.accessibilityPerformPress?() == true)
            try await view.waitUntil { received != nil }
            var expected = rule
            expected.value = "8000-9000"
            #expect(received == expected)
        }
    }

    @Test func previewAndConfirmedConnectionsDoNotMisreportTheSelectedGroupOrMember() async throws {
        try await withEntries { collection in
            let group = LocalTunGroup(name: "测试组", members: ["primary"])
            let rule = LocalTunRule(type: .keyword, value: "example", entry: group.target)
            let config = LocalTunSettings(defaultEntry: "primary", rules: [rule], groups: [group])
            let proposed = LocalTunDecision(action: "proxy", ruleID: rule.id, entryID: "primary", reason: "rule")
            let preview = LocalTunDecisionSummary(proposed, settings: config, collection: collection, preview: true)
            #expect(preview.detail.contains(group.name))
            #expect(preview.detail.contains(rule.value))
            #expect(!preview.path.contains("测试入口"))
            let pending = LocalTunDecisionSummary(proposed, settings: config, collection: collection, preview: false)
            #expect(pending.path.contains("尚未确认"))
            for ok in [true, false] {
                let route = LocalTunDecision(action: "proxy", ruleID: rule.id, entryID: "primary", reason: "rule",
                                             success: ok, latencyMs: 42)
                let actual = LocalTunDecisionSummary(route, settings: config, collection: collection, preview: false)
                #expect(actual.failed == !ok)
                #expect(actual.path.contains("测试入口"))
                #expect(actual.path.contains(ok ? "成功" : "失败"))
                #expect(actual.detail.contains("42 ms"))
            }
            let missing = LocalTunDecision(action: "reject", reason: "owner_unknown")
            let reject = LocalTunDecisionSummary(missing, settings: config, collection: collection, preview: false)
            #expect(reject.failed && reject.detail.contains("来源应用未知"))
            #expect(!reject.path.contains("直连"))
            let source = LocalTunDecision(action: "proxy", ruleID: rule.id, entryID: "primary",
                                          reason: "rule", sourceID: "private-source-id")
            let subscribed = LocalTunDecisionSummary(source, settings: config, collection: collection, preview: false)
            #expect(subscribed.detail.contains("未知订阅"))
            #expect(!subscribed.detail.contains(rule.value) && !subscribed.detail.contains(group.name))
            #expect(!subscribed.detail.contains("private-source-id"))
            let ad = LocalTunDecision(action: "reject", ruleID: "recommended:ads",
                                      reason: "recommended", sourceID: "recommended")
            let blocked = LocalTunDecisionSummary(ad, settings: config, collection: collection, preview: true)
            #expect(blocked.detail.contains("广告拦截") && blocked.path.contains("拒绝"))
            var preset = config
            preset.rules[0].entry = RecommendedGroups.target(.auto)
            let dynamic = LocalTunDecisionSummary(proposed, settings: preset, collection: collection, preview: true)
            #expect(dynamic.detail.contains("推荐"))
            #expect(!dynamic.path.contains("测试入口"))
        }
    }
}
