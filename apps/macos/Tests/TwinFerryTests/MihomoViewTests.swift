import SwiftUI
import Testing
@testable import TwinFerry

@MainActor
struct MihomoViewTests {
    private func fixtures(_ body: (EntryCollection) async throws -> Void) async throws {
        let directory = FileManager.default.temporaryDirectory.appending(path: UUID().uuidString)
        defer { try? FileManager.default.removeItem(at: directory) }
        let store = ConfigStore(directory: directory)
        _ = try store.save(ConfigRecord(current: Configuration(), entryName: "测试入口"))
        let collection = EntryCollection(store: store) { AppModel(store: $0, control: SimulatedControl()) }
        defer { collection.endMonitoring() }
        try await body(collection)
    }

    @Test func switchingSourceAndFormatOnlySubmitsVisibleChoices() throws {
        var input = SubscriptionInput(SubscriptionDraft())
        input.draft.name = " 域名列表 "
        input.draft.allowResolve = true
        input.location = .url
        input.draft.url = "https://list.example.test/a?token=sample"
        let initial = try #require(input.candidate)
        #expect(initial.name == "域名列表")
        #expect(initial.allowResolve)
        #expect(initial.file == nil)
        #expect(input.automatic)
        #expect(initial.intervalMinutes == 1440)

        input.location = .file
        #expect(input.candidate == nil)
        let file = FileManager.default.temporaryDirectory.appending(path: "fixture.mrs")
        input.select(file)
        #expect(input.behaviors == [.domain, .ipcidr])
        let local = try #require(input.candidate)
        #expect(local.url.isEmpty)
        #expect(local.file == file)
        #expect(local.format == .mrs)
        #expect(local.behavior == .domain)
        #expect(!local.allowResolve)
        input.draft.behavior = .ipcidr
        input.draft.noResolve = true
        #expect(input.candidate?.noResolve == true)
        #expect(input.candidate?.allowResolve == false)

        input.location = .url
        input.format(.yaml)
        input.draft.behavior = .config
        let restored = try #require(input.candidate)
        #expect(restored == initial)
        input.format(.text)
        #expect(!input.behaviors.contains(.config))
        #expect(input.behaviors.contains(.classical))
    }

    @Test func invalidIntervalsAndAddressesCannotBeSubmitted() {
        var input = SubscriptionInput(SubscriptionDraft())
        input.draft.name = "示例"
        input.location = .url
        input.draft.url = "https://list.example.test/private-path?token=sample"
        #expect(SubscriptionInput.host(input.draft.url) == "list.example.test")
        input.automatic = true
        for invalid in ["", "-1", "0", "14", "43201", "1.5"] {
            input.minutes = invalid
            #expect(input.candidate == nil)
        }
        for valid in [15, 1440, 43200] {
            input.minutes = String(valid)
            #expect(input.candidate?.intervalMinutes == valid)
        }
        input.automatic = false
        #expect(input.candidate?.intervalMinutes == 0)
        for invalid in ["", "http://list.example.test", "https://example.test:4443/",
                        "file:///example", "https://user:token@example.test", "https://example.test/#secret"] {
            input.draft.url = invalid
            #expect(SubscriptionInput.host(invalid) == nil)
            #expect(input.candidate == nil)
        }
    }

    @Test func proxyDownloadNeedsExplicitApprovalBoundToTheChosenEntry() async throws {
        try await fixtures { collection in
            var input = SubscriptionInput(SubscriptionDraft(name: "网络列表", url: "https://list.example.test/a"))
            #expect(input.downloadIssue(in: collection) == nil)
            input.selectDownloadEntry("primary")
            #expect(input.candidate == nil)
            #expect(input.downloadIssue(in: collection) != nil)
            input.draft.approvedResolver = "cloudflare"
            let approved = try #require(input.candidate)
            #expect(approved.downloadEntry == "primary")
            #expect(approved.approvedResolver == "cloudflare")
            #expect(!approved.allowResolve)
            #expect(input.downloadIssue(in: collection) != nil)
            input.selectDownloadEntry(UUID().uuidString)
            #expect(input.candidate == nil)
            #expect(input.draft.approvedResolver == nil)
            #expect(input.downloadIssue(in: collection) != nil)
            input.selectDownloadEntry(nil)
            let direct = try #require(input.candidate)
            #expect(direct.downloadEntry == nil)
            #expect(direct.approvedResolver == nil)
            #expect(input.downloadIssue(in: collection) == nil)

            input.location = .file
            input.select(FileManager.default.temporaryDirectory.appending(path: "local.yml"))
            input.selectDownloadEntry("primary")
            #expect(input.candidate == nil)
            input.draft.behavior = .domain
            let offline = try #require(input.candidate)
            #expect(offline.downloadEntry == nil)
            #expect(offline.approvedResolver == nil)
        }
    }

    @Test func nestedProvidersRequireConsentAndDoNotDiscloseTheRequestURL() async throws {
        let url = SubscriptionProvider(name: "列表一", format: .yaml, behavior: .classical,
                                       url: "https://list.example.test/cache?token=sample",
                                       requiresConfirmation: true, inline: false)
        let file = SubscriptionProvider(name: "列表二", format: .mrs, behavior: .domain,
                                        url: nil, requiresConfirmation: true, inline: false)
        let embedded = SubscriptionProvider(name: "内置", format: .text, behavior: .ipcidr,
                                            url: nil, requiresConfirmation: false, inline: true)
        let providers = [url, file, embedded]
        var confirmation = SubscriptionReview()
        #expect(!confirmation.approvedAll(providers))
        confirmation.approved = [url.name, file.name]
        #expect(!confirmation.approvedAll(providers))
        confirmation.files[file.name] = FileManager.default.temporaryDirectory.appending(path: "fixture.mrs")
        #expect(!confirmation.approvedAll(providers))
        confirmation.approved = [url.name]
        #expect(confirmation.approvedAll(providers))
        confirmation.approved.remove(url.name)
        #expect(!confirmation.approvedAll(providers))
        try await fixtures { collection in
            let view = MountedConsole(collection.primary, content: SubscriptionProviderList(
                providers: providers, review: .constant(confirmation), choose: { _ in }
            ))
            defer { view.unmount() }
            try await view.waitUntil { view.labels.contains("list.example.test") }
            #expect(!view.labels.contains { $0.contains("token=") || $0.contains("cache?") })
            #expect(view.labels.contains(file.name))
            #expect(view.labels.contains(embedded.name))
        }
    }

    @Test func updatedPolicyNamesDoNotInheritAnUnrelatedLocalBinding() {
        let preview = SubscriptionPreview(
            draft: SubscriptionDraft(), providers: [],
            policies: ["保留", "新增", "DIRECT", "REJECT"], groups: [],
            mapping: ["保留": "primary", "旧名称": "direct", "REJECT": "primary"],
            oldCount: 1, newCount: 2, added: 1, removed: 0, orderChanged: false, ready: true
        )
        let review = SubscriptionReview(preview)
        #expect(review.mapping == ["保留": "primary", "DIRECT": "direct", "REJECT": "reject"])
    }

    @Test func namedMappingsMustRemainBoundToAnAvailableTarget() async throws {
        try await fixtures { collection in
            var review = SubscriptionReview()
            let group = LocalTunGroup(name: "测试组", mode: .balance, members: ["primary"])
            var settings = LocalTunSettings(defaultEntry: "primary", groups: [group])
            let policy = "外部策略"
            @MainActor func valid() -> Bool { review.valid(policy, in: collection, settings: settings) }
            #expect(!valid())
            review.mapping[policy] = "测试入口"
            #expect(!valid())
            review.mapping[policy] = group.target
            #expect(valid())
            settings.groups[0].enabled = false
            #expect(!valid())
            settings.groups[0] = LocalTunGroup(name: group.name, members: group.members)
            #expect(!valid())
            for target in ["direct", "reject", "primary"] {
                review.mapping[policy] = target
                #expect(valid())
            }

            review.mapping["DIRECT"] = "primary"
            review.mapping["REJECT"] = "direct"
            #expect(!review.valid("DIRECT", in: collection, settings: settings))
            #expect(!review.valid("REJECT", in: collection, settings: settings))
        }
    }

    @Test func emptyLibraryAndDraftRequireUserInputBeforeImport() async throws {
        try await fixtures { collection in
            let settings = LocalTunSettings()
            let list = MountedConsole(collection.primary, content: SubscriptionPanel(
                collection: collection, settings: settings
            ))
            let draft = MountedConsole(collection.primary, content: SubscriptionEditor(
                original: SubscriptionDraft(), checkNow: false, settings: settings, collection: collection,
                close: { Issue.record("尚未确认，不应关闭") }
            ).environment(collection.subscriptions))
            defer { list.unmount(); draft.unmount() }
            try await list.waitUntil { list.enabled("添加规则源…") }
            #expect(list.button("全部更新…") != nil)
            #expect(!list.enabled("全部更新…"))
            try await draft.waitUntil { draft.button("读取并预览") != nil }
            #expect(!draft.enabled("读取并预览"))
            #expect(collection.subscriptions.sources.isEmpty)
            #expect(collection.subscriptions.preview == nil)
        }
    }

    @Test func damagedArchiveIsNotPresentedAsAnEmptyEditableList() async throws {
        try await fixtures { collection in
            let store = collection.primary.store
            let path = SubscriptionStore.snapshotURL(store)
            try FileManager.default.createDirectory(at: path.deletingLastPathComponent(), withIntermediateDirectories: true)
            let broken = Data("{}".utf8)
            try broken.write(to: path)
            collection.subscriptions.activate(store)
            let view = MountedConsole(collection.primary, content: SubscriptionPanel(
                collection: collection, settings: LocalTunSettings()
            ))
            defer { view.unmount() }
            try await view.waitUntil { view.enabled("重新载入订阅") }
            #expect(!view.enabled("添加规则源…"))
            #expect(!view.labels.contains("尚未添加规则源"))
            #expect(try Data(contentsOf: path) == broken)
            try FileManager.default.removeItem(at: path)
            try #require(view.button("重新载入订阅")?.accessibilityPerformPress?() == true)
            try await view.waitUntil { view.enabled("添加规则源…") }
            #expect(!collection.subscriptions.loadFailed)
        }
    }

    @Test func mountedPreviewPublishesOnlyAfterExplicitConfirmation() async throws {
        try await fixtures { collection in
            let file = collection.primary.store.directory.appending(path: "source.yaml")
            try Data("rules:\n  - MATCH,REJECT\n".utf8).write(to: file)
            let tools = SubscriptionTools(
                download: { _ in throw SubscriptionFailure("不应发起下载") },
                parse: { bytes, format, behavior in
                    guard format == .yaml, behavior == .config,
                          String(decoding: bytes, as: UTF8.self).contains("MATCH,REJECT") else {
                        throw SubscriptionFailure("输入与选择的文件不符")
                    }
                    return ImportedRules(
                        rules: [.init(type: "MATCH", value: "", policy: "REJECT", noResolve: false, line: 2)],
                        providers: [], policies: ["REJECT"], groups: []
                    )
                },
                validate: { snapshot, _ in
                    guard snapshot.sources.first?.mapping == ["REJECT": "reject"] else {
                        throw SubscriptionFailure("拒绝动作丢失")
                    }
                }
            )
            let store = SubscriptionStore(tools: tools)
            store.activate(collection.primary.store)
            defer { store.deactivate() }
            var input = SubscriptionDraft()
            input.name = "本机文件"
            input.file = file
            input.intervalMinutes = 0
            var closed = false
            let view = MountedConsole(collection.primary, content: SubscriptionEditor(
                original: input, checkNow: false, settings: LocalTunSettings(), collection: collection,
                close: { closed = true }
            ).environment(store))
            defer { view.unmount() }
            try await view.waitUntil { view.enabled("读取并预览") }
            try #require(view.button("读取并预览")?.accessibilityPerformPress?() == true)
            try await view.waitUntil { view.enabled("确认并保存") }
            #expect(store.sources.isEmpty)
            #expect(!closed)
            #expect(store.preview?.newCount == 1)
            #expect(!FileManager.default.fileExists(atPath: SubscriptionStore.snapshotURL(collection.primary.store).path))
            try #require(view.button("确认并保存")?.accessibilityPerformPress?() == true)
            try await view.waitUntil { !store.busy && store.preview == nil && store.sources.count == 1 }
            #expect(store.sources.first?.mapping == ["REJECT": "reject"])
            #expect(closed)
            #expect(collection.primary.config.policy.rules.isEmpty)
            collection.subscriptions.activate(collection.primary.store)
            let list = MountedConsole(collection.primary, content: SubscriptionPanel(
                collection: collection, settings: LocalTunSettings()
            ))
            defer { list.unmount() }
            try await list.waitUntil { list.enabled("全部更新…") }
            #expect(list.labels.contains { $0.contains("source.yaml") })
            #expect(list.labels.contains { $0.contains("手动更新") })
        }
    }

    @Test func unapprovedNestedAddressBlocksDownloadAndCanBeDiscarded() async throws {
        try await fixtures { collection in
            let file = collection.primary.store.directory.appending(path: "nested.yaml")
            try Data("fixture".utf8).write(to: file)
            let tools = SubscriptionTools(
                download: { _ in
                    Issue.record("未确认新地址，不得发起下载")
                    throw SubscriptionFailure("不应发起下载")
                },
                parse: { _, _, _ in
                    ImportedRules(
                        rules: [.init(type: "RULE-SET", value: "Extra", policy: "Proxy", noResolve: true, line: 1)],
                        providers: [.init(name: "Extra", format: .text, behavior: .domain,
                                          url: "https://list.example.test/cache?token=sample", rules: nil)],
                        policies: ["Proxy"], groups: []
                    )
                },
                validate: { _, _ in Issue.record("未确认下载，不得发布") }
            )
            let store = SubscriptionStore(tools: tools)
            store.activate(collection.primary.store)
            defer { store.deactivate() }
            let input = SubscriptionDraft(name: "嵌套文件", file: file, intervalMinutes: 0)
            let view = MountedConsole(collection.primary, content: SubscriptionEditor(
                original: input, checkNow: false, settings: LocalTunSettings(), collection: collection,
                close: { Issue.record("尚未确认，不应关闭") }
            ).environment(store))
            defer { view.unmount() }
            try await view.waitUntil { view.enabled("读取并预览") }
            try #require(view.button("读取并预览")?.accessibilityPerformPress?() == true)
            try await view.waitUntil { view.enabled("返回编辑") }
            #expect(store.preview?.ready == false)
            #expect(view.button("读取已确认的规则集") != nil)
            #expect(!view.enabled("读取已确认的规则集"))
            #expect(!view.labels.contains { $0.contains("token=") })
            try #require(view.button("返回编辑")?.accessibilityPerformPress?() == true)
            try await view.waitUntil { view.enabled("读取并预览") }
            #expect(store.preview == nil)
            #expect(store.sources.isEmpty)
        }
    }
}
