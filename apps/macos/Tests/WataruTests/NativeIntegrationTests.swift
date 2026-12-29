import AppKit
import Darwin
import Foundation
import Testing
@testable import Wataru

@MainActor
@Suite(.timeLimit(.minutes(1)))
struct NativeIntegrationTests {
    struct Ports: Decodable {
        let exit: Int
        let plain: Int
        let secure: Int
    }

    private struct AccessInvocation: Decodable {
        let args: [String]
        let pid: Int32
        let port: Int?
    }

    private func wait(for description: String, until ready: () -> Bool) async throws {
        let deadline = ContinuousClock.now.advanced(by: .seconds(12))
        while !ready() {
            try #require(ContinuousClock.now < deadline, "等待超时：\(description)")
            try await Task.sleep(for: .milliseconds(20))
        }
    }

    private func confirm(_ model: AppModel) async throws {
        let prompt = try #require(model.confirmation)
        model.confirmation = nil
        prompt.perform()
        await model.operation?.value
        try #require(model.issue == nil)
    }

    private func quote(_ value: String) -> String { "'" + value.replacingOccurrences(of: "'", with: "'\\''") + "'" }

    /// 正常的 Swift 单测不启动本机服务，由 `bin/test-macos` 提供内核与测试工具时才进行回环联调。
    /// `namedExit` 时出口另外认识一个本机解析不出的名称，见 `post`。
    func withFixture(namedExit: Bool = false,
                             _ check: (ConfigStore, RuntimeConfig, Endpoint, Ports, Pipe) async throws -> Void) async throws {
        let core = try TestCore.path()
        let lab = try TestCore.lab()
        let fs = FileManager.default
        let directory = fs.temporaryDirectory.appendingPathComponent("Wataru \(UUID())")
        try fs.createDirectory(at: directory, withIntermediateDirectories: false)
        defer { try? fs.removeItem(at: directory) }
        func path(_ name: String) -> String { directory.appendingPathComponent(name).path }

        let fixture = Process()
        let input = Pipe()
        fixture.executableURL = URL(fileURLWithPath: lab)
        fixture.currentDirectoryURL = directory
        fixture.arguments = ["native"] + (namedExit ? ["named"] : [])
        // 监管者逐字核对路径。用例中途失败时，夹具按这里给出的写法回收后台实例。
        fixture.environment = ["PATH": "/usr/bin:/bin", "HOME": directory.path, "WATARU_CORE": core,
                               "TUNNEL_STATE_DIR": path("state"), "TUNNEL_ENV": path("unused.env")]
        fixture.standardInput = input
        fixture.standardOutput = FileHandle.nullDevice
        try fixture.run()
        defer {
            try? input.fileHandleForWriting.close()
            fixture.waitUntilExit()
            #expect(fixture.terminationStatus == 0)
            #expect(!fs.fileExists(atPath: path("state/client.pid")))
        }
        try await wait(for: "测试出口和目标") { fs.fileExists(atPath: path("ports.json")) || !fixture.isRunning }
        try #require(fixture.isRunning)
        let ports = try JSONDecoder().decode(Ports.self, from: Data(contentsOf: directory.appendingPathComponent("ports.json")))

        // 各例使用自己的一份应用包文件，移走或替换时不影响并行用例。
        try fs.createSymbolicLink(atPath: path("wataru-core"), withDestinationPath: core)
        // 测试工具按启动时的名称充当组件，把会话直接接到测试出口，不连接任何 UU 或 Cloudflare 服务。
        for helper in ["uu-client", "cloudflared"] {
            try fs.createSymbolicLink(atPath: path(helper), withDestinationPath: lab)
        }
        let runtime = RuntimeConfig(corePath: path("wataru-core"))
        let fixtureID = Endpoint(name: "测试出口", serverName: "localhost", caFile: try TestCore.certificate("tls-ca.pem"),
                                 tokenFile: path("client.token"))
        try await check(ConfigStore(directory: directory, runtime: runtime), runtime, fixtureID, ports, input)
    }

    /// 内核由脚本代替的应用包。脚本放在给出的路径，内核所在位置留给用例布置。
    private func withStubCore(_ check: (AppModel, RuntimeConfig, String) async throws -> Void) async throws {
        let fs = FileManager.default
        let directory = fs.temporaryDirectory.appending(path: "Wataru \(UUID())", directoryHint: .isDirectory)
        try fs.createDirectory(at: directory, withIntermediateDirectories: false)
        defer { try? fs.removeItem(at: directory) }
        func path(_ name: String) -> String { directory.appending(path: name).path }
        let adapter = """
        #!/bin/sh
        read -r request
        id=${request#*\\"requestID\\":\\"}
        printf '{"requestID":"%s","progress":{"stage":"TRANSPORT"}}\\n' "${id%%\\"*}"
        printf '{"requestID":"%s","outcome":"succeeded","data":{"version":"1.0.0"}}\\n' "${id%%\\"*}"
        """
        try #require(fs.createFile(atPath: path("adapter"), contents: Data(adapter.utf8), attributes: [.posixPermissions: 0o700]))
        let store = ConfigStore(directory: directory.appending(path: "data", directoryHint: .isDirectory))
        let model = AppModel(store: store, control: CoreControl(store: store))
        try await check(model, RuntimeConfig(corePath: path("wataru-core")), path("adapter"))
    }

    /// 准备线路较久时，内核在应答之前先发来只含阶段的进度。
    @Test func heartbeatsAreNotMistakenForTheReply() async throws {
        try await withStubCore { model, runtime, adapter in
            try FileManager.default.moveItem(atPath: adapter, toPath: runtime.corePath)
            #expect(try await model.checkRuntime(runtime) == "v1.0.0")
        }
    }

    /// 命名管道让首次读取停住，与系统询问能否访问“文稿”时相同。
    @Test func waitingForFolderPermissionDoesNotStartOrFailTheAdapter() async throws {
        try await withStubCore { model, runtime, adapter in
            try #require(mkfifo(runtime.corePath, 0o600) == 0)
            let check = Task { try await model.checkRuntime(runtime) }
            try await Task.sleep(for: .milliseconds(200))
            #expect(!FileManager.default.fileExists(atPath: model.stateDir.path))
            // 只有读端已经打开时才能写入，因此成功即表示读取确实停在这里，并就此放行。控制通道与本例同在
            // 主线程，它继续检查之前管道已经换成可以执行的文件。
            try await wait(for: "首次读取") {
                let answer = open(runtime.corePath, O_WRONLY | O_NONBLOCK)
                guard answer >= 0 else { return false }
                defer { close(answer) }
                return rename(adapter, runtime.corePath) == 0
            }
            #expect(try await check.value == "v1.0.0")
        }
    }

    /// 用户拒绝后，打开应用包里的文件得到 EPERM。普通用户打开这个设备文件时得到同样的错误。
    @Test func refusedFolderPermissionIsReportedForTheCore() async throws {
        try await withStubCore { model, runtime, _ in
            try FileManager.default.createSymbolicLink(atPath: runtime.corePath, withDestinationPath: "/dev/fsevents")
            do {
                _ = try await model.checkRuntime(runtime)
                Issue.record("读取被拒绝时应当报错")
            } catch let error as DesktopError {
                // 文件缺失使用同一个错误码，由说明区分。
                #expect(error.code == "ERR_CORE" && error.field == "corePath" && error.message.contains("系统拒绝读取"))
            }
            #expect(!FileManager.default.fileExists(atPath: model.stateDir.path))
        }
    }

    @Test(.enabled(if: TestCore.isAvailable))
    func staleRecordNeedsExclusiveOwnershipBeforeRemoval() async throws {
        try await withFixture { store, runtime, endpoint, ports, _ in
            let route = Route(name: "测试线路", endpointID: endpoint.id, dialPort: String(ports.exit))
            let config = Configuration(runtime: runtime, proxy: .init(listenPort: "0"), endpoints: [endpoint],
                                       routes: [route], selectedRouteID: route.id)
            _ = try store.save(ConfigRecord(current: config))
            try FileManager.default.createDirectory(at: store.stateDirectory, withIntermediateDirectories: true)
            let file = store.stateDirectory.appending(path: "client.pid")
            let stale = Data("\(getpid())\n".utf8)
            try stale.write(to: file)
            defer {
                if (try? Data(contentsOf: file)) == stale { try? FileManager.default.removeItem(at: file) }
            }
            let lock = try FileHandle(forReadingFrom: file)
            defer { try? lock.close() }
            try #require(flock(lock.fileDescriptor, LOCK_EX | LOCK_NB) == 0)
            let model = AppModel(store: store)
            await model.bootstrap()
            model.start()
            await model.operation?.value
            #expect(model.snapshot.state == .absent && model.issue != nil)
            #expect(try Data(contentsOf: file) == stale)
            try #require(flock(lock.fileDescriptor, LOCK_UN) == 0)
            model.start()
            await model.operation?.value
            try #require(model.snapshot.state == .listening)
            model.requestStop()
            try await confirm(model)
            #expect(!FileManager.default.fileExists(atPath: file.path))
        }
    }

    @Test(.enabled(if: TestCore.isAvailable))
    func staleSocketCleanupSharesOwnershipOfTheStateDirectory() async throws {
        try await withFixture { store, runtime, endpoint, ports, _ in
            let route = Route(name: "测试线路", endpointID: endpoint.id, dialPort: String(ports.exit))
            let config = Configuration(runtime: runtime, proxy: .init(listenPort: "0"), endpoints: [endpoint],
                                       routes: [route], selectedRouteID: route.id)
            _ = try store.save(ConfigRecord(current: config))
            let fs = FileManager.default
            try fs.createDirectory(at: store.stateDirectory, withIntermediateDirectories: false)
            let pid = store.stateDirectory.appending(path: "client.pid")
            let socket = store.stateDirectory.appending(path: ".wataru-\(getpid()).sock")
            let stale = Data("\(getpid())\n".utf8)
            try stale.write(to: pid)
            defer {
                if (try? Data(contentsOf: pid)) == stale { try? fs.removeItem(at: pid) }
            }

            // 先在独立短路径 bind，再移动已关闭的 socket。实际状态目录可能超过 sun_path 的容量。
            let short = fs.temporaryDirectory.appending(path: "sock-\(UUID().uuidString.prefix(8))")
            defer { try? fs.removeItem(at: short) }
            var address = sockaddr_un()
            address.sun_family = sa_family_t(AF_UNIX)
            let length = socklen_t(MemoryLayout<sockaddr_un>.size)
            address.sun_len = UInt8(length)
            let path = short.path.utf8CString
            try #require(path.count <= MemoryLayout.size(ofValue: address.sun_path))
            withUnsafeMutableBytes(of: &address.sun_path) { $0.copyBytes(from: path.map(UInt8.init(bitPattern:))) }
            let fd = Darwin.socket(AF_UNIX, SOCK_STREAM, 0)
            try #require(fd >= 0)
            let bound = withUnsafePointer(to: &address) {
                $0.withMemoryRebound(to: sockaddr.self, capacity: 1) { Darwin.bind(fd, $0, length) }
            }
            close(fd)
            try #require(bound == 0)
            try fs.moveItem(at: short, to: socket)
            let directory = open(store.stateDirectory.path, O_RDONLY)
            try #require(directory >= 0)
            defer { close(directory) }
            try #require(flock(directory, LOCK_EX | LOCK_NB) == 0)

            let model = AppModel(store: store)
            await model.bootstrap()
            model.start()
            await model.operation?.value
            #expect(model.snapshot.state == .absent && model.issue != nil)
            #expect(fs.fileExists(atPath: socket.path))
            #expect(try Data(contentsOf: pid) == stale)
            try #require(flock(directory, LOCK_UN) == 0)
            model.start()
            await model.operation?.value
            try #require(model.snapshot.state == .listening)
            #expect(!fs.fileExists(atPath: socket.path))
            model.requestStop()
            try await confirm(model)
        }
    }

    @Test(.enabled(if: TestCore.isAvailable), arguments: [false, true])
    func mountedLimitsKeepTheirDraftAcrossFailedPreflightAndSavedRestart(editedAgain: Bool) async throws {
        try await withFixture { store, runtime, endpoint, ports, _ in
            let fs = FileManager.default
            let route = Route(name: "当前线路", endpointID: endpoint.id, dialPort: String(ports.exit))
            let saved = Configuration(runtime: runtime, proxy: .init(listenPort: "0"), endpoints: [endpoint],
                                      routes: [route], selectedRouteID: route.id)
            _ = try store.save(ConfigRecord(current: saved))
            let model = AppModel(store: store)
            await model.bootstrap()
            model.start()
            await model.operation?.value
            let file = runtime.corePath
            do {
                let first = try #require(model.snapshot.runID)
                model.page = .settings
                model.settingsTab = .advanced
                let ui = MountedConsole(model, content: SettingsView())
                defer { ui.unmount() }
                let apply = "应用更改"
                // 更改连接上限要重新监听，保存前会先询问。
                try await ui.replace("1024", with: "1025")
                try await ui.waitUntil { model.dirty && ui.enabled(apply) }
                try #require(ui.button(apply)?.accessibilityPerformPress?() == true)
                try await ui.waitUntil { model.confirmation != nil && !model.busy }
                let prompt = try #require(model.confirmation)
                model.confirmation = nil
                // 确认框打开期间内核从应用包里消失。
                try fs.moveItem(atPath: file, toPath: file + ".moved")
                prompt.perform()
                await model.operation?.value
                await model.syncStatus()
                #expect(model.formErrors["corePath"] != nil && !ui.enabled(apply))
                #expect(model.snapshot.runID == first && model.dirty)
                model.requestStop()
                try await confirm(model)
                if editedAgain {
                    // 继续修改表明草稿改变，不代表已通过刚失败的内核检查。
                    try await ui.replace("1025", with: "1026")
                    try await ui.waitUntil { ui.input("1026") != nil }
                    #expect(!ui.enabled(apply))
                }
                try fs.moveItem(atPath: file + ".moved", toPath: file)
                model.start()
                await model.operation?.value
                let next = try #require(model.snapshot.runID)
                #expect(next != first && model.snapshot.state == .listening)
                #expect(model.formErrors["corePath"] == nil)
                let draft = editedAgain ? "1026" : "1025"
                #expect(model.dirty && ui.input(draft) != nil)
                #expect(model.config == saved)
                #expect(try store.load().current == saved)
                try await ui.waitUntil { ui.enabled(apply) }
                model.requestStop()
                try await confirm(model)
                try #require(ui.button(apply)?.accessibilityPerformPress?() == true)
                try await ui.waitUntil { !model.dirty }
                let updated = try store.load()
                #expect(updated.current.limits.maxConnections == draft)
                #expect(updated.current.runtime == runtime && updated.pending == nil)
            } catch {
                if fs.fileExists(atPath: file + ".moved") {
                    try fs.moveItem(atPath: file + ".moved", toPath: file)
                }
                if model.snapshot.state == .listening {
                    model.confirmation = nil
                    model.requestStop()
                    try await confirm(model)
                }
                throw error
            }
        }
    }

    @Test(.enabled(if: TestCore.isAvailable))
    func missingExecutableDuringConfirmationPreservesTheRunningListener() async throws {
        try await withFixture { store, runtime, endpoint, ports, _ in
            let route = Route(name: "当前线路", endpointID: endpoint.id, dialPort: String(ports.exit))
            let config = Configuration(runtime: runtime, proxy: .init(listenPort: "0"), endpoints: [endpoint],
                                       routes: [route], selectedRouteID: route.id)
            _ = try store.save(ConfigRecord(current: config))
            let model = AppModel(store: store)
            await model.bootstrap()
            model.start()
            await model.operation?.value
            let instance = try #require(model.snapshot.instance)
            var candidate = config
            candidate.limits.maxConnections = "20"
            model.apply(candidate)
            await model.operation?.value
            let dialog = try #require(model.confirmation)
            model.confirmation = nil
            let core = runtime.corePath
            try FileManager.default.moveItem(atPath: core, toPath: core + ".moved")
            dialog.perform()
            await model.operation?.value
            #expect(model.formErrors["corePath"]?.contains("找不到内置内核") == true)
            await model.syncStatus()
            #expect(model.snapshot.instance == instance)
            #expect(try store.load().current == config)
            try FileManager.default.moveItem(atPath: core + ".moved", toPath: core)
            model.requestStop()
            try await confirm(model)
        }
    }

    @Test(.enabled(if: TestCore.isAvailable))
    func updatedCoreIsCheckedBeforeStoppingAndDoesNotReplaceControl() async throws {
        try await withFixture { store, runtime, endpoint, ports, _ in
            let route = Route(name: "当前线路", endpointID: endpoint.id, dialPort: String(ports.exit))
            let config = Configuration(runtime: runtime, proxy: .init(listenPort: "0"), endpoints: [endpoint],
                                       routes: [route], selectedRouteID: route.id)
            _ = try store.save(ConfigRecord(current: config))
            let model = AppModel(store: store)
            await model.bootstrap()
            model.start()
            await model.operation?.value
            let instance = try #require(model.snapshot.instance)
            var candidate = config
            candidate.limits.maxConnections = "20"
            model.apply(candidate)
            await model.operation?.value
            let dialog = try #require(model.confirmation)
            model.confirmation = nil

            // 应用在此期间更新：新启动的适配器随即发现磁盘上已是另一个版本，先前的通道不受影响。
            let fs = FileManager.default
            let core = runtime.corePath
            try fs.moveItem(atPath: core, toPath: core + ".original")
            let lab = quote(try TestCore.lab())
            let replacement = "#!/bin/sh\nexec \(lab) updated \"$0.original\" \"$@\"\n"
            try #require(fs.createFile(atPath: core, contents: Data(replacement.utf8),
                                       attributes: [.posixPermissions: 0o700]))
            dialog.perform()
            await model.operation?.value
            #expect(model.formErrors["corePath"]?.contains("应用已更新") == true)
            await #expect(throws: DesktopError.self) { try await model.checkRuntime(runtime) }
            await model.syncStatus()
            #expect(model.snapshot.instance == instance)
            #expect(try store.load().current == config)
            #expect(try store.load().pending == nil)
            model.requestStop()
            try await confirm(model)
            #expect(model.snapshot.state == .absent)
            try fs.removeItem(atPath: core)
            try fs.moveItem(atPath: core + ".original", toPath: core)
            #expect(try await model.checkRuntime(runtime).hasPrefix("v"))
        }
    }

    @Test(.enabled(if: TestCore.isAvailable))
    func fixedWizardProbesOnlyTheConfiguredTargetAndCountsBusiness() async throws {
        try await withFixture { store, runtime, endpoint, ports, input in
            let target = "127.0.0.1:\(ports.plain)"
            let proxy = ProxyConfig(listenPort: "0", fixedTarget: target)
            let route = Route(name: "本地测试映射", endpointID: endpoint.id, transport: .tcp, dialPort: String(ports.exit))
            let draft = WizardDraft(step: 3, runtime: runtime, endpoint: endpoint, route: route, proxy: proxy)
            _ = try store.save(ConfigRecord(current: Configuration(runtime: runtime), wizard: draft))
            let model = AppModel(store: store)
            await model.bootstrap()
            model.launchWizard(check: true)
            await model.operation?.value
            try #require(model.issue == nil)
            let port = try #require(model.snapshot.boundPort)
            try await wait(for: "固定 TCP 建链") { !model.probe.isRunning && !model.isRefreshing }
            try #require(model.wizardCheckIsCurrent && model.probe.passed == true)
            #expect(model.probe.selectedResult?.protocol == .tcp)
            #expect(model.probe.selectedResult?.stage == .target)
            #expect(model.probe.selectedResult?.httpStatus == nil)
            #expect(model.checkedSummary(.transport).status == .passed && !model.usesUU)
            #expect(model.copyValue(.address) == "127.0.0.1:\(port)")
            #expect(model.copyValue(.http) == nil)
            model.finishWizard()
            model.setPeriodicProbe(seconds: 60)
            await model.periodicProbe.task?.value
            let periodic = try #require(model.periodicProbe.result)
            #expect(periodic.passed == true && periodic.selectedResult?.stage == .target)
            #expect(periodic.request?.mode == .fixed && periodic.request?.probeID != model.probe.request?.probeID)
            model.setPeriodicProbe(seconds: nil)
            await model.syncStatus()
            #expect(model.snapshot.metrics?.activeCount == 0)
            #expect(model.snapshot.metrics?.upBytes == 0)
            #expect(model.snapshot.metrics?.downBytes == 0)

            try input.fileHandleForWriting.write(contentsOf: Data("fixed \(port)\n".utf8))
            try await wait(for: "固定目标响应") {
                FileManager.default.fileExists(atPath: store.directory.appendingPathComponent("business").path)
            }
            let reopened = AppModel(store: store)
            await reopened.bootstrap()
            #expect(reopened.config.proxy.fixedTarget == target)
            #expect(reopened.checkedSummary(.transport).text == "未检查" && !reopened.usesUU)
            let active = try #require(reopened.snapshot.metrics)
            #expect(active.activeCount == 1)
            let flow = try #require(active.tunnels.first)
            #expect(flow.protocol == "TCP" && flow.target == target)
            // 查找来源应用要靠应用连接的两端地址。经出口时本机不知道目标的真实地址。
            #expect(flow.peerHost == "127.0.0.1" && flow.localHost == "127.0.0.1")
            #expect(flow.localPort == port && flow.peerPort != nil && flow.peerPort != port && flow.realIP == nil)
            #expect(active.upBytes > 0 && active.downBytes > 0)
            reopened.requestStop()
            try await confirm(reopened)
            #expect(reopened.snapshot.state == .absent)
        }
    }

    @Test(.enabled(if: TestCore.isAvailable))
    func managedUUSignsInProbesOnlyTheFixedTargetAndCountsBusiness() async throws {
        try await withFixture { store, runtime, endpoint, ports, input in
            func script(_ json: String) throws {
                try Data(json.utf8).write(to: store.uuDirectory.appending(path: "script.json"), options: .atomic)
            }
            @MainActor func open() -> AppModel {
                AppModel(store: store, control: CoreControl(store: store, helper: store.directory.appending(path: "uu-client")))
            }
            try FileManager.default.createDirectory(at: store.uuDirectory, withIntermediateDirectories: false)
            try script(#"{"identity":"login_required"}"#)
            let target = "127.0.0.1:\(ports.plain)"
            let proxy = ProxyConfig(listenPort: "0", fixedTarget: target)
            let route = Route(name: "内置 UU", endpointID: endpoint.id, transport: .uu)
            let draft = WizardDraft(step: 3, runtime: runtime, endpoint: endpoint, route: route, proxy: proxy)
            _ = try store.save(ConfigRecord(current: Configuration(runtime: runtime), wizard: draft))
            let model = open()
            await model.bootstrap()
            await model.uu.load(using: runtime)
            #expect(model.uu.identity == .loginRequired && model.uu.devices.isEmpty)
            model.uu.signIn(using: runtime)
            try await wait(for: "二维码") { if case .code = model.uu.login { true } else { false } }
            try script(#"{"scan":"confirmed","forward":\#(ports.exit)}"#)
            try await wait(for: "登录和设备列表") { !model.uu.isSigningIn && !model.uu.isLoading }
            let device = try #require(model.uu.devices.first)
            model.wizard.route.uu = UUDestination(deviceID: device.id, deviceName: device.name ?? "")
            model.launchWizard(check: true)
            await model.operation?.value
            try #require(model.issue == nil)
            let port = try #require(model.snapshot.boundPort)
            try await wait(for: "固定 TCP 建链") { !model.probe.isRunning && !model.isRefreshing }
            try #require(model.wizardCheckIsCurrent && model.probe.passed == true)
            #expect(model.probe.selectedResult?.protocol == .tcp)
            #expect(model.probe.selectedResult?.stage == .target)
            #expect(model.probe.selectedResult?.httpStatus == nil)
            #expect(model.uuSummary.text == "已连接 · P2P 直连")
            #expect(model.checkedSummary(.transport).status == .passed)
            #expect(model.copyValue(.address) == "127.0.0.1:\(port)")
            #expect(model.copyValue(.http) == nil)
            model.finishWizard()
            await model.syncStatus()
            #expect(model.snapshot.metrics?.activeCount == 0)
            #expect(model.snapshot.metrics?.upBytes == 0)
            #expect(model.snapshot.metrics?.downBytes == 0)

            try input.fileHandleForWriting.write(contentsOf: Data("fixed \(port)\n".utf8))
            try await wait(for: "固定目标响应") {
                FileManager.default.fileExists(atPath: store.directory.appendingPathComponent("business").path)
            }
            let reopened = open()
            await reopened.bootstrap()
            #expect(reopened.config.proxy.fixedTarget == target)
            #expect(reopened.uuSummary.text == "已连接 · P2P 直连")
            #expect(reopened.checkedSummary(.transport).text == "未检查")
            let active = try #require(reopened.snapshot.metrics)
            #expect(active.activeCount == 1)
            #expect(active.tunnels.first?.protocol == "TCP")
            #expect(active.tunnels.first?.target == target)
            #expect(active.upBytes > 0 && active.downBytes > 0)
            reopened.requestStop()
            try await confirm(reopened)
            #expect(reopened.snapshot.state == .absent)
            let runs = try String(contentsOf: store.uuDirectory.appending(path: "runs"), encoding: .utf8)
            let helpers = runs.split(separator: "\n").compactMap { pid_t($0) }
            #expect(helpers.count == 1 && helpers.allSatisfy { kill($0, 0) == -1 })
        }
    }

    @Test(.enabled(if: TestCore.isAvailable))
    func managedAccessUsesOnlyItsOwnLoopbackListenerAndConfirmsRealExitTraffic() async throws {
        try await withFixture { store, runtime, endpoint, ports, input in
            let fs = FileManager.default
            try fs.createDirectory(at: store.cloudflareDirectory, withIntermediateDirectories: false)
            let script = store.cloudflareDirectory.appending(path: "script.json")
            try Data(#"{"forward":\#(ports.exit)}"#.utf8).write(to: script)
            let bridge = CoreControl(store: store, cloudflared: store.directory.appending(path: "cloudflared"))
            let hostname = "access.example.test"
            let request = ControlRequest(action: .cloudflareLogin, cloudflare: .init(hostname: hostname))
            let _: EmptyResponse = try await bridge.send(request, using: runtime)
            let proxy = ProxyConfig(listenPort: "0", fixedTarget: "127.0.0.1:\(ports.plain)")
            let route = Route(name: "内置 Access", endpointID: endpoint.id, transport: .cloudflare, hostname: hostname)
            let current = Configuration(runtime: runtime, proxy: proxy, endpoints: [endpoint],
                                        routes: [route], selectedRouteID: route.id)
            _ = try store.save(ConfigRecord(current: current))
            let model = AppModel(store: store, control: bridge)
            await model.bootstrap()
            model.start()
            await model.operation?.value
            try #require(model.issue == nil)
            let port = try #require(model.snapshot.boundPort)
            try input.fileHandleForWriting.write(contentsOf: Data("fixed \(port)\n".utf8))
            try await wait(for: "固定映射通过内置 Access 组件到达测试出口") {
                fs.fileExists(atPath: store.directory.appending(path: "business").path)
            }
            await model.syncStatus()
            let active = try #require(model.snapshot.metrics?.tunnels.first)
            #expect(active.action == "proxy" && active.routeID == route.id && active.endpointID == endpoint.id)
            #expect(active.upBytes > 0 && active.downBytes > 0)
            let helper = try #require(model.snapshot.metrics?.routes?.first)
            #expect(helper.state == "ready" && helper.healthy == true)
            #expect(helper.kind == "cloudflare" && helper.id == route.id)
            #expect(!fs.fileExists(atPath: store.uuDirectory.path))
            model.requestStop()
            try await confirm(model)
            let events = try String(contentsOf: store.cloudflareDirectory.appending(path: "runs.jsonl"), encoding: .utf8)
            let calls = try events.split(separator: "\n").map {
                try JSONDecoder().decode(AccessInvocation.self, from: Data($0.utf8))
            }
            #expect(calls.map { $0.args[1] } == ["login", "tcp"])
            let forward = try #require(calls.last)
            #expect(forward.args.contains(hostname) && forward.port != nil && forward.port != port)
            #expect(calls.allSatisfy { kill($0.pid, 0) == -1 })
        }
    }

    @Test(.enabled(if: TestCore.isAvailable))
    func policyPreviewAndNetworkChangesReachTheActiveClient() async throws {
        try await withFixture { store, runtime, endpoint, ports, _ in
            let route = Route(name: "TCP", endpointID: endpoint.id, dialPort: String(ports.exit))
            var config = Configuration(runtime: runtime, proxy: .init(listenPort: "0"), endpoints: [endpoint],
                                       routes: [route], selectedRouteID: route.id)
            config.policy.rules = [.init(id: "direct", value: "example.test", action: .direct)]
            config.routePolicies = ["wifi": .preferUU, "wired": .locked]
            _ = try store.save(ConfigRecord(current: config))
            let model = AppModel(store: store)
            await model.bootstrap()
            let preview = try await model.preview(config, host: "example.test", app: nil)
            #expect(preview.decision?.action == .direct && preview.decision?.ruleID == "direct")
            model.start()
            await model.operation?.value
            let owner = try #require(model.snapshot.instance)
            for category in [NetworkCategory.wifi, .wired] {
                model.networkEnvironmentChanged(category)
                await model.networkUpdate?.value
                try await wait(for: "完成网络切换前的采样") { !model.isRefreshing }
                await model.syncStatus()
                let metrics = try #require(model.snapshot.metrics)
                #expect(metrics.networkID == model.networkID)
                #expect(metrics.routePolicy == config.routePolicies[category.rawValue]?.rawValue)
                #expect(metrics.databaseVersion == preview.version)
                #expect(model.snapshot.instance == owner)
            }
            try await model.clearLearning()
            try await wait(for: "清除学习后采样") { !model.isRefreshing }
            #expect(model.snapshot.metrics?.learned?.isEmpty == true)
            model.requestStop()
            try await confirm(model)
        }
    }

    @Test(.enabled(if: TestCore.isAvailable))
    func tunnelPreflightChecksBootstrapAndRefusesEmptyRoutesWithoutStartingCapture() async throws {
        try await withFixture { store, runtime, endpoint, ports, _ in
            let primary = Route(name: "IP", endpointID: endpoint.id, dialPort: String(ports.exit))
            let secondary = Route(name: "域名", endpointID: endpoint.id, dialHost: "dial.example.test",
                                  dialPort: String(ports.exit))
            let config = Configuration(runtime: runtime, proxy: .init(listenPort: "0"), endpoints: [endpoint],
                                       routes: [primary, secondary], selectedRouteID: primary.id,
                                       capture: .init(mode: .tun, dnsProxy: true), policy: .init(mode: .proxy))
            let control = CoreControl(store: store)
            var launch = try #require(config.launchConfig)
            let approved: RunPlan = try await control.send(
                ControlRequest(action: .preflight, config: launch), using: runtime
            )
            #expect(approved.routeID == primary.id && approved.routes == [primary.id, secondary.id])
            #expect(approved.endpoints == [endpoint.id] && approved.needsRoutes && !approved.direct)
            for field in ["capture", "policy"] {
                launch.configuration.capture.dnsProxy = field == "policy"
                launch.configuration.policy.mode = field == "capture" ? .proxy : .direct
                do {
                    let _: RunPlan = try await control.send(
                        ControlRequest(action: .preflight, config: launch), using: runtime
                    )
                    Issue.record("无效 TUN 参数通过预检：\(field)")
                } catch let error as DesktopError {
                    #expect(error.field == field && error.code == "ERR_CONFIG")
                }
            }
            #expect(!FileManager.default.fileExists(atPath: store.stateDirectory.appending(path: "client.pid").path))
        }
    }

    @Test(.enabled(if: TestCore.isAvailable))
    func tunnelPreflightRejectsDomainPinningButAcceptsAnAddressPolicy() async throws {
        try await withFixture { store, runtime, endpoint, _, _ in
            let json = RouteJSON.config(selected: "u", port: "0")
            var config = try JSONDecoder().decode(Configuration.self, from: Data(json.utf8))
            var identity = endpoint
            identity.id = config.endpoints[0].id
            config.endpoints = [identity]
            config.capture.mode = .tun
            let control = CoreControl(store: store)
            let invalid = try #require(config.launchConfig)
            do {
                let _: RunPlan = try await control.send(
                    ControlRequest(action: .preflight, config: invalid), using: runtime
                )
                Issue.record("地址式 TUN 不应通过域名锁线预检")
            } catch let error as DesktopError {
                #expect(error.field == "policy" && error.code == "ERR_CONFIG")
                #expect(error.message.contains("地址式 TUN") && error.message.contains("domain"))
            }
            config.policy = .init(mode: .proxy)
            let valid = try #require(config.launchConfig)
            let approved: RunPlan = try await control.send(
                ControlRequest(action: .preflight, config: valid), using: runtime
            )
            #expect(approved.routeID == "u" && approved.routes == ["u"], "闲置的线路和组件不参与运行")
            #expect(!FileManager.default.fileExists(atPath: store.stateDirectory.appending(path: "client.pid").path))
        }
    }

    @Test(.enabled(if: TestCore.isAvailable))
    func alternateRouteFailureIdentifiesItsOwnCredential() async throws {
        try await withFixture { store, runtime, endpoint, ports, _ in
            let main = Route(name: "当前", endpointID: endpoint.id, dialPort: String(ports.exit))
            let other = Endpoint(name: "备用", serverName: "localhost", caFile: endpoint.caFile,
                                 tokenFile: store.directory.appending(path: "missing.token").path)
            let backup = Route(name: "另一出口", endpointID: other.id, dialPort: String(ports.exit))
            var config = Configuration(runtime: runtime, proxy: .init(listenPort: "0"), endpoints: [endpoint, other],
                                       routes: [main, backup], selectedRouteID: main.id)
            config.policy.rules = [.init(value: "example.test", action: .proxy, routeID: backup.id)]
            _ = try store.save(ConfigRecord(current: config))
            let model = AppModel(store: store)
            await model.bootstrap()
            model.start()
            await model.operation?.value
            #expect(model.formErrors["tokenFile"] != nil && model.snapshot.state == .absent)
            #expect(model.failedRouteID == backup.id)
            model.repairConfiguration()
            #expect(model.editor == .endpoint(other) && model.config.selectedRouteID == main.id)
            #expect(!FileManager.default.fileExists(atPath: store.stateDirectory.appending(path: "client.pid").path))
        }
    }

    private func localProbes(_ ports: Ports) -> ProbeOptions {
        let secure = ProbeTarget(url: "https://127.0.0.1:\(ports.secure)/ok", expectedText: "local-fixture")
        let plain = ProbeTarget(url: "http://127.0.0.1:\(ports.plain)/ok", expectedText: "local-fixture")
        return ProbeOptions(mode: .full, connect: secure, socks: secure, http: plain)
    }

    @Test(.enabled(if: TestCore.isAvailable))
    func independentEntriesKeepTheirRoutesAndOwnership() async throws {
        let fs = FileManager.default
        let scratch = fs.temporaryDirectory.appending(path: "helper-\(UUID())", directoryHint: .isDirectory)
        try fs.createDirectory(at: scratch, withIntermediateDirectories: false)
        defer { try? fs.removeItem(at: scratch) }
        let helper = scratch.appending(path: "unexpected-helper")
        try #require(fs.createFile(atPath: helper.path, contents: Data("#!/bin/sh\n: > \"$0.invoked\"\nexit 1\n".utf8),
                                   attributes: [.posixPermissions: 0o700]))
        @MainActor func open(_ store: ConfigStore) -> AppModel {
            AppModel(store: store, control: CoreControl(store: store, helper: helper, cloudflared: helper))
        }

        try await withFixture(namedExit: true) { a, _, identity, first, input in
            try await withFixture(namedExit: true) { b, _, _, second, _ in
                let probes = localProbes(first)
                @MainActor func entry(_ store: ConfigStore, _ upstream: Int, named name: String) throws -> AppModel {
                    // 旧名称和切换前的设备、主机名都不能触发组件预检、登录或启动。
                    let route = Route(name: name, endpointID: identity.id, transport: .tcp, dialPort: String(upstream),
                                      uu: UUDestination(deviceID: "unused"), hostname: "unused.example.test")
                    var config = Configuration(runtime: store.runtime, proxy: .init(listenPort: "0"),
                                               limits: .init(connectSeconds: "45"), endpoints: [identity],
                                               routes: [route], selectedRouteID: route.id, probes: probes)
                    config.policy.mode = .proxy
                    config.routePolicy = .locked
                    _ = try store.save(ConfigRecord(current: config))
                    return open(store)
                }
                let cloud = try entry(a, first.exit, named: "Cloudflare")
                let uu = try entry(b, second.exit, named: "UU 远程")
                await cloud.bootstrap()
                await uu.bootstrap()
                cloud.start()
                uu.start()
                await cloud.operation?.value
                await uu.operation?.value
                let cloudOwner = try #require(cloud.snapshot.instance)
                let uuOwner = try #require(uu.snapshot.instance)
                let cloudPort = try #require(cloud.snapshot.boundPort)
                let uuPort = try #require(uu.snapshot.boundPort)
                try #require(cloudPort != uuPort && cloudPort > 0 && uuPort > 0)
                #expect(cloudOwner.supervisorID != uuOwner.supervisorID)
                cloud.runCheck()
                uu.runCheck()
                try await wait(for: "两入口同时检查 SOCKS5、HTTP 和 CONNECT") {
                    !cloud.probe.isRunning && !uu.probe.isRunning && !cloud.isRefreshing && !uu.isRefreshing
                }
                try #require(cloud.probe.passedCount == 3 && uu.probe.passedCount == 3)
                for model in [cloud, uu] {
                    #expect(model.snapshot.metrics?.routes?.map(\.kind) == ["tcp"])
                    #expect(model.snapshot.transport == nil)
                }
                try await post(through: cloud, to: first.plain, expecting: 200)
                #expect(fs.fileExists(atPath: a.directory.appending(path: "resolved").path))
                #expect(!fs.fileExists(atPath: b.directory.appending(path: "resolved").path))
                try await post(through: uu, to: first.plain, expecting: 200)
                #expect(fs.fileExists(atPath: b.directory.appending(path: "resolved").path))

                try input.fileHandleForWriting.write(contentsOf: Data("\(cloudPort)\n".utf8))
                try await wait(for: "第一入口保留业务连接") {
                    fs.fileExists(atPath: a.directory.appending(path: "business").path)
                }
                let reopened = open(b)
                await reopened.bootstrap()
                try #require(reopened.snapshot.instance == uuOwner)
                #expect(reopened.config.selectedRoute?.dialPort == String(second.exit))
                #expect(reopened.config.selectedRoute?.name == "UU 远程")
                #expect(reopened.config.selectedRoute?.transport == .tcp)
                #expect(reopened.config.routePolicy == .locked && reopened.config.limits.connectSeconds == "45")
                #expect(reopened.snapshot.metrics?.activeCount == 0)
                do {
                    let _: ServiceSnapshot = try await reopened.control.send(
                        ControlRequest(action: .stop, expected: cloudOwner), using: b.runtime
                    )
                    Issue.record("不能用第一入口的归属停止第二入口")
                } catch let error as DesktopError {
                    #expect(error.code == "ERR_CONFLICT")
                }
                var invalid = reopened.config
                invalid.endpoints[0].tokenFile = b.directory.appending(path: "wrong.token").path
                reopened.apply(invalid)
                await reopened.operation?.value
                // 候选凭据没有通过出口认证，原来的线路和配置照常使用。
                try #require(reopened.issue != nil && reopened.confirmation == nil)
                #expect(reopened.config != invalid && reopened.snapshot.instance == uuOwner)
                #expect(try b.load().pending == nil)
                try await post(through: reopened, to: first.plain, expecting: 200)
                reopened.issue = nil
                reopened.requestStop()
                try await confirm(reopened)
                // 启动不等出口认证。之后的请求明确失败，既不借用另一入口，也不直连。
                reopened.apply(invalid)
                reopened.start()
                await reopened.operation?.value
                try #require(reopened.snapshot.state == .listening && reopened.config == invalid)
                try await post(through: reopened, to: first.plain, expecting: 502)
                reopened.runCheck()
                try await wait(for: "第二入口认证失败") { !reopened.probe.isRunning && !reopened.isRefreshing }
                #expect(reopened.probe.failure?.code == "ERR_TUNNEL_AUTH")
                reopened.requestStop()
                try await confirm(reopened)
                #expect(reopened.snapshot.state == .absent)

                await cloud.syncStatus()
                #expect(cloud.snapshot.instance == cloudOwner && cloud.snapshot.boundPort == cloudPort)
                #expect(cloud.snapshot.metrics?.activeCount == 1)
                #expect(!fs.fileExists(atPath: a.directory.appending(path: "released").path))
                try await post(through: cloud, to: first.plain, expecting: 200)
                cloud.requestStop()
                try await confirm(cloud)
                #expect(!fs.fileExists(atPath: helper.path + ".invoked"))
            }
        }
    }

    @Test(.enabled(if: TestCore.isAvailable))
    func managedCloudflareAndUUShareOneConsoleButNotTheirTraffic() async throws {
        let fs = FileManager.default
        try await withFixture(namedExit: true) { a, runtime, identity, first, _ in
            try await withFixture(namedExit: true) { b, _, _, second, _ in
                let hostname = "access.example.test"
                let route = Route(name: "内置 Access", endpointID: identity.id, transport: .cloudflare, hostname: hostname)
                var config = Configuration(runtime: runtime, proxy: .init(listenPort: "0"),
                                           limits: .init(connectSeconds: "45"), endpoints: [identity],
                                           routes: [route], selectedRouteID: route.id, probes: localProbes(first))
                config.policy.mode = .proxy
                config.routePolicy = .locked
                _ = try a.save(ConfigRecord(current: config, entryName: "Cloudflare"))
                let collection = EntryCollection(store: a) { store in
                    let control = CoreControl(store: store, helper: a.directory.appending(path: "uu-client"),
                                              cloudflared: a.directory.appending(path: "cloudflared"))
                    return AppModel(store: store, control: control)
                }
                defer { collection.endMonitoring() }
                let cloud = collection.primary
                await cloud.bootstrap()
                try fs.createDirectory(at: a.cloudflareDirectory, withIntermediateDirectories: false)
                let access = a.cloudflareDirectory.appending(path: "script.json")
                try Data(#"{"forward":\#(first.exit)}"#.utf8).write(to: access)
                let login = ControlRequest(action: .cloudflareLogin, cloudflare: .init(hostname: hostname))
                let _: EmptyResponse = try await cloud.control.send(login, using: runtime)

                collection.add(name: "UU", port: "0", copyCurrent: true)
                try #require(collection.entries.count == 2)
                let uu = collection.selected.model
                await uu.bootstrap()
                try fs.createDirectory(at: uu.store.uuDirectory, withIntermediateDirectories: false)
                let script = uu.store.uuDirectory.appending(path: "script.json")
                try Data(#"{"identity":"login_required"}"#.utf8).write(to: script)
                await uu.uu.load(using: runtime)
                try #require(uu.uu.identity == .loginRequired)
                uu.uu.signIn(using: runtime)
                try await wait(for: "内置 UU 模拟授权") { if case .code = uu.uu.login { true } else { false } }
                try Data(#"{"scan":"confirmed","forward":\#(second.exit)}"#.utf8).write(to: script, options: .atomic)
                try await wait(for: "内置 UU 模拟设备") { !uu.uu.isSigningIn && !uu.uu.isLoading }
                let device = try #require(uu.uu.devices.first)
                var other = uu.config
                other.routes[0].name = "内置 UU"
                other.routes[0].transport = .uu
                other.routes[0].hostname = nil
                other.routes[0].uu = UUDestination(deviceID: device.id, deviceName: device.name ?? "",
                                                  port: String(second.exit))
                uu.apply(other)
                try #require(uu.config.selectedRoute?.transport == .uu)
                for model in [cloud, uu] {
                    try #require(model.config.routePolicy == .locked && model.config.policy.mode == .proxy)
                    #expect(model.config.launchConfig?.inbound.connectTimeoutMs == 45_000)
                }
                try await withRunningEntries([cloud, uu]) {
                    let cloudPort = try #require(cloud.snapshot.boundPort)
                    let uuPort = try #require(uu.snapshot.boundPort)
                    let owner = try #require(uu.snapshot.instance)
                    try #require(cloudPort > 0 && uuPort > 0 && cloudPort != uuPort)
                    cloud.runCheck()
                    uu.runCheck()
                    try await wait(for: "两个内置组件同时完成三种代理检查") {
                        !cloud.probe.isRunning && !uu.probe.isRunning && !cloud.isRefreshing && !uu.isRefreshing
                    }
                    try #require(cloud.probe.passedCount == 3 && uu.probe.passedCount == 3)
                    #expect(cloud.snapshot.metrics?.routes?.first?.kind == "cloudflare")
                    #expect(uu.uuStatus?.session == .connected)
                    try await post(through: cloud, to: first.plain, expecting: 200)
                    #expect(fs.fileExists(atPath: a.directory.appending(path: "resolved").path))
                    #expect(!fs.fileExists(atPath: b.directory.appending(path: "resolved").path))
                    try await post(through: uu, to: first.plain, expecting: 200)
                    #expect(fs.fileExists(atPath: b.directory.appending(path: "resolved").path))

                    try Data(#"{"error":"denied"}"#.utf8).write(to: access, options: .atomic)
                    try await post(through: cloud, to: first.plain, expecting: 502)
                    try await post(through: uu, to: first.plain, expecting: 200)
                    cloud.requestStop()
                    try await confirm(cloud)
                    try #require(cloud.snapshot.state == .absent)
                    await uu.syncStatus()
                    #expect(uu.snapshot.instance == owner && uu.snapshot.boundPort == uuPort)
                    try await post(through: uu, to: first.plain, expecting: 200)
                }
            }
        }
    }

    /// 经入口向只有出口认识的名称提交一次普通请求。事件记录最终去向，不是拨号历史；
    /// 是否尝试本机解析由入口和选路测试分别观察解析器调用。
    private func post(through model: AppModel, to target: Int, expecting status: Int) async throws {
        try await wait(for: "先前的采样") { !model.isRefreshing }
        await model.syncStatus()
        let owner = try #require(model.snapshot.instance)
        let runID = try #require(owner.runID)
        let cursor = try #require(model.snapshot.cursor)
        try #require(cursor.supervisorID == owner.supervisorID)
        let address = "only-at-exit.test:\(target)"
        let priorReceipts = Set(model.snapshot.metrics?.recentClosed?.map(\.tunnelID) ?? [])
        let client = Process()
        client.executableURL = URL(fileURLWithPath: try TestCore.lab())
        client.environment = ["PATH": "/usr/bin:/bin"]
        client.arguments = ["post", String(try #require(model.snapshot.boundPort)), String(target), String(status)]
        try client.run()
        defer { if client.isRunning { client.terminate(); client.waitUntilExit() } }
        try await wait(for: "普通 HTTP 请求完成") { !client.isRunning }
        try #require(client.terminationStatus == 0)
        // 同一目标可能连续请求多次；只接受当前实例在本次请求之后新增的事件，以及同一连接的回执。
        let expected = status == 200 ? ["tunnel.opened", "tunnel.closed"] : ["tunnel.failed"]
        let deadline = ContinuousClock.now + .seconds(4)
        var events: [LogEvent] = []
        var receipt: TunnelRow?
        repeat {
            await model.syncStatus()
            events = model.activity.recent.reversed().filter {
                $0.supervisorID == cursor.supervisorID && $0.runID == runID && $0.seq > cursor.seq &&
                    $0.source == "client" && $0.target == address
            }
            receipt = model.snapshot.metrics?.recentClosed?.first {
                $0.target == address && $0.tunnelID == events.first?.tunnelID
            }
            if events.count >= expected.count && (status != 200 || receipt != nil) { break }
            try await Task.sleep(for: .milliseconds(20))
        } while ContinuousClock.now < deadline
        try #require(model.snapshot.instance == owner)
        try #require(events.map(\.kind) == expected)
        let tunnelID = try #require(events.first?.tunnelID)
        try #require(!priorReceipts.contains(tunnelID))
        #expect(events.allSatisfy {
            $0.tunnelID == tunnelID && $0.action == "proxy" && $0.routeID == model.config.selectedRouteID
        })
        guard status == 200 else {
            #expect(receipt == nil)
            return
        }
        // 短连接结束后仍要留下回执，其中有查找来源应用所需的两端地址。
        let closed = try #require(receipt)
        #expect(closed.action == "proxy" && closed.routeID == model.config.selectedRouteID)
        #expect(closed.phase == "closed" && closed.upBytes > 0 && closed.downBytes > 0)
        #expect(closed.peerHost == "127.0.0.1" && closed.localHost == "127.0.0.1")
        #expect(closed.localPort == model.snapshot.boundPort && closed.peerPort != nil && closed.realIP == nil)
    }

    @Test(.enabled(if: TestCore.isAvailable))
    func portableBackupNeedsFreshIdentityBeforeBothEntriesCanServeTraffic() async throws {
        let fs = FileManager.default
        let scratch = fs.temporaryDirectory.appending(path: "move-\(UUID())", directoryHint: .isDirectory)
        try fs.createDirectory(at: scratch, withIntermediateDirectories: false)
        defer { try? fs.removeItem(at: scratch) }
        try await withFixture(namedExit: true) { direct, runtime, identity, first, _ in
            try await withFixture(namedExit: true) { fixture, freshRuntime, replacement, second, _ in
                // 映射由测试单独持有，两个工作区都只能使用它提供的 TCP 端口。
                let mapping = Process()
                mapping.executableURL = fixture.directory.appending(path: "cloudflared")
                mapping.currentDirectoryURL = scratch
                mapping.arguments = ["access", "tcp", "--hostname", "mapping.example.test", "--url", "127.0.0.1:0"]
                mapping.environment = ["PATH": "/usr/bin:/bin", "HOME": scratch.path]
                let script = scratch.appending(path: "script.json")
                let forward = Data(#"{"forward":\#(second.exit)}"#.utf8)
                try forward.write(to: script)
                try mapping.run()
                defer { if mapping.isRunning { mapping.terminate(); mapping.waitUntilExit() } }
                let report = scratch.appending(path: "runs.jsonl")
                try await wait(for: "独立映射监听") {
                    !mapping.isRunning || (try? Data(contentsOf: report).last) == 0x0A
                }
                try #require(mapping.isRunning)
                let invocation = try JSONDecoder().decode(AccessInvocation.self, from: Data(contentsOf: report))
                let mappingPort = try #require(invocation.port)
                #expect(invocation.pid == mapping.processIdentifier)
                let connections = scratch.appending(path: "connections")
                let markers = [direct, fixture].map { $0.directory.appending(path: "resolved") }

                let old = ConfigStore(directory: scratch.appending(path: "old"), runtime: runtime)
                let managed = try await IdentityLibrary(store: old).importFiles(for: identity, using: AppModel(store: old))
                let route = Route(name: "直连出口", endpointID: managed.id, dialPort: String(first.exit))
                var config = Configuration(runtime: runtime, proxy: .init(listenPort: "0"),
                                           limits: .init(connectSeconds: "45"), endpoints: [managed],
                                           routes: [route], selectedRouteID: route.id)
                config.policy.mode = .proxy
                config.routePolicy = .locked
                _ = try old.save(ConfigRecord(current: config, entryName: "第一入口"))
                let collection = EntryCollection(store: old)
                defer { collection.endMonitoring() }
                await collection.primary.bootstrap()
                collection.add(name: "第二入口", port: "0", copyCurrent: true)
                try #require(collection.entries.count == 2)
                let other = collection.selected.model
                await other.bootstrap()
                var alternate = other.config
                alternate.routes[0].name = "已有映射"
                alternate.routes[0].dialPort = String(mappingPort)
                other.apply(alternate)
                try await checkBothEntries(collection, first: first, mappingPort: mappingPort,
                                           markers: markers, script: script, forward: forward)
                try #require(mapping.isRunning)
                let beforeRestore = try Data(contentsOf: connections).count
                #expect(beforeRestore > 0)
                let data = try collection.exportBackup()
                let document = String(decoding: data, as: UTF8.self)
                #expect(!document.contains(old.directory.path) && !document.contains(runtime.corePath))
                let portable = try ConfigurationBackup.read(data)
                try fs.moveItem(at: old.directory, to: scratch.appending(path: "offline"))

                let fresh = ConfigStore(directory: scratch.appending(path: "new"), runtime: freshRuntime)
                let restored = EntryCollection(store: fresh)
                defer { restored.endMonitoring() }
                await restored.primary.bootstrap()
                try restored.restore(portable)
                try #require(restored.entries.count == 2)
                let media = scratch.appending(path: "media")
                try fs.createDirectory(at: media, withIntermediateDirectories: false)
                let ca = media.appending(path: "ca.pem")
                let token = media.appending(path: "client.token")
                try fs.copyItem(at: URL(fileURLWithPath: replacement.caFile), to: ca)
                try fs.copyItem(at: URL(fileURLWithPath: replacement.tokenFile), to: token)
                for entry in restored.entries {
                    let model = entry.model
                    await model.bootstrap()
                    try #require(model.snapshot.state == .absent && model.record.pending == nil)
                    #expect(model.record.configRevision == nil && model.snapshot.instance == nil)
                    var endpoint = try #require(model.config.selectedEndpoint)
                    #expect(endpoint.caFile.isEmpty && endpoint.tokenFile.isEmpty && endpoint.requiresPrivateCA == true)
                    #expect(model.config.launchConfig == nil)
                    model.start()
                    await model.operation?.value
                    try #require(model.snapshot.state == .absent && model.issue != nil)
                    #expect(!fs.fileExists(atPath: model.stateDir.appending(path: "client.pid").path))

                    endpoint.caFile = ca.path
                    endpoint.tokenFile = token.path
                    let library = IdentityLibrary(store: model.store)
                    let imported = try await library.importFiles(for: endpoint, using: model)
                    #expect(library.isManaged(imported.tokenFile) && library.isManaged(imported.caFile))
                    var linked = model.config
                    linked.upsert(imported)
                    model.apply(linked)
                    try #require(model.config.selectedEndpoint == imported)
                }
                // 旧机资料与传入文件均不可用，重开后只能依靠新用户目录内的托管副本。
                try fs.removeItem(at: media)
                let reopened = EntryCollection(store: fresh)
                defer { reopened.endMonitoring() }
                for entry in reopened.entries { await entry.model.bootstrap() }
                try await checkBothEntries(reopened, first: first, mappingPort: mappingPort,
                                           markers: markers, script: script, forward: forward)
                #expect(mapping.isRunning)
                #expect(try Data(contentsOf: connections).count > beforeRestore)
            }
        }
    }

    private func checkBothEntries(_ collection: EntryCollection, first: Ports, mappingPort: Int,
                                  markers: [URL], script: URL, forward: Data) async throws {
        try #require(collection.entries.count == 2)
        let models = collection.entries.map(\.model)
        for (index, model) in models.enumerated() {
            let route = try #require(model.config.selectedRoute)
            #expect(collection.entries[index].name == (index == 0 ? "第一入口" : "第二入口"))
            #expect(route.name == (index == 0 ? "直连出口" : "已有映射"))
            #expect(route.transport == .tcp && route.transport.title == "通用 TCP")
            #expect(route.dialPort == String(index == 0 ? first.exit : mappingPort))
            #expect(model.config.limits.connectSeconds == "45" && model.config.proxy.listenPort == "0")
            try #require(model.config.policy.mode == .proxy && model.config.routePolicy == .locked)
        }
        try await withRunningEntries(models) {
            // 健康检查也会连接映射端口；只有业务目标在指定出口解析才能证明实际走向。
            @MainActor func request(_ index: Int, expecting status: Int) async throws {
                try await post(through: models[index], to: first.plain, expecting: status)
                let resolved = markers.filter { FileManager.default.fileExists(atPath: $0.path) }
                #expect(resolved == (status == 200 ? [markers[index]] : []))
                for marker in resolved { try FileManager.default.removeItem(at: marker) }
            }
            try await request(0, expecting: 200)
            try await request(1, expecting: 200)
            try Data(#"{"error":"fail"}"#.utf8).write(to: script, options: .atomic)
            try await request(1, expecting: 502)
            try await request(0, expecting: 200)
            try forward.write(to: script, options: .atomic)
            try await request(1, expecting: 200)
            for model in models {
                #expect(!FileManager.default.fileExists(atPath: model.store.uuDirectory.path))
                #expect(!FileManager.default.fileExists(atPath: model.store.cloudflareDirectory.path))
            }
        }
    }

    func withRunningEntries(_ models: [AppModel], check: () async throws -> Void) async throws {
        for model in models { model.start() }
        for model in models { await model.operation?.value }
        do {
            for model in models { try #require(model.snapshot.state == .listening) }
            try await check()
            for model in models where model.snapshot.state != .absent {
                model.requestStop()
                try await confirm(model)
                try #require(model.snapshot.state == .absent)
            }
        } catch {
            // 附加入口不在出口夹具默认回收的状态目录中。
            for model in models {
                if let owner = model.snapshot.instance { try? await model.stop(owner) }
            }
            throw error
        }
    }

    @Test(.enabled(if: TestCore.isAvailable))
    func periodicConnectDoesNotOverwriteFullDiagnosticsOrCountAsTraffic() async throws {
        try await withFixture { store, runtime, endpoint, ports, _ in
            let route = Route(name: "测试线路", endpointID: endpoint.id, dialPort: String(ports.exit))
            let site = "https://127.0.0.1:\(ports.secure)"
            let full = ProbeOptions(mode: .full,
                                    connect: ProbeTarget(url: site + "/ok", expectedText: "local-fixture"),
                                    socks: ProbeTarget(url: site + "/missing"),
                                    http: ProbeTarget(url: "http://127.0.0.1:\(ports.plain)/ok"))
            let config = Configuration(runtime: runtime, proxy: .init(listenPort: "0"), endpoints: [endpoint],
                                       routes: [route], selectedRouteID: route.id, probes: full)
            _ = try store.save(ConfigRecord(current: config))
            var time = ContinuousClock.now
            let monitor = PeriodicProbe(now: { time })
            let collection = EntryCollection(store: store) { AppModel(store: $0, periodicProbe: monitor) }
            let model = collection.primary
            collection.startMonitoring()
            defer { collection.endMonitoring() }
            try await wait(for: "首次采样") { !model.initialRefresh }
            try await withRunningEntries([model]) {
                model.runCheck()
                try await wait(for: "手动完整检查") { !model.probe.isRunning && !model.isRefreshing }
                let manual = try #require(model.probe.request?.probeID)
                try #require(model.probe.failure?.httpStatus == 404)
                model.probe.selectedID = "http"
                let ui = MountedConsole(model, content: DiagnosticsView())
                defer { ui.unmount() }
                try #require(ui.switches.count == 1)
                let toggle = try #require(ui.switches.first)
                #expect(toggle.state == .off && toggle.isEnabled)
                toggle.state = .on
                try #require(toggle.sendAction(toggle.action, to: toggle.target))
                try await ui.waitUntil { model.record.periodicProbeSeconds == 60 }
                await model.periodicProbe.task?.value
                let automatic = try #require(model.periodicProbe.result)
                let id = try #require(automatic.request?.probeID)
                #expect(id != manual && automatic.request?.mode == .quick)
                #expect(automatic.passed == true && automatic.selectedResult?.httpStatus == 200)
                #expect(model.latestProbe === automatic)
                #expect(model.probe.request?.probeID == manual && model.probe.selectedID == "http")
                #expect(model.probe.failure?.httpStatus == 404 && model.config.probes == full)
                try await ui.waitUntil { ui.selectedSegment(containing: "最近定时检查") == "最近手动检查" }
                // 只推进时钟，不点检查也不主动刷新，让入口监控自行派发下一轮。
                model.setPeriodicProbe(seconds: 30)
                #expect(monitor.result === automatic && monitor.task == nil)
                time += .seconds(30)
                try await wait(for: "下一轮定时检查") {
                    guard let next = monitor.result else { return false }
                    return next.passed == true && next.request?.probeID != id
                }
                #expect(model.probe.request?.probeID == manual && model.probe.selectedID == "http")
                await model.syncStatus()
                model.showLogs(probeID: id, caseID: nil)
                let rows = model.activity.logRows.filter { $0.kind == "probe.succeeded" }
                #expect(rows.map(\.caseID) == ["connect"])
                #expect(model.snapshot.metrics?.activeCount == 0)
                #expect(model.snapshot.metrics?.upBytes == 0 && model.snapshot.metrics?.downBytes == 0)

                var invalidBody = full
                invalidBody.connect.expectedText = "not-in-the-fixture"
                try #require(model.saveProbes(invalidBody))
                await model.syncStatus()
                await model.periodicProbe.task?.value
                #expect(model.latestProbe.failure?.code == "ERR_BODY_MISMATCH")
                #expect(!model.diagnosticReport.contains("not-in-the-fixture"))
            }
        }
    }

    /// 绑定一次再释放，取得此刻空闲的回环端口。
    private func freePort() throws -> Int {
        let fd = Darwin.socket(AF_INET, SOCK_STREAM, 0)
        try #require(fd >= 0)
        defer { close(fd) }
        var address = sockaddr_in()
        address.sin_family = sa_family_t(AF_INET)
        address.sin_addr.s_addr = inet_addr("127.0.0.1")
        var length = socklen_t(MemoryLayout<sockaddr_in>.size)
        let result = withUnsafeMutablePointer(to: &address) {
            $0.withMemoryRebound(to: sockaddr.self, capacity: 1) {
                Darwin.bind(fd, $0, length) == 0 ? getsockname(fd, $0, &length) : -1
            }
        }
        try #require(result == 0)
        return Int(UInt16(bigEndian: address.sin_port))
    }

    @Test(.enabled(if: TestCore.isAvailable))
    func thisMacServesClientsWithAnIdentityOfItsOwn() async throws {
        try await withFixture { store, runtime, _, ports, _ in
            let exits = ExitStore(store)
            let exit = ExitModel(store: exits, runtime: runtime, control: CoreControl(store: store, target: .exit(exits)))
            defer { exit.endMonitoring() }
            @MainActor func settled() async throws {
                await exit.operation?.value
                let issue = exit.issue
                try #require(issue == nil)
            }
            var settings = ExitSettings(name: "书房 Mac", serverName: "mac.test")
            settings.port = String(try freePort())
            exit.issueIdentity(for: settings)
            try await settled()
            try await wait(for: "首次读取出口状态") { exit.snapshot.state != .loading }
            try #require(exit.canStart)
            exit.start()
            try await settled()
            let owner = try #require(exit.snapshot.instance)
            do {
                exit.verify()
                try await settled()
                #expect(exit.verification?.capabilities == .init(udp: false, ip: false), "macOS 出口不提供 IP 隧道")

                let material = store.directory.appending(path: "material")
                try exit.exportMaterial(to: material)
                let good = Endpoint(name: "书房 Mac", serverName: "mac.test",
                                    caFile: material.appending(path: "ca.pem").path,
                                    tokenFile: material.appending(path: "client.token").path)
                var bad = good
                bad.id = UUID().uuidString
                bad.name = "凭据不符"
                bad.tokenFile = store.directory.appending(path: "wrong.token").path
                let line = Route(name: "本机", endpointID: good.id, dialPort: settings.port)
                let refused = Route(name: "不符", endpointID: bad.id, dialPort: settings.port)
                var config = Configuration(runtime: runtime, proxy: .init(listenPort: "0"), endpoints: [good, bad],
                                           routes: [line, refused], selectedRouteID: line.id)
                config.policy.mode = .proxy
                config.routePolicy = .locked
                config.probes = ProbeOptions(connect: ProbeTarget(url: "https://127.0.0.1:\(ports.secure)/ok",
                                                                  expectedText: "local-fixture"))
                _ = try store.save(ConfigRecord(current: config))
                let model = AppModel(store: store)
                await model.bootstrap()
                try await withRunningEntries([model]) {
                    model.runCheck()
                    try await wait(for: "经这台 Mac 的出口访问目标") { !model.probe.isRunning && !model.isRefreshing }
                    try #require(model.probe.passed == true)
                    try await wait(for: "出口一侧的计量") { (exit.snapshot.metrics?.totals.connections ?? 0) > 0 }
                    let served = try #require(exit.snapshot.metrics?.totals)
                    #expect(served.upBytes > 0 && served.downBytes > 0)
                    #expect(exit.recent.contains { $0.kind == "exit.opened" && $0.target == "127.0.0.1:\(ports.secure)" })

                    // 凭据不符时在认证阶段就被拒绝，出口没有替它连接任何目标。
                    model.choose(.route(id: refused.id))
                    await model.operation?.value
                    #expect(model.issue != nil && model.config.outbound == .route(id: line.id))
                    model.issue = nil
                    let seen = exit.snapshot.metrics
                    try await wait(for: "出口下一次采样") { exit.snapshot.metrics != nil && exit.snapshot.metrics?.active.isEmpty == true }
                    #expect(exit.snapshot.metrics?.totals.connections == seen?.totals.connections)
                }
                // 停止本地代理不影响出口，两者的状态目录和进程互不相干。
                #expect(model.snapshot.state == .absent && exit.snapshot.instance == owner)
                #expect(exits.stateDirectory != store.stateDirectory)
                exit.stop()
                try await settled()
                #expect(exit.snapshot.state == .absent)
                #expect(!FileManager.default.fileExists(atPath: exits.stateDirectory.appending(path: "server.pid").path))
            } catch {
                exit.endMonitoring()
                exit.stop()
                await exit.operation?.value
                throw error
            }
        }
    }

    @Test(.enabled(if: TestCore.isAvailable))
    func wizardProbesBusinessSwitchAndReopen() async throws {
        try await withFixture(namedExit: true, checkProxy)
    }

    private func checkProxy(store: ConfigStore, runtime: RuntimeConfig, fixtureID: Endpoint,
                            ports: Ports, input: Pipe) async throws {
        let fs = FileManager.default
        let ca = fixtureID.caFile
        func path(_ name: String) -> String { store.directory.appendingPathComponent(name).path }
        let proxy = ProxyConfig(listenPort: "0")
        let route = Route(name: "测试线路", endpointID: fixtureID.id, transport: .tcp, dialPort: String(ports.exit))
        let site = "https://127.0.0.1:\(ports.secure)"
        let quick = ProbeOptions(connect: ProbeTarget(url: site + "/ok", expectedText: "local-fixture"))
        let draft = WizardDraft(step: 3, runtime: runtime, endpoint: fixtureID, route: route, proxy: proxy, probes: quick)
        var initial = Configuration(runtime: runtime)
        initial.policy.mode = .proxy
        _ = try store.save(ConfigRecord(current: initial, wizard: draft))
        let model = AppModel(store: store)
        await model.bootstrap()
        #expect(model.showWizard)
        #expect(model.snapshot.state == .absent)
        _ = try await model.checkRuntime(runtime)
        try await model.checkEndpoint(fixtureID, runtime: runtime)
        model.launchWizard(check: true)
        await model.operation?.value
        try #require(model.issue == nil)
        try #require(model.snapshot.state == .listening)
        let original = try #require(model.snapshot.instance)
        let port = try #require(model.snapshot.boundPort)
        #expect(port > 0)
        #expect(model.address == "127.0.0.1:\(port)")
        try await wait(for: "引导检查") { !model.probe.isRunning && !model.isRefreshing }
        try #require(model.probe.passed == true)
        let first = try #require(model.probe.request?.probeID)
        model.finishWizard()

        // URLComponents 接受这个主机，但内核的 URL 解析在拨号前拒绝它。
        let invalid = ProbeOptions(connect: ProbeTarget(url: "https://127.0.0.999:443/"))
        try #require(model.saveProbes(invalid))
        model.runCheck()
        try await wait(for: "检查参数拒绝") { !model.probe.isRunning }
        #expect(model.probe.repair == .target && !model.probe.resultUnavailable)
        #expect(model.probe.results.isEmpty && model.snapshot.instance == original)

        var full = quick
        full.mode = .full
        full.http.url = "http://127.0.0.1:\(ports.plain)/ok"
        full.socks.url = site + "/missing"
        try #require(model.saveProbes(full))
        model.runCheck()
        try await wait(for: "分项检查") { !model.probe.isRunning && !model.isRefreshing }
        #expect(model.probe.passedCount == 2)
        #expect(model.probe.failure?.httpStatus == 404)
        #expect(model.probe.failure?.stage == .response)
        let second = try #require(model.probe.request?.probeID)
        #expect(second != first)
        await model.syncStatus()
        model.showLogs(probeID: second, caseID: "connect")
        let rows = model.activity.logRows
        #expect(rows.contains { $0.kind == "probe.succeeded" })
        #expect(rows.allSatisfy { $0.probeID == second && $0.caseID == "connect" })
        #expect(model.snapshot.metrics?.activeCount == 0)
        #expect(model.snapshot.metrics?.upBytes == 0)
        #expect(model.snapshot.metrics?.downBytes == 0)

        try #require(model.saveProbes(ProbeOptions(connect: ProbeTarget(url: site + "/pending"))))
        model.runCheck()
        try await wait(for: "目标收到检查") { fs.fileExists(atPath: path("waiting")) }
        model.probe.cancel()
        try await wait(for: "目标收到取消") { fs.fileExists(atPath: path("cancelled")) }
        #expect(model.probe.cancelled)
        try #require(model.saveProbes(quick))
        try input.fileHandleForWriting.write(contentsOf: Data("named \(port)\n".utf8))
        try await wait(for: "业务收到正文") { fs.fileExists(atPath: path("business")) && !model.isRefreshing }
        await model.syncStatus()
        let active = try #require(model.snapshot.metrics)
        #expect(active.activeCount == 1)
        let business = try #require(active.tunnels.first)
        try #require(business.routeID == route.id)
        #expect(active.tunnels.first?.port == ports.plain)
        #expect(active.upBytes > 0 && active.downBytes > 0)

        // 出口身份不匹配的线路可以保存，但不能切换过去。原来的出口和已有连接照常使用。
        let other = Endpoint(name: "凭据不匹配", serverName: "localhost", caFile: ca, tokenFile: path("wrong.token"))
        let next = Route(name: "第二条线路", endpointID: other.id, transport: .tcp, dialPort: String(ports.exit))
        var changed = model.config
        changed.upsert(other)
        changed.upsert(next)
        model.apply(changed)
        await model.operation?.value
        let owner = try #require(model.snapshot.instance)
        #expect(model.config == changed && owner.sharesListener(with: original))
        model.choose(.route(id: next.id))
        await model.operation?.value
        #expect(model.snapshot.instance == owner && model.config == changed)
        #expect(model.issue != nil && model.failedOutbound == .route(id: next.id))
        #expect(try store.load().pending == nil && !fs.fileExists(atPath: path("released")))
        model.issue = nil

        // 本机直连使用同一个监听，已有连接留在原来的出口上。
        model.choose(.local)
        await model.operation?.value
        try #require(model.issue == nil && model.config.usesLocal)
        #expect(model.snapshot.instance?.sharesListener(with: original) == true && model.snapshot.routeID == "")
        #expect(model.snapshot.boundPort == port && model.snapshot.routeIDs == [])
        #expect(model.config.selectedRouteID == route.id && model.probe.passed == nil)
        model.runCheck()
        try await wait(for: "本机直连检查") { !model.probe.isRunning && !model.isRefreshing }
        #expect(model.probe.passed == true && model.probe.status(at: .direct) == .passed)
        await model.syncStatus()
        #expect(model.snapshot.metrics?.activeCount == 1)
        #expect(model.snapshot.metrics?.tunnels.first?.tunnelID == business.tunnelID)
        #expect(model.snapshot.metrics?.tunnels.first?.routeID == route.id)

        model.choose(.automatic(endpointID: fixtureID.id))
        await model.operation?.value
        try #require(model.issue == nil && model.config.outbound == .automatic(endpointID: fixtureID.id))
        model.runCheck()
        try await wait(for: "切回出口后检查") { !model.probe.isRunning && !model.isRefreshing }
        #expect(model.probe.passed == true && model.probe.status(at: .authentication) == .passed)
        #expect(model.snapshot.instance?.sharesListener(with: original) == true)
        #expect(!fs.fileExists(atPath: path("released")))

        let kept = try #require(model.snapshot.instance)
        model.requestQuit()
        try await confirm(model)
        let reopened = AppModel(store: store)
        await reopened.bootstrap()
        #expect(reopened.snapshot.instance == kept)
        #expect(reopened.snapshot.metrics?.activeCount == 1)
        #expect(reopened.probe.passed == nil)
        reopened.requestStop()
        try await confirm(reopened)
        #expect(reopened.snapshot.state == .absent)
        try await wait(for: "停止释放旧连接") { fs.fileExists(atPath: path("released")) }
    }
}
