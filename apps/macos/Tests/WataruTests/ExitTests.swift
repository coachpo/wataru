import Foundation
import Testing
@testable import Wataru

/// 出口适配器的替身。身份文件由它写出，与内核一样只交还客户端可用的部分。
@MainActor
private final class ExitControl: DesktopControlling {
    static let credential = "fixture-client-credential"
    var current = ExitSnapshot(state: .absent)
    var calls: [ControlRequest] = []
    var failure: DesktopError?
    var onStart: (() throws -> Void)?
    var actions: [ControlRequest.Action] { calls.map(\.action) }

    func call<T: Decodable & Sendable>(
        _ request: ControlRequest, using runtime: RuntimeConfig, progress: ProgressHandler?
    ) async throws -> T {
        calls.append(request)
        if let failure, request.action != .snapshot { throw failure }
        switch request.action {
        case .issue, .identity:
            let directory = URL(filePath: try #require(request.directory))
            if request.action == .issue {
                try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: false)
                try Data(Self.credential.utf8).write(to: directory.appending(path: "client.token"))
                try Data("certificate".utf8).write(to: directory.appending(path: "ca.pem"))
                try Data("-----BEGIN PRIVATE KEY-----".utf8).write(to: directory.appending(path: "server-key.pem"))
            }
            return try #require(ExitIdentity(expires: "2027-12-29T00:00:00.000Z", fingerprint: directory.lastPathComponent,
                                             tokenFile: directory.appending(path: "client.token").path,
                                             caFile: directory.appending(path: "ca.pem").path) as? T)
        case .snapshot: break
        case .start:
            let exit = try #require(request.exit)
            current = ExitSnapshot(state: .listening, supervisorID: UUID().uuidString, runID: UUID().uuidString,
                                   requestID: request.requestID, routeID: request.routeID,
                                   configRevision: request.configRevision, boundAddress: exit.listenHost,
                                   boundPort: exit.listenPort)
            try onStart?()
        case .stop:
            guard request.expected == current.instance else { throw DesktopError.conflict }
            current = ExitSnapshot(state: .absent)
        case .verify:
            return try #require(ExitVerification(capabilities: .init(udp: request.exit?.udp == true, ip: false),
                                                 peer: "127.0.0.1") as? T)
        default: throw DesktopError.offline
        }
        return try #require(current as? T)
    }
}

@MainActor
@Suite(.timeLimit(.minutes(1)))
struct ExitTests {
    private func withExit(_ body: (ExitModel, ExitControl, EntryCollection) async throws -> Void) async throws {
        let directory = FileManager.default.temporaryDirectory.appending(path: UUID().uuidString)
        defer { try? FileManager.default.removeItem(at: directory) }
        let base = ConfigStore(directory: directory)
        var config = Configuration()
        config.choose(.local)
        _ = try base.save(ConfigRecord(current: config))
        let control = ExitControl()
        let exit = ExitModel(store: ExitStore(base), runtime: base.runtime, control: control)
        let collection = EntryCollection(store: base, sharing: exit) { AppModel(store: $0, control: SimulatedControl()) }
        defer { collection.endMonitoring(); exit.endMonitoring() }
        exit.startMonitoring()
        await collection.primary.bootstrap()
        try await body(exit, control, collection)
    }

    private func issue(_ exit: ExitModel, _ change: (inout ExitSettings) -> Void = { _ in }) async throws {
        var settings = exit.settings
        settings.name = "书房 Mac"
        change(&settings)
        exit.issueIdentity(for: settings)
        await exit.operation?.value
        try #require(exit.isConfigured && exit.issue == nil)
        while exit.snapshot.state == .loading { await Task.yield() }
    }

    @Test func nothingRunsUntilAnIdentityIsCreated() async throws {
        try await withExit { exit, control, collection in
            #expect(control.calls.isEmpty && exit.snapshot.state == .absent && !exit.canStart)
            #expect(exit.settings.listenHost == "127.0.0.1" && exit.settings.port == "57723")
            exit.start()
            #expect(!exit.busy && control.calls.isEmpty)
            exit.issueIdentity(for: ExitSettings())
            await exit.operation?.value
            #expect(exit.fieldErrors["exitName"] != nil && control.calls.isEmpty && !exit.isConfigured)
            #expect(!collection.hasBackground)
        }
    }

    @Test func theExitAndTheLocalProxyStartAndStopSeparately() async throws {
        try await withExit { exit, control, collection in
            try await issue(exit) { $0.udp = true }
            let entry = collection.primary
            entry.start()
            await entry.operation?.value
            let owner = try #require(entry.snapshot.instance)
            exit.start()
            await exit.operation?.value
            #expect(exit.isListening && exit.snapshot.boundPort == 57723 && !exit.needsRestart)
            let sent = try #require(control.calls.last { $0.action == .start }?.exit)
            #expect(sent.udp && sent.connector == nil && sent.listenHost == "127.0.0.1")
            #expect(sent.identityDir.hasPrefix(exit.store.directory.path))
            #expect(exit.store.stateDirectory != entry.stateDir)
            exit.verify()
            await exit.operation?.value
            #expect(exit.verification?.capabilities.udp == true)
            entry.requestStop()
            try await LifecycleTests().confirm(entry)
            #expect(exit.isListening && collection.hasBackground, "停止代理不影响出口")
            exit.stop()
            await exit.operation?.value
            #expect(exit.snapshot.state == .absent && !collection.hasBackground)
            #expect(entry.snapshot.state == .absent && owner.state == .listening)
        }
    }

    @Test func changesApplyOnlyAfterAnExplicitRestart() async throws {
        try await withExit { exit, control, _ in
            try await issue(exit)
            exit.start()
            await exit.operation?.value
            let first = try #require(exit.snapshot.instance)
            var renamed = exit.settings
            renamed.name = "客厅 Mac"
            #expect(exit.save(renamed) && !exit.needsRestart, "改名不影响运行")
            var wider = renamed
            wider.scope = .network
            #expect(exit.save(wider) && exit.needsRestart)
            #expect(exit.snapshot.instance == first && control.actions.filter { $0 == .start }.count == 1)
            exit.restart()
            await exit.operation?.value
            #expect(exit.isListening && !exit.needsRestart && exit.snapshot.boundAddress == "0.0.0.0")
            #expect(control.actions.suffix(2) == [.stop, .start])
        }
    }

    @Test func rotationKeepsTheOldIdentityAndCanBeReverted() async throws {
        try await withExit { exit, _, _ in
            try await issue(exit)
            let first = try #require(exit.record.identity)
            exit.start()
            await exit.operation?.value
            exit.issueIdentity(for: exit.settings)
            await exit.operation?.value
            let second = try #require(exit.record.identity)
            #expect(second != first && exit.record.previousIdentity == first && exit.needsRestart)
            #expect(exit.identity?.fingerprint == second)
            let kept = exit.store.identityDirectory(first).appending(path: "client.token")
            #expect(FileManager.default.fileExists(atPath: kept.path))
            exit.restoreIdentity()
            await exit.operation?.value
            #expect(exit.record.identity == first && exit.record.previousIdentity == second)
            #expect(exit.identity?.fingerprint == first)
        }
    }

    @Test func exportedMaterialNeverContainsTheServerKey() async throws {
        try await withExit { exit, _, collection in
            try await issue(exit)
            let folder = exit.store.directory.appending(path: "export")
            try exit.exportMaterial(to: folder)
            let names = try FileManager.default.contentsOfDirectory(atPath: folder.path)
            #expect(Set(names) == ["client.token", "ca.pem", "连接说明.txt"])
            for name in names {
                let data = try Data(contentsOf: folder.appending(path: name))
                #expect(data.range(of: Data("PRIVATE KEY".utf8)) == nil)
                let mode = try FileManager.default.attributesOfItem(atPath: folder.appending(path: name).path)[.posixPermissions]
                #expect(mode as? Int == 0o600)
            }
            // 说明里没有凭据内容，已有的文件夹不会被覆盖。
            let notes = try String(contentsOf: folder.appending(path: "连接说明.txt"), encoding: .utf8)
            let token = try String(contentsOf: folder.appending(path: "client.token"), encoding: .utf8)
            #expect(token == ExitControl.credential)
            #expect(notes.contains("client.token") && notes.contains("mac.wataru.internal"))
            #expect(!notes.contains(ExitControl.credential))
            #expect(throws: (any Error).self) { try exit.exportMaterial(to: folder) }
            // 配置备份只含代理配置，不带出口的任何内容。
            let backup = String(decoding: try collection.exportBackup(), as: UTF8.self)
            #expect(!backup.contains("mac.wataru.internal") && !backup.contains("identities"))
        }
    }

    @Test func aLostReceiptIsRecognizedAfterReopening() async throws {
        try await withExit { exit, control, _ in
            try await issue(exit)
            control.onStart = { throw DesktopError.offline }
            exit.start()
            await exit.operation?.value
            #expect(exit.isListening && !exit.needsRestart, "以后台的实际状态为准")
            let reopened = ExitModel(store: exit.store, runtime: exit.runtime, control: control)
            defer { reopened.endMonitoring() }
            reopened.startMonitoring()
            while reopened.snapshot.state == .loading { await Task.yield() }
            #expect(reopened.isListening && !reopened.needsRestart && reopened.settings == exit.settings)
            #expect(control.actions.filter { $0 == .start }.count == 1)
        }
    }

    @Test func portsAreCheckedAgainstEveryEntryAndTheKernel() async throws {
        try await withExit { exit, control, collection in
            try await issue(exit) { $0.port = "57724" }
            exit.start()
            await exit.operation?.value
            #expect(exit.fieldErrors["exitPort"]?.contains("主入口") == true && !control.actions.contains(.start))
            var settings = exit.settings
            settings.port = "57723"
            #expect(exit.save(settings))
            control.failure = DesktopError(code: "EADDRINUSE", message: "占用", field: "listenPort")
            exit.start()
            await exit.operation?.value
            #expect(exit.issue?.contains("57723") == true && exit.snapshot.state == .absent)
            control.failure = nil
            exit.start()
            await exit.operation?.value
            try #require(exit.isListening && exit.issue == nil)
            // 反过来，正在提供的出口占用的端口不能再给入口使用。
            #expect(collection.conflict(ProxyConfig(listenPort: "57723"), excluding: nil)?.contains("网络出口") == true)
            // 线路拨向自己的出口是允许的。
            #expect(collection.conflict(ProxyConfig(listenPort: "40100"), excluding: nil,
                                        routes: [Route(dialPort: "57723")]) == nil)
        }
    }

    /// 远端 IP 隧道按目的地址接管，出口自己的连接也会被它带走。
    @Test func theRemoteTunnelAndTheExitExcludeEachOther() async throws {
        try await withExit { exit, control, collection in
            try await issue(exit)
            let entry = collection.primary
            entry.start()
            await entry.operation?.value
            var tunnel = entry.config
            tunnel.capture.mode = .tun
            entry.record.current = tunnel
            exit.start()
            await exit.operation?.value
            #expect(exit.issue?.contains("远端 IP 隧道") == true && exit.fieldErrors.isEmpty)
            #expect(!control.actions.contains(.start))
            entry.record.current.capture.mode = .manual
            exit.start()
            await exit.operation?.value
            try #require(exit.isListening)
            #expect(entry.captureReview(for: tunnel, routes: []).blocker?.contains("网络出口") == true)
            var system = tunnel
            system.capture.mode = .system
            #expect(entry.captureReview(for: system, routes: []).blocker == nil, "系统代理不影响出口自己的连接")
        }
    }

    @Test func aRejectedTunnelTokenPointsAtItsOwnField() async throws {
        try await withExit { exit, control, _ in
            try await issue(exit)
            var settings = exit.settings
            settings.usesTunnel = true
            #expect(!exit.save(settings) && exit.fieldErrors["tunnelToken"] != nil)
            settings.tunnelTokenFile = "/fixture/tunnel.token"
            #expect(exit.save(settings))
            control.failure = DesktopError(code: "ERR_CONFIG", message: "令牌不可读", field: "connectorToken")
            exit.start()
            await exit.operation?.value
            #expect(exit.fieldErrors == ["tunnelToken": "令牌不可读"])
            let sent = try #require(control.calls.last { $0.action == .start }?.exit?.connector)
            #expect(sent.tokenFile == "/fixture/tunnel.token" && sent.stateDir == exit.store.connectorDirectory.path)
        }
    }

    @Test func quittingAsksAboutARunningExit() async throws {
        try await withExit { exit, control, collection in
            try await issue(exit)
            exit.start()
            await exit.operation?.value
            var quits = 0
            collection.onQuit = { quits += 1 }
            let model = collection.primary
            model.requestQuit()
            #expect(model.confirmation?.detail.contains("书房 Mac") == true && quits == 0)
            try await LifecycleTests().confirm(model)
            #expect(quits == 1 && exit.isListening, "保留后台")
            model.requestQuit(keepRunning: false)
            try await LifecycleTests().confirm(model)
            while quits < 2 { await Task.yield() }
            #expect(exit.snapshot.state == .absent && control.actions.last == .stop)
        }
    }

    @Test func aNewerFormatIsNotOverwritten() async throws {
        try await withExit { exit, _, _ in
            try await issue(exit)
            let file = exit.store.directory.appending(path: "exit.json")
            let raw = Data(#"{"schema":2,"version":"later","settings":"unknown"}"#.utf8)
            try raw.write(to: file)
            #expect(throws: ConfigStoreError.newer) { try exit.store.load() }
            #expect(!exit.save(ExitSettings(name: "其他")) && exit.issue != nil)
            let kept = try Data(contentsOf: file)
            #expect(kept == raw)
        }
    }
}
