import Foundation
import LocalTunIPC

/// 一条连接独占租约。标识仅在服务内部生成；旧连接的迟到回调不能清理新租约。
final class LeaseRegistry: @unchecked Sendable {
    typealias Factory = (Bool, [String], [String], [String]) throws -> NetworkLease
    private let create: Factory
    private let launchRecord: String
    private let lock = NSLock()
    private var current: (owner: UUID, lease: NetworkLease, installation: FileHandle, deadline: ContinuousClock.Instant)?

    convenience init() {
        self.init(launchRecord: TunSignature.launchRecord, create: NetworkLease.init(fakeIP:domains:networks:exclude:))
    }

    init(launchRecord: String, create: @escaping Factory) {
        self.launchRecord = launchRecord
        self.create = create
    }

    // 管理员确认期间仍可能有其他控制台申请接管。与卸载共用非阻塞锁，直到网络释放。
    private func lockInstallation() throws -> FileHandle {
        let fd = open(launchRecord, O_RDONLY | O_CLOEXEC | O_NOFOLLOW)
        guard fd >= 0 else { throw NetworkFault.unavailable }
        let file = FileHandle(fileDescriptor: fd, closeOnDealloc: true)
        var actual = stat(), expected = stat()
        guard flock(fd, LOCK_EX | LOCK_NB) == 0, fstat(fd, &actual) == 0,
              lstat(launchRecord, &expected) == 0, actual.st_dev == expected.st_dev,
              actual.st_ino == expected.st_ino, actual.st_mode & S_IFMT == S_IFREG
        else { throw NetworkFault.changed }
        return file
    }

    private func clear() {
        current?.lease.stop()
        try? current?.installation.close()
        current = nil
    }

    func close(_ owner: UUID) {
        lock.withLock {
            if current?.owner == owner { clear() }
        }
    }

    func expire(now: ContinuousClock.Instant = .now) {
        lock.withLock {
            if let current, now >= current.deadline { clear() }
        }
    }

    func process(_ request: TunRequest, owner: UUID) -> (TunResponse, FileHandle?) {
        lock.withLock {
            if let current, ContinuousClock.now >= current.deadline { clear() }
            do {
                switch request {
                case .status:
                    return (.status(current != nil), nil)
                case let .prepare(fake, domains, networks, exclude):
                    guard current == nil else { return (.failure("已有本地 TUN 会话，请先停止。"), nil) }
                    let installation = try lockInstallation()
                    let lease = try create(fake, domains, networks, exclude)
                    let fd = fcntl(lease.fd, F_DUPFD_CLOEXEC, 0)
                    guard fd >= 0 else {
                        lease.stop()
                        throw NetworkFault.unavailable
                    }
                    current = (owner, lease, installation, .now + .seconds(20))
                    return (.prepared(lease.name), FileHandle(fileDescriptor: fd, closeOnDealloc: true))
                case .activate, .heartbeat:
                    guard let session = current, session.owner == owner else { throw NetworkFault.changed }
                    if request == .activate { try session.lease.activate() }
                    else { try session.lease.validate() }
                    current?.deadline = .now + .seconds(20)
                case .stop:
                    guard current == nil || current?.owner == owner else { throw NetworkFault.changed }
                    clear()
                }
                return (.done, nil)
            } catch {
                if current?.owner == owner { clear() }
                return (.failure((error as? NetworkFault ?? .unavailable).localizedDescription), nil)
            }
        }
    }
}

final class LeaseEndpoint: NSObject, TunControl, @unchecked Sendable {
    private let registry: LeaseRegistry
    private let owner = UUID()

    init(registry: LeaseRegistry) { self.registry = registry }

    func close() { registry.close(owner) }

    func exchange(_ request: Data, reply: @escaping (Data, FileHandle?) -> Void) {
        guard request.count <= TunRequest.byteLimit,
              let message = try? JSONDecoder().decode(TunRequest.self, from: request) else {
            reply(Data(), nil)
            return
        }
        let (response, descriptor) = registry.process(message, owner: owner)
        reply((try? JSONEncoder().encode(response)) ?? Data(), descriptor)
    }
}
