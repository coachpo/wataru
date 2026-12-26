import Foundation
import LocalTunIPC

/// Keep this lease alive until the stack has exited. The GUI may close its copy of
/// the descriptor immediately after spawning the unprivileged packet engine.
final class LocalTunServiceClient: Sendable {
    private let channel: TunChannel
    let interface: String
    let device: FileHandle

    private static func connect() throws -> TunChannel {
        let service = try ServiceInstallation.bundledHelper()
        return TunChannel(expectedService: service)
    }

    static func status() throws -> Bool {
        let channel = try connect()
        defer { channel.invalidate() }
        guard case let .status(active) = try channel.send(.status).0 else { throw invalid }
        return active
    }

    init(fakeIP: Bool, domains: [String], networks: [String], exclude: [String]) throws {
        let peer = try Self.connect()
        let (response, file) = try peer.send(.prepare(fakeIP: fakeIP, domains: domains, networks: networks, exclude: exclude))
        guard case let .prepared(name) = response, let file,
              fcntl(file.fileDescriptor, F_SETFD, FD_CLOEXEC) != -1 else { throw Self.invalid }
        channel = peer
        interface = name
        device = file
    }

    func activate() throws { try perform(.activate) }
    func heartbeat() throws { try perform(.heartbeat) }

    func stop() throws {
        defer { channel.invalidate() }
        try? device.close()
        try perform(.stop)
    }

    private func perform(_ request: TunRequest) throws {
        guard try channel.send(request).0 == .done else { throw Self.invalid }
    }

    private static let invalid = TunServiceError("本地 TUN 服务与控制台不匹配，请核对版本。")
}
