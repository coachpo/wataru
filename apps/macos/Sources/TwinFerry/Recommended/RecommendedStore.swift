import Foundation
import Observation

@MainActor @Observable
final class RecommendedStore {
    private(set) var preferences = RecommendedPreferences()
    private(set) var snapshot: RecommendedSnapshot?
    private(set) var issue: String?
    private(set) var busy = false
    private(set) var unreadable = false
    private(set) var waitingForEntry = false
    var isEnabled: Bool { preferences.enabled }

    @ObservationIgnored private var store: ConfigStore?
    @ObservationIgnored private weak var collection: EntryCollection?
    @ObservationIgnored private var scheduled: Task<Void, Never>?
    @ObservationIgnored private var pending: Task<RecommendedSnapshot, Error>?
    @ObservationIgnored private var generation = UUID()
    @ObservationIgnored private let runner: RecommendedRunner
    @ObservationIgnored private let now: @Sendable () -> Date

    init(runner: @escaping RecommendedRunner = RecommendedClient.run,
         now: @escaping @Sendable () -> Date = { Date() }) {
        self.runner = runner
        self.now = now
    }

    private static func cache(_ store: ConfigStore) -> URL {
        store.directory.appending(path: "recommended.json")
    }

    private static func preferenceFile(_ store: ConfigStore) -> URL {
        store.directory.appending(path: "recommended-preferences.json")
    }

    private static func read(_ store: ConfigStore) throws -> RecommendedPreferences {
        do {
            let data = try Data(contentsOf: preferenceFile(store))
            let value = try JSONDecoder().decode(RecommendedPreferences.self, from: data)
            try value.validate()
            return value
        } catch CocoaError.fileReadNoSuchFile { return RecommendedPreferences() }
    }

    func activate(_ store: ConfigStore, in collection: EntryCollection) {
        deactivate()
        self.store = store
        self.collection = collection
        do {
            preferences = try Self.read(store)
            issue = preferences.lastIssue
            schedule()
        } catch {
            unreadable = true
            issue = "无法读取推荐设置。请检查文件，或仅恢复推荐默认值。"
        }
    }

    func deactivate() {
        generation = UUID()
        scheduled?.cancel()
        scheduled = nil
        pending?.cancel()
        pending = nil
        store = nil
        collection = nil
        preferences = RecommendedPreferences()
        snapshot = nil
        issue = nil
        busy = false
        unreadable = false
        waitingForEntry = false
    }

    func groups(in collection: EntryCollection) -> [LocalTunGroup] {
        RecommendedEntries(collection).groups(for: preferences)
    }

    func plan(for settings: LocalTunSettings, in collection: EntryCollection) throws -> RecommendedPlan {
        guard !unreadable else { throw ConfigStoreError.invalid }
        guard let store, store.directory == collection.primary.store.directory else { throw ConfigStoreError.conflict }
        return try RecommendedEntries(collection).plan(for: settings, preferences: preferences, cache: Self.cache(store))
    }

    private func persist(_ value: RecommendedPreferences, resetting: Bool = false) throws {
        guard let store else { throw ConfigStoreError.invalid }
        try value.validate()
        try store.withLock {
            if !resetting || !unreadable {
                guard try Self.read(store) == preferences else { throw ConfigStoreError.conflict }
            }
            try JSONEncoder().encode(value).write(to: Self.preferenceFile(store), options: .atomic)
        }
        preferences = value
        unreadable = false
        issue = value.lastIssue
    }

    func configure(_ update: (inout RecommendedPreferences) -> Void) throws {
        guard !busy, !unreadable else { throw ConfigStoreError.conflict }
        var value = preferences
        update(&value)
        value.version = 1
        if value.enabled && (!preferences.enabled || (!preferences.autoUpdate && value.autoUpdate)) {
            value.enabledAt = now()
            value.lastAttempt = nil
        }
        try persist(value)
        schedule()
    }

    /// 首次启用只填空白字段。接管范围仍是本地 TUN 草稿，需明确保存、启动。
    func enable(with draft: LocalTunSettings) throws -> LocalTunSettings {
        guard let snapshot, let collection else { throw CaptureFailure("请先确认离线快照可用。") }
        let result = try RecommendedEntries(collection).prepare(draft, suggestedDomains: snapshot.domains)
        try configure { $0.enabled = true }
        return result
    }

    private func schedule() {
        scheduled?.cancel()
        waitingForEntry = false
        guard let next = preferences.nextCheck else { return }
        let delay = max(0, next.timeIntervalSince(now()))
        scheduled = Task { [weak self] in
            do { try await Task.sleep(for: .seconds(delay)) }
            catch { return }
            guard !Task.isCancelled, let self else { return }
            self.scheduled = nil
            if self.hasUpdateRoute() { await self.perform(.update) }
        }
    }

    /// 打开应用时，检查时间可能早于入口完成启动。等待快照变化，而非把未发出的请求算作一次检查。
    private func hasUpdateRoute() -> Bool {
        guard let collection else { return false }
        let ticket = generation
        let port = withObservationTracking {
            try? RecommendedEntries(collection).downloadPort(for: preferences)
        } onChange: { [weak self] in
            Task { @MainActor in
                guard let self, self.generation == ticket, self.waitingForEntry, !self.busy else { return }
                self.schedule()
            }
        }
        waitingForEntry = port == nil
        return port != nil
    }

    /// 仅在应用运行且推荐订阅已启用时定期检查。下载始终交给本轮核实的入口，
    /// 不在已接管的本机解析上游，也不在无可用代理时改走默认网络。
    func perform(_ action: RecommendedAction) async {
        guard !busy, let store, let collection else { return }
        guard action != .update || preferences.enabled else { return }
        scheduled?.cancel()
        let ticket = generation
        busy = true
        do {
            var request = RecommendedRequest(action: action, path: Self.cache(store).path)
            if action == .update {
                request.port = try RecommendedEntries(collection).downloadPort(for: preferences)
            }
            let task = Task { [runner] in try await runner(store.runtime, request) }
            pending = task
            let result = try await task.value
            guard ticket == generation else { return }
            snapshot = result
            switch action {
            case .status:
                if !unreadable { issue = preferences.lastIssue }
            case .restore:
                let defaults = RecommendedPreferences(enabled: preferences.enabled,
                                                       enabledAt: preferences.enabled ? now() : nil)
                try persist(defaults, resetting: true)
            case .update:
                var value = preferences
                value.lastAttempt = now()
                value.lastSuccess = value.lastAttempt
                value.lastIssue = nil
                try persist(value)
            }
        } catch {
            guard ticket == generation else { return }
            if action == .update && pending == nil {
                issue = "没有可用的代理入口，未发起下载。"
            } else if let failure = error as? ConfigStoreError {
                issue = failure.localizedDescription
            } else {
                switch action {
                case .status: issue = "无法核对离线快照。请检查安装包或恢复推荐默认值。"
                case .update: issue = "下载或校验未通过，继续使用上次有效快照。"
                case .restore: issue = "未能恢复推荐方案，请检查内置快照和目录权限。"
                }
            }
            if action == .update {
                var value = preferences
                value.lastAttempt = now()
                value.lastIssue = issue
                do { try persist(value) }
                catch {
                    // 若时间不能写入，不按过期的检查时间重复发起网络请求。
                    issue = "无法保存检查状态，已暂停自动检查。请重新载入本机配置。"
                    pending = nil
                    busy = false
                    return
                }
            }
        }
        pending = nil
        busy = false
        schedule()
    }
}
