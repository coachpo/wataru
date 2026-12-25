import Darwin
import Foundation
import Network

struct ApplicationOwnerKey: Hashable, Sendable {
    let runID: String
    let tunnelID: String
}

struct ApplicationOwnerRequest: Sendable {
    let runID: String
    let tunnelID: String
    let peerHost: String?
    let peerPort: Int?
    let localHost: String?
    let localPort: Int?
    var openedAtMs: Int?

    var key: ApplicationOwnerKey { .init(runID: runID, tunnelID: tunnelID) }
}

/// 只向包内助手交付回环 TCP 四元组及建立时间，不包含目标、线路或用户命名。
struct ApplicationOwnerSocket: Encodable, Hashable, Sendable {
    let srcIP: String
    let srcPort: Int
    let ip: String
    let port: Int
    let openedAtMs: Int?

    init?(_ request: ApplicationOwnerRequest) {
        guard !request.runID.isEmpty, !request.tunnelID.isEmpty,
              let source = Self.loopback(request.peerHost), let target = Self.loopback(request.localHost),
              source.contains(":") == target.contains(":"),
              let peer = request.peerPort, (1...65535).contains(peer),
              let local = request.localPort, (1...65535).contains(local),
              source != target || peer != local else { return nil }
        srcIP = source
        srcPort = peer
        ip = target
        port = local
        openedAtMs = request.openedAtMs
    }

    private static func loopback(_ host: String?) -> String? {
        guard let host, !host.utf8.contains(0), !host.contains("%") else { return nil }
        if let v6 = IPv6Address(host) {
            if v6.isLoopback { return "::1" }
            if v6.isIPv4Mapped, let v4 = v6.asIPv4, v4.rawValue.first == 127 {
                return v4.rawValue.map(String.init).joined(separator: ".")
            }
        }
        guard let v4 = IPv4Address(host), v4.rawValue.first == 127 else { return nil }
        return host
    }
}

struct ApplicationOwner: Decodable, Equatable, Sendable {
    let process: String
    let bundle: String?
    var pid: Int?
    var processPath: String?
    var signingID: String?
    var appName: String?
    var parentBundle: String?
    var originStatus: String?
}

/// 调用者每次传入仍在转发的代理连接全集，只回调本次新查明的来源。
@MainActor
final class ApplicationOwnerLookup {
    typealias Fetch = @Sendable ([ApplicationOwnerSocket]) async -> [ApplicationOwner?]
    private let fetch: Fetch
    private var active: [ApplicationOwnerKey: (socket: ApplicationOwnerSocket, ticket: UUID)] = [:]
    private var tasks: [UUID: Task<Void, Never>] = [:]

    init(fetch: @escaping Fetch = { await ApplicationOwnerTool.lookup($0) }) {
        self.fetch = fetch
    }

    deinit { for task in tasks.values { task.cancel() } }

    @discardableResult
    func reconcile(_ rows: [ApplicationOwnerRequest],
                   update: @escaping @MainActor ([ApplicationOwnerKey: ApplicationOwner]) -> Void) -> Task<Void, Never>? {
        let ticket = UUID()
        var next = [ApplicationOwnerKey: (socket: ApplicationOwnerSocket, ticket: UUID)]()
        var requests: [(key: ApplicationOwnerKey, socket: ApplicationOwnerSocket)] = []
        for (key, items) in Dictionary(grouping: rows, by: \.key) {
            guard items.count == 1, let socket = ApplicationOwnerSocket(items[0]) else { continue }
            if let existing = active[key], existing.socket == socket {
                next[key] = existing
            } else {
                requests.append((key, socket))
                next[key] = (socket, ticket)
            }
        }
        active = next
        let pending = Set(active.values.map(\.ticket))
        for (id, task) in tasks where !pending.contains(id) {
            task.cancel()
            tasks[id] = nil
        }
        guard !requests.isEmpty else { return nil }
        let task = Task { [weak self, fetch] in
            let current = requests.filter { self?.active[$0.key]?.ticket == ticket }
            guard !Task.isCancelled, !current.isEmpty else { return }
            let result = await fetch(current.map(\.socket))
            guard let self else { return }
            tasks[ticket] = nil
            guard !Task.isCancelled, result.count == current.count else { return }
            var matches: [ApplicationOwnerKey: ApplicationOwner] = [:]
            for (request, source) in zip(current, result) {
                // 同一地址和端口可以很快被另一条连接复用，不能把迟到的结果补到新行。
                guard active[request.key]?.ticket == ticket, let source,
                      source.originStatus == "socket", !source.process.isEmpty else { continue }
                matches[request.key] = source
            }
            if !matches.isEmpty { update(matches) }
        }
        tasks[ticket] = task
        return task
    }
}

enum ApplicationOwnerTool {
    static func lookup(_ sockets: [ApplicationOwnerSocket],
                       helper: URL = Bundle.main.bundleURL.appending(path: "Contents/Helpers/LocalTunOwner"))
        async -> [ApplicationOwner?] {
        let task = Process()
        let worker = Task.detached(priority: .utility) {
            (try? run(task, sockets: sockets, helper: helper)) ?? []
        }
        return await withTaskCancellationHandler {
            await worker.value
        } onCancel: {
            worker.cancel()
            if task.isRunning { task.terminate() }
        }
    }

    private static func run(_ task: Process, sockets: [ApplicationOwnerSocket], helper: URL) throws -> [ApplicationOwner?] {
        let input = Pipe(), output = Pipe()
        task.executableURL = helper
        task.environment = ["PATH": "/usr/bin:/bin", "LANG": "en_US.UTF-8"]
        task.standardInput = input
        task.standardOutput = output
        task.standardError = FileHandle.nullDevice
        let writer = input.fileHandleForWriting
        guard fcntl(writer.fileDescriptor, F_SETNOSIGPIPE, 1) != -1 else { return [] }
        let encoder = JSONEncoder()
        let payload = try sockets.reduce(into: Data()) { data, socket in
            data.append(try encoder.encode(socket))
            data.append(10)
        }
        try Task.checkCancellation()
        try task.run()
        let timeout = DispatchWorkItem { if task.isRunning { task.terminate() } }
        DispatchQueue.global(qos: .utility).asyncAfter(deadline: .now() + 2, execute: timeout)
        defer {
            timeout.cancel()
            if task.isRunning { task.terminate() }
        }
        try Task.checkCancellation()
        // 输入和输出均可能超过管道容量，不能写完一整批才开始读取。
        DispatchQueue.global(qos: .utility).async {
            defer { try? writer.close() }
            try? writer.write(contentsOf: payload)
        }
        let data = try output.fileHandleForReading.readToEnd() ?? Data()
        task.waitUntilExit()
        guard task.terminationReason == .exit, task.terminationStatus == 0, data.last == 10 else { return [] }
        let lines = data.dropLast().split(separator: 10, omittingEmptySubsequences: false)
        guard lines.count == sockets.count else { return [] }
        let decoder = JSONDecoder()
        return lines.map { try? decoder.decode(ApplicationOwner.self, from: $0) }
    }
}
