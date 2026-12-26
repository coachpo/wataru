import AppKit
import Darwin
import Foundation
import Testing
@testable import Wataru

private let environment = ProcessInfo.processInfo.environment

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

    // 正常的 Swift 单测不启动本机服务；显式提供隔离源码副本及 Node 时才进行回环联调。
    func withFixture(resolver: URL? = nil,
                             _ check: (ConfigStore, RuntimeConfig, Endpoint, Ports, Pipe) async throws -> Void) async throws {
        let root = try #require(environment["WATARU_FIXTURE_ROOT"])
        let node = try #require(environment["WATARU_TEST_NODE"])
        let fs = FileManager.default
        let directory = fs.temporaryDirectory.appendingPathComponent("Wataru \(UUID())")
        try fs.createDirectory(at: directory, withIntermediateDirectories: false)
        defer { try? fs.removeItem(at: directory) }
        func path(_ name: String) -> String { directory.appendingPathComponent(name).path }

        let fixture = Process()
        let input = Pipe()
        fixture.executableURL = URL(fileURLWithPath: node)
        fixture.currentDirectoryURL = directory
        fixture.arguments = (resolver.map { ["--require", $0.path] } ?? []) + [root + "/test/fixtures/desktop-native.js"]
        fixture.environment = ["PATH": "/usr/bin:/bin", "HOME": directory.path,
                               "TUNNEL_STATE_DIR": path("state"), "TUNNEL_ENV": path("unused.env")]
        // 用解析位置核对每次业务请求时不能复用上一次在出口的 DNS 缓存。
        if resolver != nil { fixture.environment?["TUNNEL_DNS_TTL"] = "0" }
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
        var wrapper = "#!/bin/sh\nexport NODE_EXTRA_CA_CERTS=\(quote(ca))\n"
        if let resolver {
            let preload = quote("--require=\"\(resolver.path)\"")
            wrapper += "export NODE_OPTIONS=\"$NODE_OPTIONS \"\(preload)\n"
        }
        wrapper += "exec \(quote(node)) \"$@\"\n"
        try #require(fs.createFile(atPath: path("node"), contents: Data(wrapper.utf8), attributes: [.posixPermissions: 0o700]))
        // 内置 UU 组件的替身把会话直接接到测试出口，不连接任何 UU 服务。
        let helper = "#!/bin/sh\nexec \(quote(node)) \(quote(root + "/test/fixtures/uu-helper.js")) \"$@\"\n"
        try #require(fs.createFile(atPath: path("uu-client"), contents: Data(helper.utf8), attributes: [.posixPermissions: 0o700]))
        let access = "#!/bin/sh\nexec \(quote(node)) \(quote(root + "/test/fixtures/cloudflare-helper.js")) \"$@\"\n"
        try #require(fs.createFile(atPath: path("cloudflared"), contents: Data(access.utf8), attributes: [.posixPermissions: 0o700]))
        let runtime = RuntimeConfig(nodePath: path("node"), projectPath: root)
        let fixtureID = Endpoint(name: "测试出口", serverName: "localhost", caFile: ca, tokenFile: path("client.token"))
        try await check(ConfigStore(directory: directory, runtime: runtime), runtime, fixtureID, ports, input)
    }

    /// 适配器由脚本代替、不需要 Node 的项目。入口文件由用例放在给出的路径。
    private func withStubProject(_ check: (AppModel, RuntimeConfig, String) async throws -> Void) async throws {
        let fs = FileManager.default
        let directory = fs.temporaryDirectory.appending(path: "Wataru \(UUID())", directoryHint: .isDirectory)
        try fs.createDirectory(at: directory, withIntermediateDirectories: false)
        defer { try? fs.removeItem(at: directory) }
        func path(_ name: String) -> String { directory.appending(path: name).path }
        let adapter = """
        #!/bin/sh
        printf '%s' "${NODE_OPTIONS-}" > "$0.options"
        read -r request
        id=${request#*\\"requestID\\":\\"}
        printf '{"requestID":"%s","outcome":"succeeded","data":{"version":"26.15.1"}}\\n' "${id%%\\"*}"
        """
        try #require(fs.createFile(atPath: path("node"), contents: Data(adapter.utf8), attributes: [.posixPermissions: 0o700]))
        let store = ConfigStore(directory: directory.appending(path: "data", directoryHint: .isDirectory))
        let model = AppModel(store: store, control: NodeControl(store: store))
        try await check(model, RuntimeConfig(nodePath: path("node"), projectPath: directory.path), path("desktop.js"))
    }

    @Test func nodeLaunchOptionsMatchThePackagedArchitecture() async throws {
        try await withStubProject { model, runtime, entry in
            try Data().write(to: URL(fileURLWithPath: entry))
            #expect(try await model.checkRuntime(runtime) == "v26.15.1")
            let options = try String(contentsOfFile: runtime.nodePath + ".options", encoding: .utf8)
            #if arch(x86_64)
            #expect(options == "--jitless")
            #else
            #expect(options.isEmpty)
            #endif
        }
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
            #expect(try await check.value == "v26.15.1")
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

    @Test(.enabled(if: environment["WATARU_FIXTURE_ROOT"] != nil))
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

    @Test(.enabled(if: environment["WATARU_FIXTURE_ROOT"] != nil))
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

    @Test(.enabled(if: environment["WATARU_FIXTURE_ROOT"] != nil), arguments: ["projectPath", "nodePath"])
    func mountedLimitsKeepTheirDraftAcrossFailedPreflightAndSavedRestart(field: String) async throws {
        try await withFixture { store, runtime, endpoint, ports, _ in
            let fs = FileManager.default
            // 不移走并行用例共用的源码。仅让本例的项目入口或启动器在确认框期间失效。
            let entry = store.directory.appendingPathComponent("desktop.js")
            try fs.createSymbolicLink(atPath: entry.path, withDestinationPath: runtime.projectPath + "/desktop.js")
            let local = RuntimeConfig(nodePath: runtime.nodePath, projectPath: store.directory.path)
            let store = ConfigStore(directory: store.directory, runtime: local)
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

    @Test(.enabled(if: environment["WATARU_FIXTURE_ROOT"] != nil))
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

    @Test(.enabled(if: environment["WATARU_FIXTURE_ROOT"] != nil))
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
            try "Object.defineProperty(process.versions, 'node', { value: '26.15.0' });"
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

    @Test(.enabled(if: environment["WATARU_FIXTURE_ROOT"] != nil))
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
            #expect(active.tunnels.first?.protocol == "TCP")
            #expect(active.tunnels.first?.target == target)
            #expect(active.upBytes > 0 && active.downBytes > 0)
            reopened.requestStop()
            try await confirm(reopened)
            #expect(reopened.snapshot.state == .absent)
        }
    }

    @Test(.enabled(if: environment["WATARU_FIXTURE_ROOT"] != nil))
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

    @Test(.enabled(if: environment["WATARU_FIXTURE_ROOT"] != nil))
    func managedAccessUsesOnlyItsOwnLoopbackListenerAndConfirmsRealExitTraffic() async throws {
        try await withFixture { store, runtime, endpoint, ports, input in
            let fs = FileManager.default
            try fs.createDirectory(at: store.cloudflareDirectory, withIntermediateDirectories: false)
            let script = store.cloudflareDirectory.appending(path: "script.json")
            try Data(#"{"forward":\#(ports.exit)}"#.utf8).write(to: script)
            let bridge = NodeControl(store: store, cloudflared: store.directory.appending(path: "cloudflared"))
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

    @Test(.enabled(if: environment["WATARU_FIXTURE_ROOT"] != nil))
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
            let preview = try await model.preview(config.policy, host: "example.test")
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

    @Test(.enabled(if: environment["WATARU_FIXTURE_ROOT"] != nil))
    func tunnelPreflightChecksBootstrapAndRefusesEmptyRoutesWithoutStartingCapture() async throws {
        try await withFixture { store, runtime, endpoint, ports, _ in
            let primary = Route(name: "IP", endpointID: endpoint.id, dialPort: String(ports.exit))
            let secondary = Route(name: "域名", endpointID: endpoint.id, dialHost: "dial.example.test",
                                  dialPort: String(ports.exit))
            let config = Configuration(runtime: runtime, proxy: .init(listenPort: "0"), endpoints: [endpoint],
                                       routes: [primary, secondary], selectedRouteID: primary.id,
                                       capture: .init(mode: .tun, dnsProxy: true), policy: .init(mode: .proxy))
            let control = NodeControl(store: store)
            var launch = try #require(config.launchConfig)
            let approved: Validated = try await control.send(
                ControlRequest(action: .preflight, config: launch), using: runtime
            )
            #expect(approved.selectedRouteID == primary.id)
            for field in ["capture", "policy"] {
                launch.capture.dnsProxy = field == "policy"
                launch.policy.mode = field == "capture" ? .proxy : .direct
                do {
                    let _: Validated = try await control.send(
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

    @Test(.enabled(if: environment["WATARU_FIXTURE_ROOT"] != nil))
    func tunnelPreflightRejectsDomainPinningButAcceptsAnAddressPolicy() async throws {
        try await withFixture { store, runtime, endpoint, _, _ in
            let json = RouteJSON.config(selected: "u", port: "0")
            var config = try JSONDecoder().decode(Configuration.self, from: Data(json.utf8))
            var identity = endpoint
            identity.id = config.endpoints[0].id
            config.endpoints = [identity]
            config.capture.mode = .tun
            let control = NodeControl(store: store)
            let invalid = try #require(config.launchConfig)
            do {
                let _: Validated = try await control.send(
                    ControlRequest(action: .preflight, config: invalid), using: runtime
                )
                Issue.record("地址式 TUN 不应通过域名锁线预检")
            } catch let error as DesktopError {
                #expect(error.field == "policy" && error.code == "ERR_CONFIG")
                #expect(error.message.contains("地址式 TUN") && error.message.contains("domain"))
            }
            config.policy = .init(mode: .proxy)
            let valid = try #require(config.launchConfig)
            let approved: Validated = try await control.send(
                ControlRequest(action: .preflight, config: valid), using: runtime
            )
            #expect(approved.selectedRouteID == "u")
            #expect(!FileManager.default.fileExists(atPath: store.stateDirectory.appending(path: "client.pid").path))
        }
    }

    @Test(.enabled(if: environment["WATARU_FIXTURE_ROOT"] != nil))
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

    // 两个出口和客户端都能访问同一目标。记录实际解析端，区分业务锁线和本机直连。
    private func testResolver(in scratch: URL) throws -> URL {
        let resolver = scratch.appending(path: "fixture.cjs")
        try Data("""
        const dns = require('node:dns');
        const lookup = dns.lookup;
        dns.lookup = function (host, options, callback) {
          if (host !== 'only-at-exit.test') return lookup.apply(this, arguments);
          const exit = require('node:path').basename(process.argv[1]) === 'server.js';
          require('node:fs').writeFileSync(exit ? 'resolved' : __dirname + '/direct', '');
          return lookup.call(this, '127.0.0.1', options, callback);
        };
        """.utf8).write(to: resolver)
        return resolver
    }

    private func localProbes(_ ports: Ports) -> ProbeOptions {
        let secure = ProbeTarget(url: "https://127.0.0.1:\(ports.secure)/ok", expectedText: "local-fixture")
        let plain = ProbeTarget(url: "http://127.0.0.1:\(ports.plain)/ok", expectedText: "local-fixture")
        return ProbeOptions(mode: .full, connect: secure, socks: secure, http: plain)
    }

    @Test(.enabled(if: environment["WATARU_FIXTURE_ROOT"] != nil))
    func independentEntriesKeepTheirRoutesAndOwnership() async throws {
        let fs = FileManager.default
        let scratch = fs.temporaryDirectory.appending(path: "dns-\(UUID())", directoryHint: .isDirectory)
        try fs.createDirectory(at: scratch, withIntermediateDirectories: false)
        defer { try? fs.removeItem(at: scratch) }
        let resolver = try testResolver(in: scratch)
        let helper = scratch.appending(path: "unexpected-helper")
        try #require(fs.createFile(atPath: helper.path, contents: Data("#!/bin/sh\n: > \"$0.invoked\"\nexit 1\n".utf8),
                                   attributes: [.posixPermissions: 0o700]))
        @MainActor func open(_ store: ConfigStore) -> AppModel {
            AppModel(store: store, control: NodeControl(store: store, helper: helper, cloudflared: helper))
        }

        try await withFixture(resolver: resolver) { a, _, identity, first, input in
            try await withFixture(resolver: resolver) { b, _, _, second, _ in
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
                try await post(through: cloudPort, to: first.plain, expecting: 200)
                #expect(fs.fileExists(atPath: a.directory.appending(path: "resolved").path))
                #expect(!fs.fileExists(atPath: b.directory.appending(path: "resolved").path))
                try await post(through: uuPort, to: first.plain, expecting: 200)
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
                try await confirm(reopened)
                let failedPort = try #require(reopened.snapshot.boundPort)
                try await post(through: failedPort, to: first.plain, expecting: 502)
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
                try await post(through: cloudPort, to: first.plain, expecting: 200)
                #expect(!fs.fileExists(atPath: scratch.appending(path: "direct").path))
                cloud.requestStop()
                try await confirm(cloud)
                #expect(!fs.fileExists(atPath: helper.path + ".invoked"))
            }
        }
    }

    @Test(.enabled(if: environment["WATARU_FIXTURE_ROOT"] != nil))
    func managedCloudflareAndUUShareOneConsoleButNotTheirTraffic() async throws {
        let fs = FileManager.default
        let scratch = fs.temporaryDirectory.appending(path: "managed-\(UUID())", directoryHint: .isDirectory)
        try fs.createDirectory(at: scratch, withIntermediateDirectories: false)
        defer { try? fs.removeItem(at: scratch) }
        let resolver = try testResolver(in: scratch)
        try await withFixture(resolver: resolver) { a, runtime, identity, first, _ in
            try await withFixture(resolver: resolver) { b, _, _, second, _ in
                let hostname = "access.example.test"
                let route = Route(name: "内置 Access", endpointID: identity.id, transport: .cloudflare, hostname: hostname)
                var config = Configuration(runtime: runtime, proxy: .init(listenPort: "0"),
                                           limits: .init(connectSeconds: "45"), endpoints: [identity],
                                           routes: [route], selectedRouteID: route.id, probes: localProbes(first))
                config.policy.mode = .proxy
                config.routePolicy = .locked
                _ = try a.save(ConfigRecord(current: config, entryName: "Cloudflare"))
                let collection = EntryCollection(store: a) { store in
                    let control = NodeControl(store: store, helper: a.directory.appending(path: "uu-client"),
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
                    #expect(model.config.launchConfig?.connectTimeoutMs == 45_000)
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
                    try await post(through: cloudPort, to: first.plain, expecting: 200)
                    #expect(fs.fileExists(atPath: a.directory.appending(path: "resolved").path))
                    #expect(!fs.fileExists(atPath: b.directory.appending(path: "resolved").path))
                    try await post(through: uuPort, to: first.plain, expecting: 200)
                    #expect(fs.fileExists(atPath: b.directory.appending(path: "resolved").path))

                    try Data(#"{"error":"denied"}"#.utf8).write(to: access, options: .atomic)
                    try await post(through: cloudPort, to: first.plain, expecting: 502)
                    try await post(through: uuPort, to: first.plain, expecting: 200)
                    cloud.requestStop()
                    try await confirm(cloud)
                    try #require(cloud.snapshot.state == .absent)
                    await uu.syncStatus()
                    #expect(uu.snapshot.instance == owner && uu.snapshot.boundPort == uuPort)
                    try await post(through: uuPort, to: first.plain, expecting: 200)
                    #expect(!fs.fileExists(atPath: scratch.appending(path: "direct").path))
                }
            }
        }
    }

    private func post(through port: Int, to target: Int, expecting status: Int) async throws {
        let client = Process()
        client.executableURL = URL(fileURLWithPath: try #require(environment["WATARU_TEST_NODE"]))
        client.currentDirectoryURL = URL(fileURLWithPath: try #require(environment["WATARU_FIXTURE_ROOT"]))
        client.environment = ["PATH": "/usr/bin:/bin"]
        client.arguments = ["-e", """
        const assert = require('node:assert/strict');
        require('./test/fixtures/path.js').post(\(port), \(target), Buffer.from('payload')).then(({status, data}) => {
          assert.equal(status, \(status));
          if (status === 200) assert.equal(data.toString(), 'local-fixture');
        });
        """]
        try client.run()
        defer { if client.isRunning { client.terminate(); client.waitUntilExit() } }
        try await wait(for: "普通 HTTP 请求完成") { !client.isRunning }
        try #require(client.terminationStatus == 0)
    }

    @Test(.enabled(if: environment["WATARU_FIXTURE_ROOT"] != nil))
    func portableBackupNeedsFreshIdentityBeforeBothEntriesCanServeTraffic() async throws {
        let fs = FileManager.default
        let scratch = fs.temporaryDirectory.appending(path: "move-\(UUID())", directoryHint: .isDirectory)
        try fs.createDirectory(at: scratch, withIntermediateDirectories: false)
        defer { try? fs.removeItem(at: scratch) }
        let resolver = try testResolver(in: scratch)
        try await withFixture(resolver: resolver) { direct, runtime, identity, first, _ in
            try await withFixture(resolver: resolver) { fixture, freshRuntime, replacement, second, _ in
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
                #expect(!document.contains(old.directory.path) && !document.contains(runtime.nodePath))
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
                #expect(!fs.fileExists(atPath: scratch.appending(path: "direct").path))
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
                let port = try #require(models[index].snapshot.boundPort)
                try await post(through: port, to: first.plain, expecting: status)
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

    @Test(.enabled(if: environment["WATARU_FIXTURE_ROOT"] != nil))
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

    @Test(.enabled(if: environment["WATARU_FIXTURE_ROOT"] != nil))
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
