import Foundation
import Observation

@MainActor @Observable
final class SubscriptionStore {
    @ObservationIgnored var availableTargets: @MainActor () -> Set<String> = { [] }
    @ObservationIgnored var isCaptureActive: @MainActor () -> Bool = { false }
    @ObservationIgnored var resolveDownloadPort: @MainActor (String) async throws -> Int = { _ in
        throw SubscriptionFailure("下载入口尚未就绪。")
    }
    /// TUN 启动时冻结已获准的入口和组；运行中不能靠新增订阅隐式启用别的代理。
    @ObservationIgnored var activeTargetsConstraint: Set<String>?
    @ObservationIgnored private let injected: SubscriptionTools?
    @ObservationIgnored private var workspace: Workspace?
    @ObservationIgnored private var timer: Task<Void, Never>?
    @ObservationIgnored private var revision: String?

    private var attempted: [String: Date] = [:]
    private var failures: [String: Int] = [:]
    private var records: [SubscriptionRecord] = []
    private var errors: [String: String] = [:]
    private var candidate: SubscriptionCandidate?
    private(set) var busy = false
    private(set) var issue: String?
    private(set) var loadFailed = false
    private(set) var lastBatchSummary: String?

    var sources: [SubscriptionSource] {
        records.map { $0.display(error: errors[$0.id], nextAttempt: nextAttempt($0)) }
    }
    var preview: SubscriptionPreview? { candidate?.preview }
    var activeTargets: Set<String> { Self.targets(records) }

    private struct Workspace: Sendable {
        let id = UUID()
        let store: ConfigStore
        let tools: SubscriptionTools
    }

    init(tools: SubscriptionTools? = nil) { injected = tools }

    nonisolated static func snapshotURL(_ store: ConfigStore) -> URL {
        SubscriptionArchive.snapshotURL(store)
    }

    func activate(_ store: ConfigStore) {
        deactivate()
        do {
            let library = try SubscriptionArchive.load(store)
            workspace = Workspace(store: store, tools: injected ?? .bundled(runtime: store.runtime))
            revision = library?.revision
            records = library?.records ?? []
            schedule()
        } catch {
            loadFailed = true
            issue = "无法载入本机订阅资料，请检查权限和版本。没有替换生效快照。"
        }
    }

    func deactivate() {
        timer?.cancel()
        timer = nil
        workspace = nil
        revision = nil
        activeTargetsConstraint = nil
        records = []
        attempted = [:]
        failures = [:]
        errors = [:]
        lastBatchSummary = nil
        issue = nil
        loadFailed = false
        busy = false
        candidate = nil
    }

    func cancelPreview() {
        guard !busy else { return }
        candidate = nil
        issue = nil
    }

    private func checkedPort(_ context: Workspace, for draft: SubscriptionDraft) async throws -> Int? {
        try check(context)
        if let id = draft.downloadEntry {
            guard draft.approvedResolver == "cloudflare", let port = try? await resolveDownloadPort(id),
                  (1...65535).contains(port) else {
                throw SubscriptionFailure("所选下载入口不可用，请核对其运行状态和锁定策略。未改为直连。")
            }
            try check(context)
            return port
        }
        guard activeTargetsConstraint == nil && !isCaptureActive() else {
            throw SubscriptionFailure("接管期间不直接下载，请明确选择一个可用的代理入口。")
        }
        return nil
    }

    /// 不持久化端口。每个关联资源也单独核对入口，而不是沿用主文件下载时的监听。
    private func guardedTools(_ context: Workspace, for draft: SubscriptionDraft) -> SubscriptionTools {
        var tools = context.tools
        tools.download = { [weak self] request in
            guard let self else { throw CancellationError() }
            var allowed = request
            allowed.port = try await self.checkedPort(context, for: draft)
            allowed.resolver = draft.approvedResolver
            let result = try await context.tools.download(allowed)
            guard try await self.checkedPort(context, for: draft) == allowed.port else {
                throw SubscriptionFailure("下载期间入口已变化，未采纳本次结果。")
            }
            return result
        }
        return tools
    }

    func prepare(_ draft: SubscriptionDraft) async {
        guard candidate == nil else { return }
        await perform(draft.id) { context in
            let old = records.first { $0.id == draft.id }?.active
            guard old != nil || records.count < 50 else { throw SubscriptionFailure("最多保存 50 个来源。") }
            let tools = guardedTools(context, for: draft)
            let next = try await Self.work {
                try await SubscriptionCandidate.prepare(draft, old: old, tools: tools)
            }
            try check(context)
            candidate = next
        }
    }

    func refresh(_ id: String) async {
        guard let draft = records.first(where: { $0.id == id })?.active.draft else { return }
        await prepare(draft)
    }

    func resolveProviders(approved: Set<String>, files: [String: URL]) async {
        guard let pending = candidate, !pending.preview.ready else { return }
        await perform(pending.preview.draft.id) { context in
            let tools = guardedTools(context, for: pending.preview.draft)
            let next = try await Self.work {
                try await pending.resolved(approved: approved, files: files, tools: tools)
            }
            try check(context)
            candidate = next
        }
    }

    func apply(mapping: [String: String]) async {
        guard let pending = candidate, pending.preview.ready else { return }
        await perform(pending.preview.draft.id) { context in
            let next = try pending.version(mapping: mapping, at: Date())
            try await update(next, context)
            candidate = nil
        }
    }

    func move(_ id: String, by offset: Int) async {
        await edit(id) { records, index in
            guard [-1, 1].contains(offset), records.indices.contains(index + offset) else {
                throw SubscriptionFailure("请重新选择要移动的来源。")
            }
            records.swapAt(index, index + offset)
        }
    }

    func setEnabled(_ id: String, _ enabled: Bool) async {
        await edit(id) { records, index in records[index].enabled = enabled }
    }

    func setInterval(_ id: String, minutes: Int) async {
        await edit(id) { records, index in
            records[index].active.draft.intervalMinutes = minutes
            try records[index].active.draft.validate()
        }
    }

    func rollback(_ id: String) async {
        await edit(id) { records, index in
            guard let previous = records[index].previous else { throw SubscriptionFailure("没有上一版可恢复。") }
            records[index].previous = records[index].active
            records[index].active = previous
        }
    }

    func remove(_ id: String) async {
        await edit(id) { records, index in records.remove(at: index) }
    }

    private func edit(_ id: String, _ change: (inout [SubscriptionRecord], Int) throws -> Void) async {
        guard candidate == nil, let index = records.firstIndex(where: { $0.id == id }) else { return }
        await perform(id) { context in
            var next = records
            try change(&next, index)
            try await publish(next, context)
            attempted[id] = Date()
            failures[id] = nil
        }
    }

    /// 仅在本控制台存活且有启用的定时订阅时运行。下次重开只补一次到期检查。
    private func schedule() {
        if !records.contains(where: { $0.enabled && $0.active.draft.intervalMinutes > 0 }) {
            timer?.cancel()
            timer = nil
        } else if timer == nil {
            timer = Task { [weak self] in
                while self != nil && !Task.isCancelled {
                    await self?.refreshDue(at: Date())
                    do { try await Task.sleep(for: .seconds(60)) }
                    catch { return }
                }
            }
        }
    }

    func refreshDue(at now: Date) async {
        await refreshBatch(at: now, dueOnly: true)
    }

    func refreshAll() async {
        await refreshBatch(at: Date(), dueOnly: false)
    }

    private func nextAttempt(_ record: SubscriptionRecord) -> Date? {
        guard record.enabled, record.active.draft.intervalMinutes > 0 else { return nil }
        let last = max(attempted[record.id] ?? .distantPast, record.active.updatedAt)
        let delay: Int
        if let count = failures[record.id], count > 0 {
            delay = min(360, 5 << min(count - 1, 7))
        } else {
            delay = record.active.draft.intervalMinutes
        }
        return last.addingTimeInterval(Double(delay * 60))
    }

    /// 既有映射和审批可以复用，但一次更新不能替用户确认新动作；单个源失败不阻塞其他源。
    private func refreshBatch(at now: Date, dueOnly: Bool) async {
        guard let context = workspace, !busy, candidate == nil else { return }
        let selected = records.filter { item in
            item.enabled && (!dueOnly || (nextAttempt(item).map { $0 <= now } ?? false))
        }
        guard !selected.isEmpty else { return }
        busy = true
        issue = nil
        defer { if workspace?.id == context.id { busy = false } }
        var failed = 0
        for record in selected {
            guard workspace?.id == context.id, !Task.isCancelled else { return }
            let old = record.active
            attempted[record.id] = now
            do {
                let tools = guardedTools(context, for: old.draft)
                let pending = try await Self.work {
                    try await SubscriptionCandidate.prepare(old.draft, old: old, tools: tools)
                }
                try check(context)
                let preview = pending.preview
                guard preview.ready else { throw SubscriptionFailure("规则集来源已变化，请手动检查并确认。") }
                guard Set(preview.policies).isSubset(of: old.source.mapping.keys) else {
                    throw SubscriptionFailure("出现未确认的策略名，请手动检查并关联。")
                }
                let mapping = old.source.mapping.filter { preview.policies.contains($0.key) }
                try await update(pending.version(mapping: mapping, at: now), context)
                errors[record.id] = nil
            } catch is CancellationError {
                return
            } catch {
                guard workspace?.id == context.id else { return }
                failed += 1
                failures[record.id, default: 0] += 1
                issue = SubscriptionFailure.describe(error)
                errors[record.id] = issue
            }
        }
        if !dueOnly {
            lastBatchSummary = "已检查 \(selected.count) 个来源，成功 \(selected.count - failed) 个，保留原版 \(failed) 个。"
        }
    }

    private func update(_ next: SubscriptionVersion, _ context: Workspace) async throws {
        var edited = records
        var checkDisabled: SubscriptionSnapshot.Source?
        if let index = records.firstIndex(where: { $0.id == next.draft.id }) {
            let old = records[index].active
            if old.source != next.source || old.draft != next.draft || old.approvals != next.approvals {
                edited[index].previous = old
            }
            edited[index].active = next
            if !edited[index].enabled { checkDisabled = next.source }
        } else {
            edited.append(SubscriptionRecord(active: next))
        }
        try await publish(edited, context, checkDisabled: checkDisabled)
        attempted[next.draft.id] = next.updatedAt
        failures[next.draft.id] = nil
    }

    private static func targets(_ sources: [SubscriptionRecord]) -> Set<String> {
        Set(sources.filter(\.enabled).flatMap(\.active.source.targets))
    }

    private func verify(_ targets: Set<String>) throws {
        guard targets.isSubset(of: availableTargets()) else {
            throw SubscriptionFailure("请检查本地代理入口和已保存的策略组，存在不可用的映射。")
        }
        if let activeTargetsConstraint, !targets.isSubset(of: activeTargetsConstraint) {
            throw SubscriptionFailure("新映射超出当前本地 TUN 已核对的目标，请停止本地 TUN 后再保存。")
        }
    }

    private func publish(_ next: [SubscriptionRecord], _ context: Workspace,
                         checkDisabled: SubscriptionSnapshot.Source? = nil) async throws {
        let targets = Self.targets(next)
        try verify(targets)
        let choices = availableTargets()
        let archive = SubscriptionArchive(revision: UUID().uuidString, records: next)
        let staged = try await Self.work {
            if let checkDisabled {
                let single = SubscriptionSnapshot(revision: archive.revision, sources: [checkDisabled])
                try context.tools.validate(single, choices)
            }
            try context.tools.validate(archive.snapshot, choices)
            try Task.checkCancellation()
            return try archive.stage(context.store)
        }
        do {
            // 校验期间窗口可能换了工作区、停止入口或重新激活了 TUN。
            try check(context)
            try verify(targets)
            try staged.publish(replacing: revision)
        } catch {
            staged.discard()
            throw error
        }
        revision = archive.revision
        records = next
        schedule()
    }

    private func check(_ context: Workspace) throws {
        try Task.checkCancellation()
        guard workspace?.id == context.id else { throw CancellationError() }
    }

    private func perform(_ id: String, _ body: (Workspace) async throws -> Void) async {
        guard let context = workspace, !busy else { return }
        busy = true
        issue = nil
        do {
            try await body(context)
            if workspace?.id == context.id { errors[id] = nil }
        } catch is CancellationError {
            // 原工作区已卸载，不在新窗口报告旧操作结果。
        } catch {
            if workspace?.id == context.id {
                issue = SubscriptionFailure.describe(error)
                if records.contains(where: { $0.id == id }) { errors[id] = issue }
            }
        }
        if workspace?.id == context.id { busy = false }
    }

    private nonisolated static func work<T: Sendable>(_ operation: @escaping @Sendable () async throws -> T) async throws -> T {
        let task = Task.detached(priority: .utility, operation: operation)
        return try await withTaskCancellationHandler {
            try await task.value
        } onCancel: { task.cancel() }
    }
}
