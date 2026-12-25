import Foundation
import Testing
@testable import TwinFerry

private let feed = "https://feed.example/root?key=private-value"
private let child = "https://lists.example/data?key=private-value"

private func flat(_ names: [String], policy: String? = "Route", noResolve: Bool = false) -> ImportedRules {
    let rules = names.enumerated().map { index, name in
        SubscriptionRule(type: policy == nil ? "DOMAIN-SET" : "DOMAIN", value: name, policy: policy,
                         noResolve: noResolve, line: index + 1)
    }
    return ImportedRules(rules: rules, providers: [], policies: policy.map { [$0] } ?? [], groups: [])
}

private func nested(_ address: String?) -> ImportedRules {
    let provider = ImportedProvider(name: "Sites", format: .text, behavior: .domain, url: address, rules: nil)
    let rule = SubscriptionRule(type: "RULE-SET", value: provider.name, policy: "Route", noResolve: false, line: 12)
    return ImportedRules(rules: [rule], providers: [provider], policies: ["Route"], groups: [])
}

/// 代替远端及 Rust 语法层，匹配和参考目标校验仍由随包 Node 脚本执行。
private final class FeedFixture: @unchecked Sendable {
    private let lock = NSLock()
    private var data: [String: Data] = [:]
    private var calls: [SubscriptionDownloadRequest] = []
    private var headers: [String: String] = [:]
    var requested: [String] { lock.withLock { calls.map(\.url) } }
    var requests: [SubscriptionDownloadRequest] { lock.withLock { calls } }

    func set(_ address: String, _ rules: ImportedRules?, etag: String? = nil) throws {
        let value = try rules.map { try SubscriptionTools.encode($0) }
        lock.withLock {
            data[address] = value
            headers[address] = etag
        }
    }

    var tools: SubscriptionTools {
        var tools = SubscriptionTools.bundled(runtime: RuntimeConfig(
            nodePath: ProcessInfo.processInfo.environment["SIMPLE_TUNNEL_TEST_NODE"]!,
            projectPath: ProcessInfo.processInfo.environment["SIMPLE_TUNNEL_FIXTURE_ROOT"]!
        ))
        tools.download = { [self] request in
            try lock.withLock {
                calls.append(request)
                let address = request.url
                guard let response = data[address] else {
                    throw NSError(domain: address, code: 404, userInfo: [NSLocalizedDescriptionKey: address])
                }
                let cache = headers[address].map { SubscriptionValidator(etag: $0) }
                if let cache, request.cache == cache {
                    return SubscriptionDownloadResponse(cache: cache, notModified: true)
                }
                return SubscriptionDownloadResponse(data: response, cache: cache)
            }
        }
        tools.parse = { data, _, _ in try JSONDecoder().decode(ImportedRules.self, from: data) }
        return tools
    }
}

@MainActor
struct SubscriptionStoreTests {
    private func fixture(_ test: (SubscriptionStore, ConfigStore, FeedFixture) async throws -> Void) async throws {
        let fs = FileManager.default
        let folder = fs.temporaryDirectory.appending(path: UUID().uuidString)
        try fs.createDirectory(at: folder, withIntermediateDirectories: false)
        defer { try? fs.removeItem(at: folder) }
        let context = ConfigStore(directory: folder)
        let feed = FeedFixture()
        let store = SubscriptionStore(tools: feed.tools)
        store.availableTargets = { ["primary"] }
        store.activate(context)
        defer { store.deactivate() }
        try await test(store, context, feed)
    }

    @Test func nestedResourcesRequireExactApprovalBeforeNetworkAndMappingBeforeCommit() async throws {
        try await fixture { store, context, fixture in
            let draft = SubscriptionDraft(name: "Remote", url: feed, intervalMinutes: 15)
            try fixture.set(feed, nested(child))
            try fixture.set(child, flat(["one.example"], policy: nil))
            await store.prepare(draft)
            #expect(fixture.requested == [feed])
            #expect(store.preview?.ready == false)
            await store.resolveProviders(approved: [], files: [:])
            #expect(store.issue != nil)
            #expect(fixture.requested == [feed])
            await store.resolveProviders(approved: ["Sites"], files: [:])
            #expect(fixture.requested == [feed, child])
            #expect(store.preview?.ready == true)
            #expect(store.preview?.newCount == 2)
            let path = SubscriptionStore.snapshotURL(context)
            await store.apply(mapping: [:])
            #expect(!FileManager.default.fileExists(atPath: path.path))
            await store.apply(mapping: ["Route": UUID().uuidString])
            #expect(store.issue != nil)
            #expect(!FileManager.default.fileExists(atPath: path.path))
            await store.apply(mapping: ["Route": "primary"])
            #expect(store.issue == nil)
            let data = try Data(contentsOf: path)
            #expect(!String(decoding: data, as: UTF8.self).contains("private-value"))
            #expect(store.activeTargets == ["primary"])
            store.activate(context)
            #expect(store.sources.first?.mapping == ["Route": "primary"])
            await store.refresh(draft.id)
            #expect(store.preview?.ready == true)
            store.cancelPreview()
            let denied = child + "-other"
            try fixture.set(feed, nested(denied))
            let due = Date().addingTimeInterval(1000)
            await store.refreshDue(at: due)
            #expect(!fixture.requested.contains(denied))
            #expect(store.sources.first?.error != nil)
            #expect(try Data(contentsOf: path) == data)
            let requests = fixture.requested
            await store.refreshDue(at: due)
            #expect(fixture.requested == requests)
        }
    }

    @Test func periodicUpdatesKeepLastGoodVersionAndNeverAcceptNewActions() async throws {
        try await fixture { store, context, fixture in
            let draft = SubscriptionDraft(name: "Online", url: feed, intervalMinutes: 15)
            try fixture.set(feed, flat(["a.example", "b.example"]))
            await store.prepare(draft)
            await store.apply(mapping: ["Route": "primary"])
            let path = SubscriptionStore.snapshotURL(context)
            let old = try Data(contentsOf: path)
            let now = Date()
            var due = now.addingTimeInterval(1000)
            try fixture.set(feed, nil)
            await store.refreshDue(at: due)
            #expect(store.issue != nil)
            #expect(store.issue?.contains("private-value") == false)
            #expect(try Data(contentsOf: path) == old)
            try fixture.set(feed, flat(["c.example"], policy: "DIRECT"))
            due.addTimeInterval(1000)
            await store.refreshDue(at: due)
            #expect(store.issue?.contains("未确认") == true)
            #expect(try Data(contentsOf: path) == old)
            try fixture.set(feed, flat(["b.example", "a.example"]))
            await store.refresh(draft.id)
            #expect(store.preview?.orderChanged == true)
            #expect(store.preview?.added == 0 && store.preview?.removed == 0)
            store.cancelPreview()
            try fixture.set(feed, flat(["c.example"]))
            due.addTimeInterval(1000)
            await store.refreshDue(at: due)
            #expect(store.sources.first?.ruleCount == 1)
            #expect(store.sources.first?.canRollback == true)
            #expect(try Data(contentsOf: path) != old)
            store.activate(context)
            await store.rollback(draft.id)
            #expect(store.sources.first?.ruleCount == 2)
            let restored = try JSONDecoder().decode(SubscriptionSnapshot.self, from: Data(contentsOf: path))
            #expect(restored.sources.first?.rules.map(\.value) == ["a.example", "b.example"])
            #expect(restored.sources.first?.mapping == ["Route": "primary"])
            let last = fixture.requested
            let timestamp = store.sources.first?.updatedAt
            await store.setInterval(draft.id, minutes: 0)
            await store.refreshDue(at: .distantFuture)
            #expect(fixture.requested == last)
            #expect(store.sources.first?.draft.intervalMinutes == 0)
            #expect(store.sources.first?.updatedAt == timestamp)
            #expect(store.sources.first?.canRollback == true)
        }
    }

    @Test func noResolveAndLocalFileDoNotOverridePermissionsOrUseNestedPaths() async throws {
        try await fixture { store, context, fixture in
            let file = context.directory.appending(path: "chosen.txt")
            let payload = flat(["a.example"], policy: nil)
            try SubscriptionTools.encode(payload).write(to: file)
            let draft = SubscriptionDraft(name: "With file", url: feed)
            try fixture.set(feed, nested(nil))
            await store.prepare(draft)
            #expect(store.preview?.providers.first?.requiresConfirmation == true)
            let symlink = context.directory.appending(path: "link")
            try FileManager.default.createSymbolicLink(at: symlink, withDestinationURL: file)
            await store.resolveProviders(approved: [], files: ["Sites": symlink])
            #expect(store.issue != nil && store.preview?.ready == false)
            await store.resolveProviders(approved: [], files: ["Sites": file])
            await store.apply(mapping: ["Route": "primary"])
            #expect(store.issue == nil)
            let rule = SubscriptionRule(type: "IP-CIDR", value: "203.0.113.0/24", policy: nil, noResolve: false, line: 1)
            let set = ImportedRules(rules: [rule], providers: [], policies: [], groups: [])
            try SubscriptionTools.encode(set).write(to: file)
            var single = SubscriptionDraft(name: "Local", file: file, format: .text, behavior: .ipcidr)
            await store.prepare(single)
            await store.apply(mapping: ["payload": "reject"])
            #expect(store.issue?.contains("DNS") == true)
            #expect(store.sources.count == 1)
            store.cancelPreview()
            single.noResolve = true
            await store.prepare(single)
            await store.apply(mapping: ["payload": "reject"])
            #expect(store.issue == nil)
            #expect(store.sources.count == 2)
            #expect(fixture.requested == [feed])
        }
    }

    @Test func orderActivationStaleEditorsAndLiveTargetBoundary() async throws {
        try await fixture { store, context, fixture in
            let a = SubscriptionDraft(name: "One", url: feed)
            let b = SubscriptionDraft(name: "Two", url: child)
            try fixture.set(feed, flat(["one.example"], policy: "DIRECT"))
            try fixture.set(child, flat(["two.example"]))
            await store.prepare(a)
            await store.apply(mapping: ["DIRECT": "primary"])
            #expect(store.sources.isEmpty)
            await store.apply(mapping: ["DIRECT": "direct"])
            #expect(store.activeTargets.isEmpty)
            let stale = SubscriptionStore(tools: fixture.tools)
            stale.availableTargets = { ["primary"] }
            stale.activate(context)
            defer { stale.deactivate() }
            await store.prepare(b)
            store.activeTargetsConstraint = []
            await store.apply(mapping: ["Route": "primary"])
            #expect(store.issue?.contains("本地 TUN") == true)
            #expect(store.sources.count == 1)
            store.activeTargetsConstraint = ["primary"]
            await store.apply(mapping: ["Route": "primary"])
            await store.move(b.id, by: -1)
            await stale.remove(a.id)
            #expect(stale.issue != nil)
            store.activate(context)
            #expect(store.sources.map(\.id) == [b.id, a.id])
            await store.setEnabled(b.id, false)
            #expect(store.activeTargets.isEmpty)
            #expect(store.sources.count == 2)
            let path = SubscriptionStore.snapshotURL(context)
            let now = try JSONDecoder().decode(SubscriptionSnapshot.self, from: Data(contentsOf: path))
            #expect(now.sources.map(\.id) == [a.id])
            await store.remove(a.id)
            #expect(store.sources.map(\.id) == [b.id])
            let empty = try JSONDecoder().decode(SubscriptionSnapshot.self, from: Data(contentsOf: path))
            #expect(empty.sources.isEmpty)
            let files = try FileManager.default.contentsOfDirectory(atPath: path.deletingLastPathComponent().path)
            #expect(files.count == 2)
        }
    }

    @Test func missingPublishedRulesAreNotMistakenForAnEmptySubscriptionList() async throws {
        try await fixture { store, context, fixture in
            let draft = SubscriptionDraft(name: "Pinned", url: feed)
            try fixture.set(feed, flat(["must-not-leak.example"], policy: "REJECT"))
            await store.prepare(draft)
            await store.apply(mapping: ["REJECT": "reject"])
            let url = SubscriptionStore.snapshotURL(context)
            let contents = try Data(contentsOf: url)
            try FileManager.default.removeItem(at: url)
            store.activate(context)
            #expect(store.loadFailed)
            #expect(store.issue != nil)
            try contents.write(to: url)
            store.activate(context)
            #expect(!store.loadFailed)
            #expect(store.sources.map(\.id) == [draft.id])
        }
    }

    @Test func switchingTheParentDoesNotGrantNetworkAccessForAnExistingProvider() async throws {
        try await fixture { store, _, fixture in
            var draft = SubscriptionDraft(name: "First", url: feed)
            try fixture.set(feed, nested(child))
            try fixture.set(child, flat(["a.example"], policy: nil))
            await store.prepare(draft)
            await store.resolveProviders(approved: ["Sites"], files: [:])
            await store.apply(mapping: ["Route": "primary"])
            draft.url = "https://different.example/source"
            try fixture.set(draft.url, nested(child))
            await store.prepare(draft)
            #expect(store.preview?.ready == false)
            #expect(fixture.requested == [feed, child, draft.url])
            #expect(store.preview?.mapping.isEmpty == true)
            #expect(store.sources.first?.draft.url == feed)
        }
    }

    @Test func conditionalParentStillChecksApprovedChildrenAndPreservesRollback() async throws {
        try await fixture { store, context, fixture in
            let draft = SubscriptionDraft(name: "Cached", url: feed)
            #expect(draft.intervalMinutes == 1440)
            try fixture.set(feed, nested(child), etag: "\"parent-secret\"")
            try fixture.set(child, flat(["one.example"], policy: nil), etag: "\"old\"")
            await store.prepare(draft)
            await store.resolveProviders(approved: ["Sites"], files: [:])
            await store.apply(mapping: ["Route": "primary"])
            store.activate(context)
            try fixture.set(child, flat(["one.example", "two.example"], policy: nil), etag: "\"new\"")
            await store.refreshAll()
            #expect(store.issue == nil)
            #expect(fixture.requests.suffix(2).map(\.cache?.etag) == ["\"parent-secret\"", "\"old\""])
            #expect(store.sources.first?.ruleCount == 3)
            #expect(store.sources.first?.changeSummary?.contains("新增 1 条") == true)
            let contents = try Data(contentsOf: SubscriptionStore.snapshotURL(context))
            #expect(!String(decoding: contents, as: UTF8.self).contains("parent-secret"))
            await store.refreshAll()
            #expect(fixture.requests.last?.cache?.etag == "\"new\"")
            await store.rollback(draft.id)
            #expect(store.sources.first?.ruleCount == 2)
        }
    }

    @Test func manualBatchSkipsDisabledContinuesAfterFailureAndBacksOff() async throws {
        try await fixture { store, _, fixture in
            let disabled = "https://disabled.example/subscription"
            for url in [feed, child, disabled] {
                try fixture.set(url, flat(["alpha.example"]))
                await store.prepare(SubscriptionDraft(name: "Feed", url: url))
                await store.apply(mapping: ["Route": "primary"])
            }
            let muted = try #require(store.sources.last)
            await store.setEnabled(muted.id, false)
            try fixture.set(feed, nil)
            try fixture.set(child, flat(["beta.example", "gamma.example"]))
            let requested = fixture.requested.count
            await store.refreshAll()
            #expect(fixture.requested.dropFirst(requested) == [feed, child])
            #expect(store.sources.map(\.ruleCount) == [1, 2, 1])
            #expect(store.lastBatchSummary?.contains("成功 1 个") == true)
            #expect(store.sources.last?.nextAttempt == nil)
            let retry = try #require(store.sources.first?.nextAttempt)
            await store.refreshDue(at: retry.addingTimeInterval(-1))
            #expect(fixture.requested.count == requested + 2)
            await store.refreshDue(at: retry)
            #expect(fixture.requested.count == requested + 3)
            let second = try #require(store.sources.first?.nextAttempt)
            #expect(second.timeIntervalSince(retry) == 600)
            try fixture.set(feed, flat(["restored.example"]))
            await store.refreshDue(at: second)
            #expect(store.sources.first?.error == nil)
            let normal = try #require(store.sources.first?.nextAttempt)
            #expect(normal.timeIntervalSince(second) == 86400)
        }
    }

    @Test func proxyPermissionAndOwnershipMustSurviveTheDownload() async throws {
        try await fixture { store, context, fixture in
            var draft = SubscriptionDraft(name: "Routed", url: feed)
            store.isCaptureActive = { true }
            try fixture.set(feed, nested(child))
            try fixture.set(child, flat(["test.example"], policy: nil))
            await store.prepare(draft)
            #expect(fixture.requests.isEmpty)
            draft.downloadEntry = "primary"
            await store.prepare(draft)
            #expect(fixture.requests.isEmpty)
            draft.approvedResolver = "cloudflare"
            await store.prepare(draft)
            #expect(fixture.requests.isEmpty)
            var checks = 0
            store.resolveDownloadPort = { _ in checks += 1; return 25100 }
            await store.prepare(draft)
            await store.resolveProviders(approved: ["Sites"], files: [:])
            #expect(checks == 4)
            #expect(fixture.requests.map(\.port) == [25100, 25100])
            #expect(fixture.requests.allSatisfy { $0.resolver == "cloudflare" })
            await store.apply(mapping: ["Route": "primary"])
            let old = try Data(contentsOf: SubscriptionStore.snapshotURL(context))
            store.resolveDownloadPort = { _ in checks += 1; return 25100 + checks }
            await store.refreshAll()
            #expect(store.sources.first?.error?.contains("入口已变化") == true)
            #expect(try Data(contentsOf: SubscriptionStore.snapshotURL(context)) == old)
            #expect(fixture.requests.allSatisfy { $0.port != nil })
        }
    }

    @Test func cancelledOrLateWorkspaceDownloadsCannotPublishAReplacement() async throws {
        try await fixture { store, context, fixture in
            let draft = SubscriptionDraft(name: "Pinned", url: feed, intervalMinutes: 0)
            try fixture.set(feed, flat(["alpha.example"]))
            await store.prepare(draft)
            await store.apply(mapping: ["Route": "primary"])
            let snapshot = SubscriptionStore.snapshotURL(context)
            let previous = try Data(contentsOf: snapshot)
            let other = ConfigStore(directory: context.directory.appending(path: "other"))
            try fixture.set(feed, flat(["beta.example", "gamma.example"]))
            let (events, gate) = AsyncStream<CheckedContinuation<Void, Never>>.makeStream()
            var iterator = events.makeAsyncIterator()
            var tools = fixture.tools
            let fetch = tools.download
            tools.download = { request in
                await withCheckedContinuation { wait in gate.yield(wait) }
                return try await fetch(request)
            }
            let updating = SubscriptionStore(tools: tools)
            updating.availableTargets = { ["primary"] }
            updating.activate(context)
            defer { updating.deactivate(); gate.finish() }
            for switchWorkspace in [false, true] {
                let job = Task { await updating.refreshAll() }
                let paused = await iterator.next()
                if switchWorkspace { updating.activate(other) } else { job.cancel() }
                try #require(paused).resume()
                await job.value
                #expect(!updating.busy)
                #expect(try Data(contentsOf: snapshot) == previous)
                #expect(!FileManager.default.fileExists(atPath: SubscriptionStore.snapshotURL(other).path))
            }
        }
    }
}
