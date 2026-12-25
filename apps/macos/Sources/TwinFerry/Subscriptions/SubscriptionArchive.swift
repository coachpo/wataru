import Foundation
import Darwin

/// 只有 active.json 对新流可见；其 revision 同时是控制台私有资料的提交指针。
struct SubscriptionArchive: Codable, Sendable {
    let revision: String
    let records: [SubscriptionRecord]
    private static let privateLimit = 128 * 1024 * 1024

    var snapshot: SubscriptionSnapshot {
        SubscriptionSnapshot(revision: revision, sources: records.filter(\.enabled).map(\.active.source))
    }

    private static func folder(_ store: ConfigStore) -> URL {
        store.directory.appending(path: "Subscriptions", directoryHint: .isDirectory)
    }

    static func snapshotURL(_ store: ConfigStore) -> URL {
        folder(store).appending(path: "active.json")
    }

    private static func privateURL(_ store: ConfigStore, _ revision: String) throws -> URL {
        guard UUID(uuidString: revision) != nil else { throw SubscriptionFailure("订阅版本标识无效。") }
        return folder(store).appending(path: revision + ".json")
    }

    private static func snapshotBytes(_ store: ConfigStore) throws -> Data? {
        let path = snapshotURL(store)
        var file = stat()
        if lstat(path.path, &file) != 0 && errno == ENOENT { return nil }
        return try SubscriptionTools.file(path, limit: SubscriptionTools.snapshotLimit)
    }

    static func load(_ store: ConfigStore) throws -> Self? {
        let directory = folder(store)
        var metadata = stat()
        if lstat(directory.path, &metadata) != 0 && errno == ENOENT { return nil }
        guard (metadata.st_mode & S_IFMT) == S_IFDIR else {
            throw SubscriptionFailure("订阅目录无法读取。")
        }
        return try store.withLock {
            guard let data = try snapshotBytes(store) else {
                // 已有版本却缺失生效指针时，不得按“从未订阅”跳过强制规则。
                let names = try FileManager.default.contentsOfDirectory(atPath: directory.path)
                guard !names.contains(where: { $0.hasSuffix(".json") }) else {
                    throw SubscriptionFailure("生效的订阅快照缺失。")
                }
                return nil
            }
            let decoder = JSONDecoder()
            let active = try decoder.decode(SubscriptionSnapshot.self, from: data)
            let path = try privateURL(store, active.revision)
            let library = try decoder.decode(Self.self, from: SubscriptionTools.file(path, limit: privateLimit))
            guard active == library.snapshot, Set(library.records.map(\.id)).count == library.records.count,
                  library.records.count <= 50, library.records.allSatisfy({
                      $0.id == $0.active.source.id && ($0.previous == nil || $0.previous?.draft.id == $0.id)
                  }) else { throw SubscriptionFailure("订阅库与生效版本不一致，请检查本机数据。") }
            return library
        }
    }

    struct Staged: Sendable {
        let store: ConfigStore
        let metadata: URL
        let rules: URL

        /// 锁仅覆盖比较和替换。检查新版本期间其余窗口仍可读旧版本。
        func publish(replacing previous: String?) throws {
            struct Header: Decodable { let revision: String }
            try store.withLock {
                let current = try snapshotBytes(store).map { try JSONDecoder().decode(Header.self, from: $0).revision }
                guard current == previous else { throw SubscriptionFailure("订阅已在别处更改，请重新载入后再操作。") }
                guard rename(rules.path, snapshotURL(store).path) == 0 else {
                    throw SubscriptionFailure("无法发布订阅，仍使用上一版。")
                }
                if let previous, let path = try? privateURL(store, previous) { unlink(path.path) }
            }
        }

        func discard() {
            unlink(rules.path)
            unlink(metadata.path)
        }
    }

    func stage(_ store: ConfigStore) throws -> Staged {
        let data = try SubscriptionTools.encode(self)
        let active = try SubscriptionTools.encode(snapshot)
        guard active.count <= SubscriptionTools.snapshotLimit, data.count <= Self.privateLimit else {
            throw SubscriptionFailure("订阅数据过大，请缩减规则集后再试。")
        }
        let directory = Self.folder(store)
        try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true,
                                                attributes: [.posixPermissions: 0o700])
        let paths = try Staged(store: store, metadata: Self.privateURL(store, revision),
                               rules: directory.appending(path: revision + ".pending"))
        try Self.create(data, at: paths.metadata)
        do { try Self.create(active, at: paths.rules) }
        catch {
            unlink(paths.metadata.path)
            throw error
        }
        return paths
    }

    private static func create(_ bytes: Data, at url: URL) throws {
        let fd = open(SubscriptionTools.physicalPath(url), O_WRONLY | O_CLOEXEC | O_EXCL | O_CREAT | O_NOFOLLOW_ANY, 0o600)
        guard fd >= 0 else { throw SubscriptionFailure("无法创建本机订阅文件。") }
        let handle = FileHandle(fileDescriptor: fd, closeOnDealloc: true)
        do {
            try handle.write(contentsOf: bytes)
            try handle.synchronize()
            try handle.close()
        } catch {
            unlink(url.path)
            throw error
        }
    }
}
