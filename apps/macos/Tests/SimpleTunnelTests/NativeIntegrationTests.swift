import AppKit
import Darwin
import Foundation
import Testing
@testable import SimpleTunnel

private let environment = ProcessInfo.processInfo.environment

@MainActor
@Suite(.timeLimit(.minutes(1)))
struct NativeIntegrationTests {
    private struct Ports: Decodable {
        let exit: Int
        let plain: Int
        let secure: Int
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

    // 正常的 Swift 单测不启动本机服务；显式提供隔离源码副本及 Node 时才进行回环联调。
    private func withFixture(_ check: (ConfigStore, RuntimeConfig, Endpoint, Ports, Pipe) async throws -> Void) async throws {
        let root = try #require(environment["SIMPLE_TUNNEL_FIXTURE_ROOT"])
        let node = try #require(environment["SIMPLE_TUNNEL_TEST_NODE"])
        let fs = FileManager.default
        let directory = fs.temporaryDirectory.appendingPathComponent("Simple Tunnel \(UUID())")
        try fs.createDirectory(at: directory, withIntermediateDirectories: false)
        defer { try? fs.removeItem(at: directory) }
        func path(_ name: String) -> String { directory.appendingPathComponent(name).path }

        let fixture = Process()
        let input = Pipe()
        fixture.executableURL = URL(fileURLWithPath: node)
        fixture.currentDirectoryURL = directory
        fixture.arguments = [root + "/test/fixtures/desktop-native.js"]
        fixture.environment = ["PATH": "/usr/bin:/bin", "HOME": directory.path,
                               "TUNNEL_STATE_DIR": path("state"), "TUNNEL_ENV": path("unused.env")]
        fixture.standardInput = input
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

        // 检查目标也使用公开证书，只向本次 Node 进程加信任；不修改系统信任或关闭证书校验。
        let ca = root + "/test/fixtures/tls-ca.pem"
        func quote(_ value: String) -> String { "'" + value.replacingOccurrences(of: "'", with: "'\\''") + "'" }
        let wrapper = "#!/bin/sh\nexport NODE_EXTRA_CA_CERTS=\(quote(ca))\nexec \(quote(node)) \"$@\"\n"
        try #require(fs.createFile(atPath: path("node"), contents: Data(wrapper.utf8), attributes: [.posixPermissions: 0o700]))
        // 内置 UU 组件的替身把会话直接接到测试出口，不连接任何 UU 服务。
        let helper = "#!/bin/sh\nexec \(quote(node)) \(quote(root + "/test/fixtures/uu-helper.js")) \"$@\"\n"
        try #require(fs.createFile(atPath: path("uu-client"), contents: Data(helper.utf8), attributes: [.posixPermissions: 0o700]))
        let runtime = RuntimeConfig(nodePath: path("node"), projectPath: root)
        let fixtureID = Endpoint(name: "测试出口", serverName: "localhost", caFile: ca, tokenFile: path("client.token"))
        try await check(ConfigStore(directory: directory), runtime, fixtureID, ports, input)
    }

    /// 适配器由脚本代替、不需要 Node 的项目。入口文件由用例放在给出的路径。
    private func withStubProject(_ check: (AppModel, RuntimeConfig, String) async throws -> Void) async throws {
        let fs = FileManager.default
        let directory = fs.temporaryDirectory.appending(path: "Simple Tunnel \(UUID())", directoryHint: .isDirectory)
        try fs.createDirectory(at: directory, withIntermediateDirectories: false)
        defer { try? fs.removeItem(at: directory) }
        func path(_ name: String) -> String { directory.appending(path: name).path }
        let adapter = """
        #!/bin/sh
        read -r request
        id=${request#*\\"requestID\\":\\"}
        printf '{"requestID":"%s","outcome":"succeeded","data":{"version":"24.22.1"}}\\n' "${id%%\\"*}"
        """
        try #require(fs.createFile(atPath: path("node"), contents: Data(adapter.utf8), attributes: [.posixPermissions: 0o700]))
        let store = ConfigStore(directory: directory.appending(path: "data", directoryHint: .isDirectory))
        let model = AppModel(store: store, control: NodeControl(store: store))
        try await check(model, RuntimeConfig(nodePath: path("node"), projectPath: directory.path), path("desktop.js"))
    }

    /// 命名管道让首次读取停住，与系统询问能否访问“文稿”时相同。
    @Test func waitingForFolderPermissionDoesNotStartOrFailTheAdapter() async throws {
        try await withStubProject { model, runtime, entry in
            try #require(mkfifo(entry, 0o600) == 0)
            let check = Task { try await model.checkRuntime(runtime) }
            try await Task.sleep(for: .milliseconds(200))
            #expect(!FileManager.default.fileExists(atPath: model.stateDir.path))
            // 只有读端已经打开时才能写入，因此成功即表示读取确实停在这里，并就此放行。
            try await wait(for: "首次读取") {
                let answer = open(entry, O_WRONLY | O_NONBLOCK)
                if answer >= 0 { close(answer) }
                return answer >= 0
            }
            #expect(try await check.value == "v24.22.1")
        }
    }

    /// 用户拒绝后，打开项目文件得到 EPERM。普通用户打开这个设备文件时得到同样的错误。
    @Test func refusedFolderPermissionIsReportedForTheProject() async throws {
        try await withStubProject { model, runtime, entry in
            try FileManager.default.createSymbolicLink(atPath: entry, withDestinationPath: "/dev/fsevents")
            do {
                _ = try await model.checkRuntime(runtime)
                Issue.record("读取被拒绝时应当报错")
            } catch let error as DesktopError {
                #expect(error.code == "ERR_PROJECT" && error.field == "projectPath")
            }
            #expect(!FileManager.default.fileExists(atPath: model.stateDir.path))
        }
    }

    @Test(.enabled(if: environment["SIMPLE_TUNNEL_FIXTURE_ROOT"] != nil))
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

    @Test(.enabled(if: environment["SIMPLE_TUNNEL_FIXTURE_ROOT"] != nil))
    func staleSocketCleanupSharesOwnershipOfTheStateDirectory() async throws {
        try await withFixture { store, runtime, endpoint, ports, _ in
            let route = Route(name: "测试线路", endpointID: endpoint.id, dialPort: String(ports.exit))
            let config = Configuration(runtime: runtime, proxy: .init(listenPort: "0"), endpoints: [endpoint],
                                       routes: [route], selectedRouteID: route.id)
            _ = try store.save(ConfigRecord(current: config))
            let fs = FileManager.default
            try fs.createDirectory(at: store.stateDirectory, withIntermediateDirectories: false)
            let pid = store.stateDirectory.appending(path: "client.pid")
            let socket = store.stateDirectory.appending(path: ".simple-tunnel-\(getpid()).sock")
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

    @Test(.enabled(if: environment["SIMPLE_TUNNEL_FIXTURE_ROOT"] != nil), arguments: ["projectPath", "nodePath"])
    func mountedLimitsKeepTheirDraftAcrossFailedPreflightAndSavedRestart(field: String) async throws {
        try await withFixture { store, runtime, endpoint, ports, _ in
            let fs = FileManager.default
            // 不移走并行用例共用的源码。仅让本例的项目入口或启动器在确认框期间失效。
            let entry = store.directory.appendingPathComponent("desktop.js")
            try fs.createSymbolicLink(atPath: entry.path, withDestinationPath: runtime.projectPath + "/desktop.js")
            let local = RuntimeConfig(nodePath: runtime.nodePath, projectPath: store.directory.path)
            let route = Route(name: "当前线路", endpointID: endpoint.id, dialPort: String(ports.exit))
            let saved = Configuration(runtime: local, proxy: .init(listenPort: "0"), endpoints: [endpoint],
                                      routes: [route], selectedRouteID: route.id)
            _ = try store.save(ConfigRecord(current: saved))
            let model = AppModel(store: store)
            await model.bootstrap()
            model.start()
            await model.operation?.value
            let file = field == "projectPath" ? entry.path : runtime.nodePath
            do {
                let first = try #require(model.snapshot.runID)
                model.page = .settings
                model.settingsTab = .advanced
                let ui = MountedConsole(model, content: SettingsView())
                defer { ui.unmount() }
                let apply = "应用更改"
                try await ui.replace("15", with: "16")
                try await ui.waitUntil { model.dirty && ui.enabled(apply) }
                try #require(ui.button(apply)?.accessibilityPerformPress?() == true)
                try await ui.waitUntil { model.confirmation != nil && !model.busy }
                let prompt = try #require(model.confirmation)
                model.confirmation = nil
                try fs.moveItem(atPath: file, toPath: file + ".moved")
                prompt.perform()
                await model.operation?.value
                await model.syncStatus()
                #expect(model.formErrors[field] != nil && !ui.enabled(apply))
                #expect(model.snapshot.runID == first && model.dirty)
                model.requestStop()
                try await confirm(model)
                if field == "nodePath" {
                    // 修改超时表明草稿改变，不代表已通过刚失败的路径检查。
                    try await ui.replace("16", with: "17")
                    try await ui.waitUntil { ui.input("17") != nil }
                    #expect(!ui.enabled(apply))
                }
                try fs.moveItem(atPath: file + ".moved", toPath: file)
                model.start()
                await model.operation?.value
                let next = try #require(model.snapshot.runID)
                #expect(next != first && model.snapshot.state == .listening)
                #expect(model.formErrors[field] == nil)
                #expect(model.dirty && ui.input(field == "nodePath" ? "17" : "16") != nil)
                #expect(model.config == saved)
                #expect(try store.load().current == saved)
                try await ui.waitUntil { ui.enabled(apply) }
                model.requestStop()
                try await confirm(model)
                try #require(ui.button(apply)?.accessibilityPerformPress?() == true)
                try await ui.waitUntil { !model.dirty }
                let updated = try store.load()
                #expect(updated.current.limits.connectSeconds == (field == "nodePath" ? "17" : "16"))
                #expect(updated.current.runtime == local && updated.pending == nil)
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

    @Test(.enabled(if: environment["SIMPLE_TUNNEL_FIXTURE_ROOT"] != nil))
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
            candidate.limits.connectSeconds = "20"
            model.apply(candidate)
            await model.operation?.value
            let dialog = try #require(model.confirmation)
            model.confirmation = nil
            let wrapper = runtime.nodePath
            try FileManager.default.moveItem(atPath: wrapper, toPath: wrapper + ".moved")
            dialog.perform()
            await model.operation?.value
            #expect(model.formErrors["nodePath"] != nil)
            await model.syncStatus()
            #expect(model.snapshot.instance == instance)
            #expect(try store.load().current == config)
            try FileManager.default.moveItem(atPath: wrapper + ".moved", toPath: wrapper)
            model.requestStop()
            try await confirm(model)
        }
    }

    @Test(.enabled(if: environment["SIMPLE_TUNNEL_FIXTURE_ROOT"] != nil))
    func changedLauncherIsCheckedBeforeStoppingAndDoesNotReplaceControl() async throws {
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
            candidate.limits.connectSeconds = "20"
            model.apply(candidate)
            await model.operation?.value
            let dialog = try #require(model.confirmation)
            model.confirmation = nil

            // 版本管理器修改启动脚本后，原进程的 execPath 仍指向可用的 Node。
            let fs = FileManager.default
            let launcher = runtime.nodePath
            try fs.moveItem(atPath: launcher, toPath: launcher + ".original")
            try "Object.defineProperty(process.versions, 'node', { value: '24.22.0' });"
                .write(toFile: launcher + ".cjs", atomically: true, encoding: .utf8)
            let replacement = "#!/bin/sh\nexec \"$0.original\" --require \"$0.cjs\" \"$@\"\n"
            try #require(fs.createFile(atPath: launcher, contents: Data(replacement.utf8),
                                       attributes: [.posixPermissions: 0o700]))
            dialog.perform()
            await model.operation?.value
            #expect(model.formErrors["nodePath"] != nil)
            await #expect(throws: DesktopError.self) { try await model.checkRuntime(runtime) }
            await model.syncStatus()
            #expect(model.snapshot.instance == instance)
            #expect(try store.load().current == config)
            #expect(try store.load().pending == nil)
            model.requestStop()
            try await confirm(model)
            #expect(model.snapshot.state == .absent)
            try fs.removeItem(atPath: launcher)
            try fs.moveItem(atPath: launcher + ".original", toPath: launcher)
            #expect(try await model.checkRuntime(runtime).hasPrefix("v"))
        }
    }

    @Test(.enabled(if: environment["SIMPLE_TUNNEL_FIXTURE_ROOT"] != nil))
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
            #expect(active.tunnels.first?.protocol == "TCP")
            #expect(active.tunnels.first?.target == target)
            #expect(active.upBytes > 0 && active.downBytes > 0)
            reopened.requestStop()
            try await confirm(reopened)
            #expect(reopened.snapshot.state == .absent)
        }
    }

    @Test(.enabled(if: environment["SIMPLE_TUNNEL_FIXTURE_ROOT"] != nil))
    func managedUUSignsInProbesOnlyTheFixedTargetAndCountsBusiness() async throws {
        try await withFixture { store, runtime, endpoint, ports, input in
            func script(_ json: String) throws {
                try Data(json.utf8).write(to: store.uuDirectory.appending(path: "script.json"), options: .atomic)
            }
            @MainActor func open() -> AppModel {
                AppModel(store: store, control: NodeControl(store: store, helper: store.directory.appending(path: "uu-client")))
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

    @Test(.enabled(if: environment["SIMPLE_TUNNEL_FIXTURE_ROOT"] != nil))
    func wizardProbesBusinessSwitchAndReopen() async throws {
        try await withFixture(checkProxy)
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
        _ = try store.save(ConfigRecord(current: Configuration(runtime: runtime), wizard: draft))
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

        // URLComponents 接受这个主机，但 Node 的 URL 解析在拨号前拒绝它。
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
        try input.fileHandleForWriting.write(contentsOf: Data("\(port)\n".utf8))
        try await wait(for: "业务收到正文") { fs.fileExists(atPath: path("business")) && !model.isRefreshing }
        await model.syncStatus()
        let active = try #require(model.snapshot.metrics)
        #expect(active.activeCount == 1)
        #expect(active.tunnels.first?.port == ports.plain)
        #expect(active.upBytes > 0 && active.downBytes > 0)

        let other = Endpoint(name: "凭据不匹配", serverName: "localhost", caFile: ca, tokenFile: path("wrong.token"))
        let next = Route(name: "第二条线路", endpointID: other.id, transport: .tcp, dialPort: String(ports.exit))
        var changed = model.config
        changed.upsert(other)
        changed.upsert(next)
        model.apply(changed)
        #expect(model.snapshot.instance == original)
        model.selectRoute(next)
        await model.operation?.value
        #expect(model.snapshot.instance == original)
        try await confirm(model)
        try await wait(for: "切换释放旧连接") { fs.fileExists(atPath: path("released")) }
        #expect(model.snapshot.runID != original.runID)
        #expect(model.snapshot.routeID == next.id)
        #expect(model.probe.passed == nil)
        model.runCheck()
        try await wait(for: "凭据拒绝") { !model.probe.isRunning && !model.isRefreshing }
        #expect(model.probe.failure?.stage == .authentication)
        #expect(model.probe.failure?.code == "ERR_TUNNEL_AUTH")

        let kept = try #require(model.snapshot.instance)
        model.requestQuit()
        try await confirm(model)
        let reopened = AppModel(store: store)
        await reopened.bootstrap()
        #expect(reopened.snapshot.instance == kept)
        #expect(reopened.snapshot.metrics?.downBytes == 0)
        #expect(reopened.probe.passed == nil)
        reopened.requestStop()
        try await confirm(reopened)
        #expect(reopened.snapshot.state == .absent)
    }
}
