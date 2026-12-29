import AppKit
import SwiftUI
import Testing
@testable import Wataru

/// AppKit 的文本编辑会影响同一进程中其他窗口尚未完成的焦点交接。
/// 只互斥实际移动焦点的操作，控制请求、回执和其他测试仍并行执行。
@MainActor
enum EditorFocus {
    private static var busy = false
    private static var waiting: [CheckedContinuation<Void, Never>] = []

    static func acquire() async {
        if busy { await withCheckedContinuation { waiting.append($0) } }
        else { busy = true }
    }

    static func release() {
        if waiting.isEmpty { busy = false }
        else { waiting.removeFirst().resume() }
    }
}

/// 在同一挂载树内跨越异步回执；重新创建视图会丢失被测的 @State 输入和校验缓存。
@MainActor
struct MountedConsole {
    private let window: NSWindow
    private let view: NSView

    init(_ model: AppModel, content: some View, height: CGFloat = 720) {
        _ = NSApplication.shared
        window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 960, height: height),
                          styleMask: .borderless, backing: .buffered, defer: false)
        view = NSHostingView(rootView: content.environment(model).environment(\.accessibilityEnabled, true))
        window.contentView = view
        view.layoutSubtreeIfNeeded()
    }

    func unmount() { window.contentView = nil }

    private func elements(_ node: AnyObject) -> [AnyObject] {
        [node] + (node.accessibilityChildren?() ?? []).flatMap { elements($0 as AnyObject) }
    }

    private var controls: [AnyObject] {
        view.layoutSubtreeIfNeeded()
        return elements(view)
    }

    var labels: [String] {
        controls.compactMap { item in
            if item.accessibilityRole?() == .staticText, let text: String = item.accessibilityValue?() { return text }
            return item.accessibilityLabel?() ?? item.accessibilityTitle?()
        }
    }

    func button(_ name: String) -> AnyObject? {
        controls.first {
            $0.accessibilityRole?() == .button &&
                ($0.accessibilityLabel?() == name || $0.accessibilityTitle?() == name)
        }
    }

    func enabled(_ name: String) -> Bool { button(name)?.isAccessibilityEnabled?() == true }

    // 离屏滚动区不暴露 SwiftUI 生成的开关标签，直接操作挂载的原生控件。
    var switches: [NSSwitch] {
        @MainActor func collect(_ node: NSView) -> [NSSwitch] {
            if let control = node as? NSSwitch { return [control] }
            return node.subviews.flatMap { collect($0) }
        }
        view.layoutSubtreeIfNeeded()
        return collect(view)
    }

    func selectedSegment(containing title: String) -> String? {
        @MainActor func search(_ root: NSView) -> String? {
            if let picker = root as? NSSegmentedControl, picker.selectedSegment >= 0,
               (0..<picker.segmentCount).contains(where: { picker.label(forSegment: $0) == title }) {
                return picker.label(forSegment: picker.selectedSegment)
            }
            for child in root.subviews {
                if let selection = search(child) { return selection }
            }
            return nil
        }
        view.layoutSubtreeIfNeeded()
        return search(view)
    }

    func input(_ value: String) -> NSTextField? {
        @MainActor func search(_ root: NSView) -> NSTextField? {
            if let field = root as? NSTextField, field.isEditable, field.stringValue == value { return field }
            for child in root.subviews {
                if let field = search(child) { return field }
            }
            return nil
        }
        view.layoutSubtreeIfNeeded()
        return search(view)
    }

    func replace(_ before: String, with after: String) async throws {
        await EditorFocus.acquire()
        defer { EditorFocus.release() }
        let field = try #require(input(before))
        try #require(field.isEnabled)
        window.makeFirstResponder(field)
        let editor = try #require(field.currentEditor() as? NSTextView)
        editor.selectAll(nil)
        editor.insertText(after, replacementRange: editor.selectedRange())
        window.makeFirstResponder(nil)
        view.layoutSubtreeIfNeeded()
    }

    func waitUntil(_ done: () -> Bool) async throws {
        let deadline = ContinuousClock.now + .seconds(4)
        while !done(), ContinuousClock.now < deadline {
            view.layoutSubtreeIfNeeded()
            try await Task.sleep(for: .milliseconds(10))
        }
        try #require(done())
    }
}

extension LifecycleTests {
    @Test(arguments: [RouteJSON.uuMapping, RouteJSON.cloudflareMapping, RouteJSON.tcp])
    func tcpFormsShowOnlyTheDialPointAndNeverStartManagedLogin(json: String) async throws {
        try await withFixture { model, control in
            var config = model.config
            var input = try JSONDecoder().decode(Route.self, from: Data(json.utf8))
            input.endpointID = config.endpoints[0].id
            config.upsert(input)
            config.selectedRouteID = input.id
            config.routePolicy = .locked
            model.apply(config)
            let route = try #require(model.store.load().current.selectedRoute)
            #expect(route == input && route.transport == .tcp)
            let draft = WizardDraft(step: 3, endpoint: config.endpoints[0], route: route)
            let setup = MountedConsole(model, content: VStack {
                SetupRouteFields(draft: .constant(draft), editProxy: .constant(false),
                                 editExpectation: .constant(false), errors: [:])
            })
            let editor = MountedConsole(model, content: RouteEditor(route))
            var newRoute = route
            newRoute.id = UUID().uuidString
            let add = MountedConsole(model, content: RouteEditor(newRoute))
            // 离屏 AppKit 滚动区只暴露部分控件，另挂同一个字段组核对说明及隐藏项。
            let fields = MountedConsole(model, content: ForwardFields(
                route: .constant(route), runtime: model.config.runtime, errors: [:]
            ))
            defer { setup.unmount(); add.unmount(); editor.unmount(); fields.unmount() }
            for form in [setup, add, editor, fields] {
                try await form.waitUntil { form.input(route.dialPort) != nil }
                #expect(form.selectedSegment(containing: "内置客户端（推荐）") == nil)
                #expect(form.selectedSegment(containing: "外部客户端（已有端口映射）") == nil)
                #expect(form.input(route.dialHost) != nil)
            }
            #expect(Transport.allCases.map(\.title) == ["UU 远程", "Cloudflare", "通用 TCP"])
            for title in Transport.allCases.map(\.title) { #expect(setup.button(title) != nil) }
            for form in [setup, fields] {
                #expect(form.labels.contains { $0.contains("出口服务或已有端口映射") })
                #expect(form.labels.contains { $0.contains("保持原转发程序运行") })
                #expect(!form.labels.contains("UU 账号"))
                #expect(!form.labels.contains("Tunnel 主机名"))
                #expect(form.button("在浏览器中登录 Access…") == nil)
            }
            model.requestAccessLogin(route)
            model.start()
            await model.operation?.value
            #expect(model.snapshot.state == .listening && !model.usesUU)
            #expect(!control.actions.contains(.uu) && !control.actions.contains(.cloudflareLogin))
            let launch = try #require(control.calls.first { $0.action == .start }?.config)
            #expect(launch.inbound.listenPort == Int(config.proxy.listenPort))
            #expect(launch.route?.dialHost == route.dialHost && launch.route?.dialPort == Int(route.dialPort))
            #expect(launch.route?.uu == nil && launch.route?.cloudflare == nil)
            let diagnostics = MountedConsole(model, content: DiagnosticsView())
            defer { diagnostics.unmount() }
            #expect(diagnostics.labels.contains("通用 TCP"))
            #expect(diagnostics.labels.contains("拨号地址：\(route.address)"))
        }
    }

    @Test(arguments: [Transport.uu, .cloudflare])
    func managedFieldsShowTheSelectedTransportWithoutAClientSelector(transport: Transport) async throws {
        try await withFixture { model, control in
            var route = try #require(model.config.selectedRoute)
            route.transport = transport
            route.hostname = "edge.example.test"
            route.uu = UUDestination(deviceID: "device", deviceName: "测试设备")
            let fields = MountedConsole(model, content: ForwardFields(
                route: .constant(route), runtime: model.config.runtime, errors: [:]
            ))
            defer { fields.unmount() }
            #expect(fields.selectedSegment(containing: "内置客户端（推荐）") == nil)
            #expect(fields.selectedSegment(containing: "外部客户端（已有端口映射）") == nil)
            #expect(fields.input(route.dialPort) == nil)
            if transport == .uu {
                try await fields.waitUntil { fields.labels.contains("UU 账号") }
                #expect(fields.labels.contains("选择 UU 被控设备") && fields.labels.contains("出口端点"))
                #expect(fields.input(route.cloudflareHost) == nil)
                #expect(fields.button("在浏览器中登录 Access…") == nil)
            } else {
                try await fields.waitUntil { fields.enabled("在浏览器中登录 Access…") }
                #expect(fields.input(route.cloudflareHost) != nil)
                #expect(!fields.labels.contains("UU 账号"))
                #expect(!control.actions.contains(.uu))
            }
            #expect(!control.actions.contains(.cloudflareLogin))
            #expect(!control.calls.contains { $0.uu?.command == .login })
        }
    }

    @Test(arguments: ["toFixed", "toProxy", "switch", "cancel", "toUU"])
    func mountedDiagnosticsFollowTheOperationWithoutAuthorizingIt(scenario: String) async throws {
        try await withFixture { model, control in
            var saved = model.config
            saved.routes[0].name = "线路 A"
            saved.routes[1].name = "线路 B"
            saved.routePolicy = .locked
            saved.probes.connect.url = "https://first.test/"
            if scenario == "toProxy" { saved.proxy.fixedTarget = "localhost:8080" }
            model.apply(saved)
            var next = saved
            next.selectedRouteID = next.routes[1].id
            next.proxy.fixedTarget = scenario == "toFixed" || scenario == "cancel" ? "[::1]:8081" : nil
            if scenario == "toUU" {
                next.routes[1].transport = .uu
                next.routes[1].uu = UUDestination(deviceID: "2", deviceName: "测试设备", host: "::1")
                next.proxy.fixedTarget = "[::1]:8081"
            }
            next.probes.connect.url = "https://candidate.test/"
            var record = model.record
            record.pending = PendingChange(phase: .starting, config: next)
            try #require(model.persist(record))
            model.reconcile()
            let ui = MountedConsole(model, content: DiagnosticsView())
            let detail = MountedConsole(model, content: ProbeStepRow(
                stage: .transport, compact: false, status: .pending, result: nil, item: nil,
                expanded: .constant(.transport), repair: { _ in }
            ))
            defer { ui.unmount(); detail.unmount() }
            let oldTarget = saved.proxy.fixedTarget ?? saved.probes.connect.url
            let target = next.proxy.fixedTarget ?? next.probes.connect.url
            try #require(ui.labels.contains(oldTarget))
            try #require(detail.labels.contains("拨号地址：\(saved.routes[0].address)"))
            let (started, gate) = AsyncStream<Void>.makeStream()
            var release: CheckedContinuation<Void, Never>?
            control.onStart = {
                await withCheckedContinuation { wait in
                    release = wait
                    gate.finish()
                }
            }
            model.retryCandidate(restore: false)
            for await _ in started {}
            defer { release?.resume() }
            let menu = MountedConsole(model, content: TunnelMenu())
            defer { menu.unmount() }
            try #require(model.canCancelStart && model.config == saved)
            #expect(try model.store.load().current == saved)
            #expect(menu.enabled("取消启动"))
            #expect(model.routeLabel.hasSuffix("线路 B"))
            #expect(ui.labels.contains(target) && !ui.labels.contains(oldTarget))
            if scenario == "toUU" {
                let uu = MountedConsole(model, content: ProbeStepRow(
                    stage: .uu, compact: false, status: .pending, result: nil, item: nil,
                    expanded: .constant(.uu), repair: { _ in }
                ))
                defer { uu.unmount() }
                #expect(model.uuSummary.text == "组件正在启动")
                #expect(uu.labels.contains("UU 设备：测试设备"))
                #expect(uu.labels.contains("出口端点：[::1]:57723（在该设备上访问）"))
                #expect(!detail.labels.contains { $0.hasPrefix("拨号地址：") })
            } else {
                #expect(detail.labels.contains("拨号地址：\(next.routes[1].address)"))
            }
            #expect((ui.button("检查选项") != nil) == !next.proxy.isFixed)
            #expect(!ui.enabled("检查选项") && !ui.enabled("检查链路"))
            #expect(model.address == nil && !model.canProbe && model.probe.request == nil)
            if scenario == "cancel" {
                model.cancelStart()
                #expect(model.phase == .cancelling && ui.labels.contains(target))
                #expect(!menu.enabled("取消启动"))
            }
            release?.resume()
            release = nil
            await model.operation?.value
            let cancelled = scenario == "cancel"
            #expect(model.snapshot.state == (cancelled ? .absent : .listening))
            #expect(try model.store.load().current == (cancelled ? saved : next))
            #expect(ui.labels.contains(cancelled ? oldTarget : target))
            #expect(!control.actions.contains(.probe) && model.probe.passed == nil)
        }
    }

    @Test(arguments: ["start", "cancel", "different", "same"])
    func mountedVerificationSeparatesProgressFromTheActualListener(scenario: String) async throws {
        try await withFixture { model, control in
            var saved = model.config
            saved.probes.connect.url = "https://check.test/"
            model.apply(saved)
            let other = scenario == "different"
            if other { control.restartReasons = ["listenPort"] }
            if other || scenario == "same" {
                model.start()
                await model.operation?.value
            }
            model.wizard = WizardDraft(step: 4, runtime: saved.runtime,
                                       endpoint: saved.endpoints[0], route: saved.routes[other ? 1 : 0],
                                       proxy: saved.proxy, probes: saved.probes)
            model.showWizard = true
            let ui = MountedConsole(model, content: VStack { SetupVerification(compact: true, repair: { _ in }) })
            defer { ui.unmount() }
            @MainActor func shows(_ word: String) -> Bool { ui.labels.contains { $0.contains(word) } }
            #expect(shows("已监听") == (scenario == "same"))
            if scenario == "same" {
                #expect(!shows("代理链路已验证"))
                model.launchWizard(check: true)
                #expect(control.actions.filter { $0 == .start }.count == 1)
                #expect(model.probe.isRunning && shows("已监听"))
                return
            }
            control.onStop = {
                #expect(model.phase == .stopping)
                #expect(shows("正在停止") && !shows("已监听"))
                throw DesktopError.offline
            }
            control.onStart = {
                #expect(model.phase == .starting)
                #expect(shows("正在启动") && !shows("未启动") && !shows("已监听"))
                if scenario == "cancel" {
                    control.onStop = nil
                    model.cancelStart()
                    #expect(shows("正在取消") && !shows("未启动"))
                }
            }
            model.launchWizard(check: true)
            await model.operation?.value
            if other {
                try await confirm(model)
                #expect(model.recovery == .previousRunning && !shows("已监听"))
                #expect(!control.actions.contains(.probe))
            } else if scenario == "cancel" {
                #expect(shows("未启动") && !control.actions.contains(.probe))
            } else {
                #expect(shows("已监听"))
                #expect(control.actions.filter { $0 == .start }.count == 1)
            }
        }
    }
}

extension LifecycleTests {
    @Test(arguments: ["corePath", "tokenFile", "caFile", "serverName", "listenPort", "dialHost"],
          [true, false])
    func savedLaunchOnlyValidatesTheRejectedInputs(field: String, same: Bool) async throws {
        try await withFixture { model, control in
            model.start()
            await model.operation?.value
            control.restartReasons = ["listenPort"]
            let original = model.config
            var proposed = original
            switch field {
            case "corePath":
                model.page = .settings
                model.settingsTab = .advanced
                proposed.limits.connectSeconds = "16"
                if !same { proposed.runtime.corePath += "-other" }
            case "listenPort":
                model.page = .settings
                model.settingsTab = .proxy
                proposed.proxy.fixedTarget = "[::1]:8080"
                if !same { proposed.proxy.listenPort = "51710" }
            case "dialHost":
                model.page = .routes
                model.editor = .route(original.routes[0])
                proposed.limits.connectSeconds = "16"
                if !same { proposed.routes[0].dialHost = "localhost" }
            default:
                model.page = .routes
                model.editor = .endpoint(original.endpoints[0])
                if field != "serverName" { proposed.endpoints[0].serverName = "draft.test" }
                else { proposed.endpoints[0].tokenFile = "/fixture/another" }
                if !same {
                    switch field {
                    case "tokenFile": proposed.endpoints[0].tokenFile += "-other"
                    case "caFile": proposed.endpoints[0].caFile = "/fixture/ca"
                    default: proposed.endpoints[0].serverName = "other.test"
                    }
                }
            }
            model.dirty = true
            let before = model.editor
            model.apply(proposed)
            await model.operation?.value
            control.preflightError = DesktopError(code: "ERR_CONFIG", message: "未通过", field: field)
            try await confirm(model)
            try #require(model.formErrors[field] != nil)
            control.preflightError = nil
            let listener = model.snapshot
            model.ingest(ServiceSnapshot(state: .unknown))
            await model.syncStatus()
            #expect(model.formErrors[field] != nil && model.snapshot == listener)
            model.requestStop()
            try await confirm(model)
            model.start()
            await model.operation?.value
            #expect(model.formErrors[field] == (same ? nil : "未通过"))
            #expect(model.editor == before && model.dirty && model.config == original)
            #expect(try model.store.load().current == original)
        }
    }

    @Test func mountedIdentityRetiresOnlyTheRecoveredFileFailure() async throws {
        try await withFixture { model, control in
            let original = model.config
            model.start()
            await model.operation?.value
            model.page = .routes
            model.editor = .endpoint(original.endpoints[0])
            let failure = DesktopError(code: "ERR_CONFIG", message: "凭据不可用", field: "tokenFile")
            var missing = false
            control.fileCheck = { _ in if missing { throw failure } }
            let ui = MountedConsole(model, content: RoutesView())
            defer { ui.unmount() }
            control.restartReasons = ["listenPort"]
            try await ui.replace("exit.test", with: "draft.test")
            try await ui.waitUntil { ui.enabled("保存更改") }
            try #require(ui.button("保存更改")?.accessibilityPerformPress?() == true)
            try await ui.waitUntil { model.confirmation != nil && !model.busy }
            missing = true
            control.preflightError = failure
            try await confirm(model)
            try #require(model.formErrors["tokenFile"] != nil)
            model.requestStop()
            try await confirm(model)
            try await ui.replace("出口", with: "草稿名称")
            try await ui.waitUntil { ui.input("草稿名称") != nil }
            #expect(!ui.enabled("保存更改"))
            missing = false
            control.preflightError = nil
            model.start()
            await model.operation?.value
            try await ui.waitUntil { ui.enabled("保存更改") }
            #expect(model.formErrors.isEmpty && model.config == original && model.dirty)
            #expect(ui.input("draft.test") != nil && ui.input("草稿名称") != nil)
        }
    }

    @Test(arguments: [false, true])
    func restoreFailureIsNotAnErrorInThePendingDraft(wizard: Bool) async throws {
        try await withFixture { model, control in
            model.start()
            await model.operation?.value
            control.restartReasons = ["listenPort"]
            var next = model.config
            next.runtime.corePath += "-proposed"
            if wizard {
                model.wizard = WizardDraft(step: 3, runtime: next.runtime, endpoint: next.endpoints[0],
                                           route: next.routes[0], proxy: next.proxy,
                                           probes: .init(connect: .init(url: "https://check.test/")))
                model.showWizard = true
                model.launchWizard(check: true)
            } else {
                // 高级页和先前暂缓的引导都不能被恢复命令的错误覆盖。
                var record = model.record
                record.wizard = WizardDraft(step: 2, runtime: model.config.runtime, endpoint: next.endpoints[0])
                try #require(model.persist(record))
                model.page = .settings
                model.settingsTab = .advanced
                model.dirty = true
                model.apply(next)
            }
            await model.operation?.value
            control.failStart = true
            try await confirm(model)
            let pending = try #require(model.record.pending)
            try #require(model.recovery == .candidate)
            let draft = model.wizard
            let errors = model.formErrors
            let form = model.formResetID
            control.preflightError = DesktopError(code: "ERR_PROJECT", message: "原组件不可用", field: "corePath")
            model.retryCandidate(restore: true)
            try await confirm(model)
            #expect(model.issue?.contains("原组件不可用") == true)
            #expect(model.record.pending == pending && model.recovery == .candidate)
            #expect(model.formErrors == errors && model.wizard == draft)
            model.editCandidate()
            #expect(model.formErrors["corePath"] == nil && model.wizard == draft)
            #expect(model.dirty == !wizard && form == model.formResetID)
        }
    }

    @Test func exitDuringWriteBackBelongsToTheRunningCandidate() async throws {
        try await withFixture { model, control in
            var fixed = model.config
            fixed.proxy.fixedTarget = "[::1]:8080"
            let lock = model.store.directory.appending(path: "config.lock")
            control.onStart = {
                try FileManager.default.removeItem(at: lock)
                try FileManager.default.createDirectory(at: lock, withIntermediateDirectories: false)
            }
            model.submit(fixed, launch: true) {}
            await model.operation?.value
            try #require(model.recovery == .writeBack && model.config == fixed && !model.canProbe)
            control.current = ServiceSnapshot(state: .absent)
            await model.syncStatus()
            #expect(model.recovery == .candidate && !model.config.proxy.isFixed)
            #expect(model.feedbackMessage.contains("TCP 映射"))
            #expect(model.probe.request == nil)
        }
    }
}

extension LifecycleTests {
    @Test(arguments: ["dialPort", "tokenFile"])
    func editingTheRejectedRouteDoesNotCheckTheRunningRoute(field: String) async throws {
        try await withFixture { model, control in
            var saved = model.config
            saved.routes[1].name = "线路 B"
            let endpoint = Endpoint(name: "另一出口", serverName: "another.test", tokenFile: "/fixture/two")
            saved.upsert(endpoint)
            saved.routes[1].endpointID = endpoint.id
            model.apply(saved)
            model.start()
            await model.operation?.value
            let original = model.snapshot
            control.preflightError = DesktopError(code: "ERR_CONFIG", message: "候选不可用", field: field)
            model.choose(.route(id: saved.routes[1].id))
            await model.operation?.value
            model.repairConfiguration()
            var resume: CheckedContinuation<Void, Never>?
            control.fileCheck = { request in
                #expect(request.identity?.id == endpoint.id)
                await withCheckedContinuation { resume = $0 }
            }
            defer { resume?.resume() }
            let ui = MountedConsole(model, content: RoutesView())
            defer { ui.unmount() }
            let identity = field == "tokenFile"
            if identity { try await ui.waitUntil { resume != nil } }
            try await ui.replace(identity ? endpoint.name : saved.routes[1].name, with: "修改名称")
            try await ui.waitUntil { model.dirty }
            #expect(model.formErrors[field] == "候选不可用")
            #expect(!ui.enabled("保存更改"))
            if identity {
                resume?.resume()
                resume = nil
            } else {
                try await ui.replace(saved.routes[1].dialPort, with: "49172")
            }
            try await ui.waitUntil { ui.enabled("保存更改") }
            #expect(model.formErrors.isEmpty && model.issue == nil)
            #expect(model.snapshot == original && model.config == saved)
        }
    }

    @Test(arguments: [true, false])
    func aLocalFileSuccessCannotOverruleANewerFailureOrMissingCapability(capability: Bool) async throws {
        try await withFixture { model, control in
            var saved = model.config
            if capability {
                saved.routes[0].transport = .uu
                saved.routes[0].uu = UUDestination(deviceID: "device")
            }
            model.apply(saved)
            model.page = .settings
            model.settingsTab = .advanced
            var resume: CheckedContinuation<Void, Never>?
            defer { resume?.resume() }
            control.fileCheck = { _ in await withCheckedContinuation { resume = $0 } }
            var check = FileCheck()
            let ui = MountedConsole(model, content: Color.clear.checkFiles(
                runtime: saved.runtime, revision: 0, state: Binding(get: { check }, set: { check = $0 })
            ))
            defer { ui.unmount() }
            try await ui.waitUntil { resume != nil }
            control.preflightError = capability
                ? DesktopError(code: "ERR_PROJECT", message: "内置 UU 与控制组件不配套", field: "corePath", capability: "uu")
                : DesktopError(code: "ERR_CORE", message: "内核不可读", field: "corePath")
            model.start()
            await model.operation?.value
            let failure = try #require(model.formErrors["corePath"])
            resume?.resume()
            resume = nil
            try await ui.waitUntil { check.ready(runtime: saved.runtime, revision: 0) }
            #expect(model.formErrors["corePath"] == failure)
            // 同路径的后发检查可证明内核可用，但不说明 UU 组件与它配套。
            let mounted = MountedConsole(model, content: SettingsView())
            defer { mounted.unmount() }
            try await mounted.waitUntil { resume != nil }
            try await mounted.replace("15", with: "16")
            resume?.resume()
            resume = nil
            try await mounted.waitUntil { model.dirty && mounted.input("16") != nil }
            if capability {
                #expect(model.formErrors["corePath"] == failure && !mounted.enabled("应用更改"))
            } else {
                try await mounted.waitUntil { mounted.enabled("应用更改") }
                #expect(model.formErrors.isEmpty)
            }
        }
    }

    @Test func supervisorRestartDoesNotRecheckTheSelectedCore() async throws {
        try await withFixture { model, control in
            model.start()
            await model.operation?.value
            let original = try #require(model.snapshot.runID)
            model.page = .settings
            model.settingsTab = .advanced
            var proposed = model.config
            proposed.limits.connectSeconds = "16"
            control.preflightError = DesktopError(code: "ERR_CORE", message: "内核失效", field: "corePath")
            model.apply(proposed)
            await model.operation?.value
            try #require(model.formErrors["corePath"] != nil)
            control.current.state = .backoff
            await model.syncStatus()
            control.current.state = .listening
            control.current.runID = "auto-restart"
            await model.syncStatus()
            #expect(model.snapshot.runID != original && model.formErrors["corePath"] != nil)
            #expect(control.actions.filter { $0 == .start }.count == 1)
        }
    }

    @Test func successfulPreflightDoesNotCertifyPortAvailability() async throws {
        try await withFixture { model, control in
            control.failStart = true
            model.start()
            await model.operation?.value
            try #require(model.formErrors["listenPort"] != nil)
            control.failStart = false
            control.onStart = {
                #expect(model.phase == .starting && model.formErrors["listenPort"] != nil)
                #expect(model.address == nil && !model.canProbe)
            }
            model.start()
            await model.operation?.value
            #expect(model.snapshot.state == .listening && model.formErrors.isEmpty)
        }
    }
}

extension LifecycleTests {
    @Test(arguments: [ServiceState.backoff, .starting, .stopping])
    func backgroundTransitionIdentifiesTheActualRouteInSetup(state: ServiceState) async throws {
        try await withFixture { model, control in
            var saved = model.config
            saved.routes[0].name = "监管线路"
            saved.routes[1].name = "引导线路"
            saved.routePolicy = .locked
            saved.proxy.fixedTarget = "[::1]:8080"
            model.apply(saved)
            model.start()
            await model.operation?.value
            model.wizard = WizardDraft(step: 4, runtime: saved.runtime, endpoint: saved.endpoints[0],
                                       route: saved.routes[1], proxy: .init(),
                                       probes: .init(connect: .init(url: "https://check.test/")))
            model.showWizard = true
            let draft = model.wizard
            let ui = MountedConsole(model, content: VStack { SetupVerification(compact: true, repair: { _ in }) })
            defer { ui.unmount() }
            control.current.state = state
            control.current.restartCount = 1
            await model.syncStatus()
            let status = ui.labels.joined(separator: " ")
            #expect(status.contains("监管线路") && status.contains("TCP 映射"))
            #expect(!status.contains("已监听") && !status.contains("HTTPS 请求"))
            #expect(!model.canProbe && model.wizard == draft)
            control.current.state = .listening
            control.current.runID = "next"
            await model.syncStatus()
            let resumed = ui.labels.joined(separator: " ")
            #expect(resumed.contains("引导线路") && resumed.contains("HTTPS 请求"))
            #expect(!resumed.contains("已监听") && model.probe.request == nil)
        }
    }

    @Test(arguments: [false, true])
    func theSettingsAndRoutesCopyControlsDescribeThePendingMode(fixed: Bool) async throws {
        try await withFixture { model, _ in
            if !fixed { model.record.current.proxy.fixedTarget = "localhost:8080" }
            let saved = model.config
            var next = saved
            next.proxy.fixedTarget = fixed ? "[::1]:8081" : nil
            model.page = .settings
            model.settingsTab = .proxy
            // 离屏 NSScrollView 不列出虚拟按钮，直接挂载与页面相同的只读区域。
            let settings = MountedConsole(model, content: EntryUsageView(draft: saved.proxy))
            let routes = MountedConsole(model, content: RouteAddressView())
            defer { settings.unmount(); routes.unmount() }
            func copyLabels(_ value: Bool) -> (String, String) {
                value ? ("复制 本地映射地址", "复制本地映射地址") : ("复制 SOCKS5", "复制应用代理地址")
            }
            let before = copyLabels(!fixed)
            let after = copyLabels(fixed)
            try #require(settings.button(before.0) != nil && routes.button(before.1) != nil)
            model.record.pending = PendingChange(phase: .starting, config: next)
            model.phase = .starting
            for phase in [OperationPhase.starting, .cancelling] {
                model.phase = phase
                #expect(settings.button(after.0) != nil && !settings.enabled(after.0))
                #expect(routes.button(after.1) != nil && !routes.enabled(after.1))
                #expect(settings.button(before.0) == nil && routes.button(before.1) == nil)
                #expect(model.config == saved && model.address == nil && model.probe.request == nil)
            }
        }
    }
}

extension LifecycleTests {
    @Test(arguments: [true, false])
    func quitPromptKeepsItsActionsWhenTheSnapshotChanges(unknown: Bool) async throws {
        try await withFixture { model, control in
            var preferences = model.config.preferences
            preferences.keepRunningOnQuit = false
            model.updatePreferences(preferences)
            model.start()
            await model.operation?.value
            let live = control.current
            var quit = false
            model.quitApplication = { quit = true }
            if unknown {
                control.current = ServiceSnapshot(state: .unknown)
                await model.syncStatus()
            }
            model.requestQuit()
            let prompt = try #require(model.confirmation)
            let ui = MountedConsole(model, content: ConfirmationView(prompt: prompt))
            defer { ui.unmount() }
            let other = try #require(prompt.alternative)
            let actions = unknown ? [prompt.action, other, prompt.cancel] : [other, prompt.action, prompt.cancel]
            try #require(ui.labels.filter(actions.contains) == actions)
            let position = try #require(ui.button(other)?.accessibilityFrame?())
            control.current = unknown ? live : ServiceSnapshot(state: .unknown)
            await model.syncStatus()
            try #require((model.snapshot.state == .unknown) != unknown && model.confirmation?.id == prompt.id)
            #expect(ui.labels.filter(actions.contains) == actions)
            #expect(ui.button(other)?.accessibilityFrame?() == position)
            try await confirm(model, alternative: true)
            #expect(!quit && !control.actions.contains(.stop))
        }
    }

    @Test func rejectedLogNavigationCannotChangeTheFrozenView() async throws {
        try await withFixture { model, control in
            var options = model.config.probes
            options.connect.url = "https://check.test/"
            try #require(model.saveProbes(options))
            model.start()
            await model.operation?.value
            model.navigate(.diagnostics)
            let ui = MountedConsole(model, content: ConsoleRoot())
            defer { ui.unmount() }
            model.runCheck()
            let link = "查看相关日志"
            try await ui.waitUntil { model.probe.passed == true && ui.enabled(link) }
            let id = try #require(model.probe.request?.probeID)
            let filter = LogFilter(level: "WARN", search: "原有筛选")
            model.activity.logFilter = filter
            model.activity.selectedLogID = "selected"
            model.activity.pauseLogs()
            let pause = try #require(model.activity.pausedAt)
            var resume: CheckedContinuation<Void, Never>?
            control.onPreflight = { await withCheckedContinuation { resume = $0 } }
            defer { resume?.resume() }
            control.restartReasons = ["listenPort"]
            model.choose(.route(id: model.config.routes[1].id))
            try await ui.waitUntil { resume != nil }
            #expect(!ui.enabled(link) && !ui.enabled("日志"))
            model.showLogs(probeID: id, caseID: model.probe.selectedID)
            #expect(model.page == .diagnostics && model.activity.logFilter == filter)
            #expect(model.activity.selectedLogID == "selected" && model.activity.pausedAt == pause)
            resume?.resume()
            resume = nil
            await model.operation?.value
            try #require(model.confirmation != nil)
            model.showLogs(probeID: id, caseID: model.probe.selectedID)
            #expect(model.activity.logFilter == filter && model.activity.pausedAt == pause)
            model.confirmation = nil
            try await ui.waitUntil { ui.enabled(link) }
            try #require(ui.button(link)?.accessibilityPerformPress?() == true)
            try await ui.waitUntil { model.page == .logs }
            #expect(model.activity.selectedLogID == nil && model.activity.pausedAt == nil)
            #expect(model.activity.logFilter == LogFilter(probeID: id, caseID: model.probe.selectedID))
        }
    }

    @Test(arguments: [true, false], [true, false])
    func lateRestoreIdentifiesTheActualServiceUntilResolved(fixed: Bool, cancelling: Bool) async throws {
        try await withFixture { model, control in
            var saved = model.config
            saved.routes[0].name = "引导线路"
            saved.routes[1].name = "恢复线路"
            saved.routePolicy = .locked
            saved.proxy.fixedTarget = fixed ? nil : "localhost:8080"
            saved.probes.connect.url = "https://check.test/"
            var previous = saved
            previous.selectedRouteID = previous.routes[1].id
            previous.proxy.fixedTarget = fixed ? "[::1]:8081" : nil
            var next = model.record
            next.current = saved
            next.previous = previous
            var draft = WizardDraft(step: 4, runtime: saved.runtime, endpoint: saved.endpoints[0],
                                    route: saved.routes[0], proxy: saved.proxy, probes: saved.probes)
            draft.proxy.listenPort = "51710"
            next.wizard = draft
            try #require(model.persist(next))
            model.continueSetup()
            let ui = MountedConsole(model, content: VStack { SetupVerification(compact: true, repair: { _ in }) })
            defer { ui.unmount() }
            control.onStart = {
                control.current = ServiceSnapshot(state: .absent)
                throw DesktopError.offline
            }
            model.launchWizard(check: true)
            await model.operation?.value
            try #require(model.recovery == .candidate && model.wizard == draft)
            let lock = model.store.directory.appending(path: "config.lock")
            control.onStart = {
                if cancelling {
                    model.cancelStart()
                    control.onStop = { throw DesktopError.offline }
                } else {
                    try FileManager.default.removeItem(at: lock)
                    try FileManager.default.createDirectory(at: lock, withIntermediateDirectories: false)
                }
            }
            model.retryCandidate(restore: true)
            try await confirm(model)
            try #require(model.recovery == (cancelling ? .cancelledStart : .writeBack))
            try #require(model.config == previous && model.snapshot.state == .listening)
            #expect(model.record.current == saved && !model.canProbe && model.wizard == draft)
            let status = ui.labels.joined(separator: " ")
            #expect(status.contains("恢复线路") && !status.contains("引导线路"))
            #expect(status.contains("本地" + previous.proxy.entryName))
            #expect(status.contains("HTTPS 请求") != fixed)
            #expect(status.contains("等待停止") == cancelling)
            #expect(!status.contains("已就绪") && !status.contains("建链成功"))
            if cancelling {
                control.onStop = nil
                model.requestStop()
                try await confirm(model)
                #expect(model.snapshot.state == .absent && model.record.current == saved)
            } else {
                try FileManager.default.removeItem(at: lock)
                try #require(model.commitCandidate())
                #expect(model.record.current == previous)
            }
            #expect(model.record.pending == nil && model.wizard == draft)
            #expect(ui.labels.joined().contains("引导线路"))
            #expect(!control.actions.contains(.probe))
        }
    }

    @Test(arguments: [ServiceState.unknown, .backoff, .starting], [false, true])
    func mountedWizardProtectsOnlyInputsThatWillBeReplaced(state: ServiceState, independent: Bool) async throws {
        try await withFixture { model, control in
            var saved = model.config
            if independent { saved.proxy.fixedTarget = "127.0.0.1:8001" }
            model.apply(saved)
            var draft = WizardDraft(step: 3, runtime: saved.runtime, endpoint: saved.endpoints[0],
                                    route: saved.routes[0], proxy: saved.proxy)
            draft.proxy.fixedTarget = "127.0.0.1:8001"
            model.wizard = draft
            model.continueSetup()
            let ui = MountedConsole(model, content: ConsoleRoot())
            defer { ui.unmount() }
            let target = try #require(draft.proxy.fixedTarget)
            try #require(ui.input(target)?.isEnabled == true)
            control.onStart = {
                #expect(model.canCancelStart && ui.enabled("取消启动"))
                if state == .unknown { control.onSnapshot = { throw DesktopError.conflict } }
                else { control.current.state = state; control.current.restartCount = 1 }
                throw DesktopError.offline
            }
            model.launchWizard(check: true)
            await model.operation?.value
            try #require(model.snapshot.state == state && model.recovery == nil && model.showWizard)
            let input = try #require(ui.input(target))
            #expect(input.isEnabled == independent)
            let changed = "127.0.0.1:8002"
            if input.isEnabled {
                try await ui.replace(target, with: changed)
                try await ui.waitUntil { model.wizard.proxy.fixedTarget == changed }
                model.deferWizard()
                #expect(try model.store.load().wizard?.proxy.fixedTarget == changed)
            }
            let before = try model.store.load().wizard
            control.onSnapshot = nil
            control.current.state = .listening
            await model.syncStatus()
            let after = try model.store.load()
            #expect(after.pending == nil && after.current.proxy == draft.proxy)
            #expect(after.wizard == before && model.wizard == before)
            #expect(!control.actions.contains(.probe))
        }
    }

    @Test(arguments: [true, false])
    func explicitWizardRetryChecksOnceWithoutSavingTheIndependentEdit(fixed: Bool) async throws {
        try await withFixture { model, control in
            var saved = model.config
            saved.probes.connect.url = "https://saved.test/"
            if fixed { saved.proxy.fixedTarget = "[::1]:8080" }
            model.apply(saved)
            model.wizard = WizardDraft(step: 4, runtime: saved.runtime, endpoint: saved.endpoints[0],
                                       route: saved.routes[0], proxy: saved.proxy, probes: saved.probes)
            model.continueSetup()
            control.onStart = {
                control.onSnapshot = { throw DesktopError.conflict }
                throw DesktopError.offline
            }
            model.launchWizard(check: true)
            await model.operation?.value
            try #require(model.snapshot.state == .unknown && model.record.pending?.wizardCheck == true)
            model.navigate(.settings)
            model.settingsTab = .proxy
            let ui = MountedConsole(model, content: ConsoleRoot())
            defer { ui.unmount() }
            try await ui.replace(saved.proxy.listenPort, with: "51012")
            try await ui.waitUntil { model.dirty }
            control.onStart = nil
            control.onSnapshot = nil
            control.current = ServiceSnapshot(state: .absent)
            await model.syncStatus()
            try #require(model.recovery == .candidate && ui.enabled("重试并检查"))
            try #require(ui.button("重试并检查")?.accessibilityPerformPress?() == true)
            try await ui.waitUntil { !model.busy && model.snapshot.state == .listening && !model.probe.isRunning }
            let checks = control.calls.filter { $0.action == .probe }
            #expect(checks.count == 1 && checks.first?.expected == model.snapshot.instance)
            #expect(checks.first?.probe?.mode == (fixed ? .fixed : .quick))
            #expect(model.dirty && ui.input("51012") != nil && model.page == .settings)
            #expect(model.config == saved && !model.showWizard)
            #expect(try model.store.load().current == saved)
        }
    }
}

extension MountedConsole {
    // AppKit 的滚动区域可能不列出虚拟按钮，按可见的按钮文本命中同一挂载树。
    func recentButton(_ title: String) -> AnyObject? {
        view.layoutSubtreeIfNeeded()
        for y in stride(from: view.bounds.minY, to: view.bounds.maxY, by: 10) {
            let at = view.convert(NSPoint(x: view.bounds.midX, y: y), to: nil)
            guard let item = view.accessibilityHitTest(window.convertPoint(toScreen: at)) as AnyObject?,
                  item.accessibilityRole?() == .button else { continue }
            let name = item.accessibilityLabel?() ?? item.accessibilityTitle?() ?? ""
            if name.contains(title) { return item }
        }
        return nil
    }
}

extension LifecycleTests {
    @Test func recentEventAndBackControlsRespectBlockedNavigation() async throws {
        try await withFixture { model, _ in
            let entry = LogEvent(supervisorID: "test", seq: 1, at: "2026-01-01T10:11:12.343Z",
                                 source: "client", level: "INFO", kind: "tunnel.opened", message: "已接通本次隧道")
            model.activity.ingest(runID: nil, metrics: nil, events: [entry], gap: false)
            model.activity.logFilter.search = "old"
            model.activity.pauseLogs()
            // 最近事件在页面下方，窗口要高到不必滚动就能看见。
            let ui = MountedConsole(model, content: ConsoleRoot(), height: 1500)
            defer { ui.unmount() }
            try #require(ui.recentButton(entry.message)?.isAccessibilityEnabled?() == true)
            model.phase = .validating
            let busy = try #require(ui.recentButton(entry.message))
            #expect(busy.isAccessibilityEnabled?() == false)
            if busy.isAccessibilityEnabled?() == true { _ = busy.accessibilityPerformPress?() }
            #expect(model.page == .overview && model.activity.logFilter.search == "old")
            #expect(model.activity.pausedAt != nil && model.activity.selectedLogID == nil)
            model.phase = .idle
            try #require(ui.recentButton(entry.message)?.accessibilityPerformPress?() == true)
            try await ui.waitUntil { model.page == .logs }
            #expect(model.activity.selectedLogID == entry.id && model.activity.pausedAt == nil)
            #expect(model.activity.logFilter == LogFilter())
            model.navigate(.routes)
            model.editor = .route(model.config.routes[0])
            try #require(ui.enabled("返回"))
            model.phase = .validating
            #expect(!ui.enabled("返回"))
        }
    }
}
