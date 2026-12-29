import Foundation
import Observation
import SwiftUI
import Testing
@testable import Wataru

@MainActor
@Suite(.timeLimit(.minutes(1)))
struct ProbeTests {
    private var quick: ProbeOptions {
        ProbeOptions(connect: ProbeTarget(url: "https://target.test/private", expectedText: "fixture-body"))
    }

    private func waitForResult(_ probe: ProbeController) async {
        while probe.isRunning {
            await withCheckedContinuation { waiter in
                withObservationTracking {
                    _ = probe.isRunning
                } onChange: {
                    waiter.resume()
                }
            }
        }
    }

    private func result(_ request: ProbeRequest, _ item: ProbeRequest.Item,
                        error: ProbeStage? = nil, code: String? = nil) -> ProbeProgress {
        ProbeProgress(probeID: request.probeID, caseID: item.caseID, protocol: item.protocol,
                      stage: error ?? .response, outcome: error == nil ? .succeeded : .failed, code: code,
                      resultByte: error == .target ? 4 : nil, httpStatus: error == nil ? 200 : nil,
                      elapsedMs: 42, finishedAt: "2026-01-01T10:00:00.123Z", retryable: code == "ECONNREFUSED")
    }

    @Test(arguments: [true, false])
    func probeChangesAreComparedAsSentBytes(changeURL: Bool) throws {
        let directory = FileManager.default.temporaryDirectory.appending(path: UUID().uuidString)
        defer { try? FileManager.default.removeItem(at: directory) }
        let store = ConfigStore(directory: directory)
        var original = quick
        original.connect.url = "https://target.test/\u{e9}"
        original.connect.expectedText = "\u{e9}"
        var changed = original
        if changeURL { changed.connect.url = "https://target.test/e\u{301}" }
        else { changed.connect.expectedText = "e\u{301}" }
        let wizard = WizardDraft(step: 4, probes: changed)
        let active = ServiceSnapshot(state: .listening, routeID: wizard.route.id)
        #expect(!wizard.matchesCheck(ProbeRequest(original), snapshot: active))
        #expect(wizard.matchesCheck(ProbeRequest(changed), snapshot: active))
        _ = try store.save(ConfigRecord(current: Configuration(probes: original), wizard: WizardDraft(probes: original)))
        let model = AppModel(store: store)
        model.showWizard = false
        model.ingest(ServiceSnapshot(state: .absent))
        try #require(model.saveProbes(changed))
        let record = try store.load()
        for target in [record.current.probes.connect, try #require(record.wizard?.probes.connect)] {
            #expect(Array(target.url.utf8) == Array(changed.connect.url.utf8))
            #expect(Array(target.expectedText.utf8) == Array(changed.connect.expectedText.utf8))
        }
    }

    @Test(arguments: [true, false])
    func checkEditorKeepsLiteralUTF8Changes(inWizard: Bool) throws {
        _ = NSApplication.shared
        let directory = FileManager.default.temporaryDirectory.appending(path: UUID().uuidString)
        defer { try? FileManager.default.removeItem(at: directory) }
        let store = ConfigStore(directory: directory)
        var options = quick
        options.connect.url = "https://target.test/\u{e9}"
        options.connect.expectedText = "\u{e9}"
        let wizard = WizardDraft(step: 3, probes: options)
        _ = try store.save(ConfigRecord(current: Configuration(probes: options), wizard: wizard))
        let model = AppModel(store: store)
        model.showWizard = inWizard
        model.ingest(ServiceSnapshot(state: .absent))
        @Bindable var form = model
        let editor = inWizard ? AnyView(SetupRouteFields(draft: $form.wizard, editProxy: .constant(false),
                                                        editExpectation: .constant(true), errors: [:])) :
            AnyView(ProbeOptionsSheet())
        let host = NSHostingView(rootView: editor.environment(model).environment(\.accessibilityEnabled, true))
        let window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 760, height: 900),
                              styleMask: .borderless, backing: .buffered, defer: false)
        window.isReleasedWhenClosed = false
        window.contentView = host
        defer {
            window.contentView = nil
            model.draftSave?.cancel()
        }
        @MainActor func input(_ view: NSView, containing text: String) -> NSTextField? {
            if let field = view as? NSTextField, field.isEditable, field.stringValue == text { return field }
            for child in view.subviews {
                if let field = input(child, containing: text) { return field }
            }
            return nil
        }
        host.layoutSubtreeIfNeeded()
        let url = "https://target.test/e\u{301}"
        let text = "e\u{301}"
        for (old, value) in [(options.connect.url, url), (options.connect.expectedText, text)] {
            let field = try #require(input(host, containing: old))
            field.stringValue = value
            NotificationCenter.default.post(name: NSControl.textDidChangeNotification, object: field)
            host.layoutSubtreeIfNeeded()
        }
        if inWizard {
            #expect(model.persistWizard())
        } else {
            let items = (host.accessibilityChildren() ?? []).map { $0 as AnyObject }
            let save = try #require(items.first { $0.accessibilityLabel?() == "保存" })
            try #require(save.isAccessibilityEnabled?() == true)
            #expect(save.accessibilityPerformPress?() == true)
        }
        let record = try store.load()
        let saved = try #require(inWizard ? record.wizard?.probes.connect : record.current.probes.connect)
        #expect(Array(saved.url.utf8) == Array(url.utf8))
        #expect(Array(saved.expectedText.utf8) == Array(text.utf8))
    }

    @Test(arguments: [true, false])
    func configurationRejectionDoesNotReportLostResultsOrAnExecutedCase(fixed: Bool) async {
        let probe = ProbeController()
        let reject: ProbeRunner = { _, _ in
            throw DesktopError(code: "ERR_PROBE_CONFIG", message: "无法执行链路检查")
        }
        if fixed {
            probe.startFixed(run: reject)
        } else {
            var options = quick
            options.mode = .full
            options.http.url = "http://target.test/"
            options.socks.url = "https://target.test/"
            probe.start(options: options, run: reject)
        }
        await waitForResult(probe)
        #expect(probe.passed == false && !probe.resultUnavailable && !probe.canReview)
        #expect(probe.repair == (fixed ? .proxy : .target))
        #expect(probe.report.contains("检查参数无效"))
        #expect(probe.report.contains("未执行") && !probe.report.contains("状态未知"))
        #expect(probe.results.isEmpty && probe.passedCount == 0)
        probe.reset()
        #expect(probe.repair == nil && probe.detail == nil)
    }

    @Test func probeHostsUseTheEncodedNameLimitWithoutCountingPathOrPort() throws {
        let boundary = String(repeating: "test.", count: 51)
        let over = boundary + "a"
        let escaped = String(repeating: "%61.", count: 96) + "a"
        for host in [boundary, escaped, "[::1]"] {
            let item = ProbeTarget(url: "https://\(host):12345/" + String(repeating: "x", count: 1024))
            #expect(item.error(for: .connect) == nil)
            #expect(ProbeRequest(ProbeOptions(connect: item)) != nil)
        }
        let target = ProbeTarget(url: "https://\(over)/")
        #expect(target.error(for: .connect)?.contains("255") == true)
        #expect(ProbeRequest(ProbeOptions(connect: target)) == nil)
        #expect(CopyKind.curl.text(address: "127.0.0.1:12345", target: target) == nil)
        var full = quick
        full.mode = .full
        full.socks.url = "https://target.test/"
        full.http.url = "http://\(over)/"
        #expect(ProbeRequest(full) == nil)
        let draft = WizardDraft(step: 3, probes: ProbeOptions(connect: target))
        #expect(draft.routeErrors["url"] != nil)
    }

    @Test(arguments: ["%C3%A9.", "%65%CC%81."])
    func escapedIDNUsesTheSameWireLimitAsPlainUnicode(label: String) throws {
        // 两种拼写在出口使用同一 xn--9ca 标签；加分隔点后每个标签占 8 字节。
        let proxy = "[::1]:8000"
        let valid = ProbeTarget(url: "https://" + String(repeating: label, count: 31) + "a/")
        let invalid = ProbeTarget(url: "https://" + String(repeating: label, count: 32) + "a/")
        #expect(ProbeRequest(ProbeOptions(connect: valid)) != nil)
        #expect(CopyKind.curl.text(address: proxy, target: valid) != nil)
        #expect(invalid.error(for: .connect) != nil)
        #expect(CopyKind.curl.text(address: proxy, target: invalid) == nil)
        #expect(ProbeRequest(ProbeOptions(connect: invalid)) == nil)
        #expect(WizardDraft(probes: ProbeOptions(connect: invalid)).routeErrors["url"] != nil)

        var full = quick
        full.mode = .full
        full.socks = invalid
        full.http.url = "http://example.test/"
        #expect(ProbeRequest(full) == nil)
        full.socks = valid
        full.http.url = invalid.url.replacingOccurrences(of: "https:", with: "http:")
        #expect(ProbeRequest(full) == nil)
    }

    @Test(arguments: ["xn--9ca.", "%C3%A9.", "%65%CC%81.", "é."])
    func wireNameBoundaryDoesNotDependOnTheHostSpelling(label: String) throws {
        for size in 253...256 {
            let suffix = String(repeating: "a", count: size - 248)
            let name = String(repeating: label, count: 31) + suffix
            let target = ProbeTarget(url: "https://\(name):8443/p?tag=[1-3]")
            let options = ProbeOptions(connect: target)
            let request = ProbeRequest(options)
            let curl = CopyKind.curl.text(address: "127.0.0.1:8000", target: target)
            if size > 255 {
                #expect(request == nil && curl == nil)
            } else {
                #expect(request?.cases.first?.url == target.url)
                let wireName = String(repeating: "xn--9ca.", count: 31) + suffix
                #expect(curl?.contains("https://\(wireName):8443/p?tag=[1-3]") == true)
            }
        }
    }

    @Test func escapedWideLabelsMayShrinkWhenConvertedToASCII() {
        let target = ProbeTarget(url: "https://" + String(repeating: "%EF%BD%81.", count: 80) + "a:12345/a")
        #expect(ProbeRequest(ProbeOptions(connect: target)) != nil)
    }

    @Test func onlyUserConfiguredRequestsAndValidProtocols() throws {
        #expect(ProbeRequest(ProbeOptions()) == nil)
        for url in ["https://user:pass@target.test/", "http://target.test", "file:///tmp/test", "https://",
                    "https://target.test:0/", "https://target.test:65536/", "https://target.test/a b"] {
            #expect(ProbeTarget(url: url).error(for: .connect) != nil)
        }
        let target = ProbeTarget(url: "https://[::1]:443/a?q=x@y")
        #expect(target.error(for: .connect) == nil)
        #expect(target.error(for: .socks) == nil)
        #expect(target.error(for: .http) != nil)
        for status in ["199", "600", "+200", "", "2xx"] {
            #expect(ProbeTarget(url: target.url, expectedStatus: status).error(for: .connect) != nil)
        }
        let request = try #require(ProbeRequest(quick))
        #expect(request.cases.map(\.protocol) == [.connect])
        #expect(request.deadlineMs == 75_000)
        let data = try JSONEncoder().encode(request)
        let json = try #require(try JSONSerialization.jsonObject(with: data) as? [String: Any])
        let first = try #require((json["cases"] as? [[String: Any]])?.first)
        #expect(first["protocol"] as? String == "CONNECT")
        #expect(first["expectedStatus"] as? Int == 200)
        #expect(first["expectedText"] as? String == "fixture-body")
    }

    @Test(arguments: [false, true], [false, true])
    func mountedProxyOptionsRequireAProxyAfterRecovery(fixed: Bool, edited: Bool) throws {
        _ = NSApplication.shared
        let directory = FileManager.default.temporaryDirectory.appending(path: UUID().uuidString)
        defer { try? FileManager.default.removeItem(at: directory) }
        let store = ConfigStore(directory: directory)
        let endpoint = Endpoint(name: "测试出口", serverName: "exit.test", tokenFile: "/fixture/test.token")
        let route = Route(name: "测试线路", endpointID: endpoint.id, dialPort: "57725")
        let saved = Configuration(endpoints: [endpoint], routes: [route], selectedRouteID: route.id, probes: quick)
        var candidate = saved
        candidate.proxy.listenPort = "51562"
        if fixed { candidate.proxy.fixedTarget = "localhost:8080" }
        let pending = PendingChange(phase: .starting, config: candidate)
        _ = try store.save(ConfigRecord(current: saved, pending: pending))
        let model = AppModel(store: store)
        let view = NSHostingView(rootView: ProbeOptionsSheet().environment(model).environment(\.accessibilityEnabled, true))
        let window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 480, height: 520),
                              styleMask: .borderless, backing: .buffered, defer: false)
        window.contentView = view
        defer { window.contentView = nil }
        view.layoutSubtreeIfNeeded()
        if edited {
            func target(in view: NSView) -> NSTextField? {
                if let field = view as? NSTextField, field.stringValue == quick.connect.url { return field }
                for child in view.subviews {
                    if let field = target(in: child) { return field }
                }
                return nil
            }
            let field = try #require(target(in: view))
            field.stringValue = "https://edited.test/"
            NotificationCenter.default.post(name: NSControl.textDidChangeNotification, object: field)
            view.layoutSubtreeIfNeeded()
        }

        // 面板在等待监管快照时打开，写回后检查网址与预期均未改变。
        model.ingest(ServiceSnapshot(state: .listening, supervisorID: "owner", runID: "new",
                                     requestID: pending.requestID, routeID: route.id,
                                     configRevision: pending.configRevision, boundAddress: "127.0.0.1", boundPort: 51562))
        view.layoutSubtreeIfNeeded()
        try #require(model.canProbe && model.config == candidate)
        let items = (view.accessibilityChildren() ?? []).map { $0 as AnyObject }
        let start = try #require(items.first { $0.accessibilityLabel?() == "开始检查" })
        let save = try #require(items.first { $0.accessibilityLabel?() == "保存" })
        let cancel = try #require(items.first { $0.accessibilityLabel?() == "取消" })
        #expect(start.isAccessibilityEnabled?() == !fixed)
        #expect(save.isAccessibilityEnabled?() == (edited && !fixed))
        #expect(cancel.isAccessibilityEnabled?() == true)
        let text = items.filter { $0.accessibilityRole?() == .staticText }
            .compactMap { item -> String? in item.accessibilityValue?() }
        #expect(text.contains { $0.contains("固定 TCP 映射") } == fixed)
    }

    @Test(arguments: [true, false])
    func probeSheetDistinguishesReloadFromRetriableSave(conflict: Bool) throws {
        _ = NSApplication.shared
        let fs = FileManager.default
        let directory = fs.temporaryDirectory.appending(path: UUID().uuidString)
        defer { try? fs.removeItem(at: directory) }
        let store = ConfigStore(directory: directory)
        let original = try store.save(ConfigRecord(current: Configuration(probes: quick)))
        let model = AppModel(store: store)
        model.ingest(ServiceSnapshot(state: .listening))
        let view = NSHostingView(rootView: ProbeOptionsSheet().environment(model).environment(\.accessibilityEnabled, true))
        let window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 480, height: 520),
                              styleMask: .borderless, backing: .buffered, defer: false)
        window.isReleasedWhenClosed = false
        window.contentView = view
        defer { window.contentView = nil }
        view.layoutSubtreeIfNeeded()
        @MainActor func input(_ node: NSView) -> NSTextField? {
            if let field = node as? NSTextField, field.stringValue == quick.connect.url { return field }
            for child in node.subviews {
                if let field = input(child) { return field }
            }
            return nil
        }
        let field = try #require(input(view))
        field.stringValue = "https://target.test/edited"
        NotificationCenter.default.post(name: NSControl.textDidChangeNotification, object: field)
        view.layoutSubtreeIfNeeded()
        let lock = directory.appending(path: "config.lock")
        if conflict {
            var other = original
            other.current.preferences.showMenuBar = false
            _ = try store.save(other)
        } else {
            try fs.removeItem(at: lock)
            try fs.createDirectory(at: lock, withIntermediateDirectories: false)
        }
        @MainActor func buttons() -> [AnyObject] { (view.accessibilityChildren() ?? []).map { $0 as AnyObject } }
        @MainActor func button(_ label: String) throws -> AnyObject {
            try #require(buttons().first { $0.accessibilityLabel?() == label })
        }
        try #require(try button("保存").accessibilityPerformPress?() == true)
        view.layoutSubtreeIfNeeded()
        try #require(model.saveFailed && model.needsReload == conflict)
        #expect(try button("保存").isAccessibilityEnabled?() == !conflict)
        #expect(try button("开始检查").isAccessibilityEnabled?() == !conflict)
        #expect(try button("取消").isAccessibilityEnabled?() == true)
        let text = buttons().filter { $0.accessibilityRole?() == .staticText }
            .compactMap { item -> String? in item.accessibilityValue?() }
        #expect(text.contains { $0.contains("重新载入") } == conflict)
        // 还原网址不会再次写入。临时故障应随本次编辑结束，版本冲突则必须保留。
        field.stringValue = quick.connect.url
        NotificationCenter.default.post(name: NSControl.textDidChangeNotification, object: field)
        view.layoutSubtreeIfNeeded()
        #expect(model.saveFailed == conflict && model.needsReload == conflict)
        #expect((model.issue != nil) == conflict)
        #expect(try button("开始检查").isAccessibilityEnabled?() == !conflict)
        field.stringValue = "https://target.test/edited"
        NotificationCenter.default.post(name: NSControl.textDidChangeNotification, object: field)
        view.layoutSubtreeIfNeeded()
        if conflict {
            let disk = try store.load()
            #expect(disk.current.probes == quick && !disk.current.preferences.showMenuBar)
        } else {
            try fs.removeItem(at: lock)
            try #require(try button("保存").accessibilityPerformPress?() == true)
            #expect(model.issue == nil && !model.saveFailed)
            #expect(try store.load().current.probes.connect.url == "https://target.test/edited")
        }
    }

    @Test func fullCheckPreservesFailureAndSelectsItsExactLogKey() async {
        let probe = ProbeController()
        var options = quick
        options.mode = .full
        options.socks.url = "https://target.test"
        #expect(ProbeRequest(options) == nil)
        options.http.url = "http://target.test"
        probe.start(options: options) { request, update in
            #expect(request.cases.map(\.protocol) == [.socks, .http, .connect])
            let results = request.cases.map { item in
                item.protocol == .http ? result(request, item, error: .target, code: "ERR_TARGET") : result(request, item)
            }
            results.forEach(update)
            #expect(probe.passed == nil)
            return ProbeResponse(probeID: request.probeID, results: results)
        }
        await waitForResult(probe)
        #expect(probe.passed == false)
        #expect(probe.passedCount == 2)
        #expect(probe.selectedID == probe.request?.cases[1].caseID)
        #expect(probe.failure?.probeID == probe.request?.probeID)
        #expect(probe.detail == "目标主机不可达")
        #expect(probe.status(at: .authentication) == .passed)
        #expect(probe.status(at: .target) == .failed)
        #expect(probe.status(at: .response) == .pending)
        #expect(probe.durationText == "126 ms")
        #expect(probe.report.contains("RESULT 0x04"))
        #expect(probe.report.contains("2026-01-01T10:00:00.123Z"))
        #expect(!probe.report.contains("target.test"))
        #expect(!probe.report.contains("fixture-body"))
        #expect(!probe.canReview)
        probe.selectedID = probe.request?.cases.last?.caseID
        #expect(probe.status(at: .response) == .passed)
        #expect(probe.passed == false)
    }

    @Test func routeTLSResultDoesNotFollowTheSelectedDetail() async throws {
        let directory = FileManager.default.temporaryDirectory.appending(path: UUID().uuidString)
        defer { try? FileManager.default.removeItem(at: directory) }
        let model = AppModel(store: ConfigStore(directory: directory))
        var options = quick
        options.mode = .full
        options.socks.url = "https://target.test"
        options.http.url = "http://target.test"
        model.record.current.upsert(Route(name: "测试", transport: .uu, uu: UUDestination(deviceID: "test")))
        model.probe.start(options: options) { request, _ in
            let results = request.cases.map { item in
                item.protocol == .socks ? result(request, item, error: .transport, code: "ECONNREFUSED")
                    : result(request, item)
            }
            return ProbeResponse(probeID: request.probeID, results: results)
        }
        await waitForResult(model.probe)
        let summary = model.checkedSummary(.transport).text
        let auth = model.checkedSummary(.authentication).text
        #expect(auth.contains("2/3"))
        #expect(summary.contains("2/3"))
        #expect(model.probe.status(at: .transport) == .failed)
        model.probe.selectedID = "connect"
        #expect(model.probe.status(at: .transport) == .passed)
        #expect(model.checkedSummary(.transport).text == summary)
        #expect(model.checkedSummary(.authentication).text == auth)
        model.probe.start(options: options) { _, _ in throw DesktopError.offline }
        await waitForResult(model.probe)
        #expect(model.checkedSummary(.transport).text == "状态未知")
        #expect(model.checkedSummary(.authentication).status == .unknown)
        #expect(model.probe.request?.cases.map(model.probe.caseLabel) == ["未知", "未知", "未知"])
    }

    @Test func fixedCheckSendsNoProxyOrHTTPOptionsAndStopsAtOpenResult() async throws {
        let probe = ProbeController()
        probe.startFixed { request, _ in
            let data = try JSONEncoder().encode(request)
            let json = try #require(try JSONSerialization.jsonObject(with: data) as? [String: Any])
            #expect(json["mode"] as? String == "fixed")
            let cases = try #require(json["cases"] as? [[String: String]])
            #expect(cases == [["caseID": "fixed", "protocol": "TCP"]])
            let result = ProbeProgress(probeID: request.probeID, caseID: "fixed", protocol: .tcp,
                                       stage: .target, outcome: .succeeded)
            return ProbeResponse(probeID: request.probeID, results: [result])
        }
        await waitForResult(probe)
        #expect(probe.passed == true)
        #expect(ProbeStage.steps(fixed: true) == [.local, .transport, .authentication, .target])
        #expect(probe.status(at: .target) == .passed)
        #expect(probe.status(at: .response) == .pending)
        #expect(!probe.report.contains("HTTP"))
        probe.startFixed { request, _ in
            let wrong = ProbeProgress(probeID: request.probeID, caseID: "fixed", protocol: .tcp,
                                       stage: .transport, outcome: .succeeded)
            return ProbeResponse(probeID: request.probeID, results: [wrong])
        }
        await waitForResult(probe)
        #expect(probe.passed == false)
        #expect(probe.status(at: .transport) == .unknown)
        #expect(!probe.report.contains("succeeded"))
        probe.startFixed { request, update in
            update(ProbeProgress(probeID: request.probeID, caseID: "fixed", protocol: .tcp, stage: .target))
            throw DesktopError.offline
        }
        await waitForResult(probe)
        #expect(probe.status(at: .transport) == .unknown)
        #expect(probe.status(at: .target) == .unknown)
    }

    @Test func fixedFailureRepairsRouteOrEntryRatherThanProbeURL() {
        let denied = ProbeProgress(probeID: "p", caseID: "fixed", protocol: .tcp,
                                   stage: .target, outcome: .failed, resultByte: 2)
        #expect(denied.finding?.repair == .proxy)
        #expect(denied.reportLine.contains("RESULT 0x02"))
        let loop = ProbeProgress(probeID: "p", caseID: "fixed", protocol: .tcp,
                                 stage: .transport, outcome: .failed, code: "ERR_SELF")
        #expect(loop.finding?.repair == .route)
        #expect(loop.reportLine.contains("ERR_SELF"))
    }

    @Test func outerSessionFailuresAreSeparateFromTLSAndOnlyTemporaryOnesAreRetried() async {
        let probe = ProbeController()
        func check(_ problem: UUProblem, retryable: Bool) async {
            probe.start(options: quick) { request, _ in
                var failure = result(request, request.cases[0], error: .uu, code: problem.rawValue)
                failure.retryable = retryable
                return ProbeResponse(probeID: request.probeID, results: [failure])
            }
            await waitForResult(probe)
        }
        await check(.sessionLost, retryable: true)
        #expect(probe.detail == "UU 会话已中断" && probe.canReview)
        #expect(probe.status(at: .local) == .passed)
        #expect(probe.status(at: .uu) == .failed)
        #expect(probe.status(at: .transport) == .pending)
        await check(.loginExpired, retryable: false)
        #expect(probe.repair == .account && !probe.canReview)
        #expect(probe.report.contains("CONNECT · UU · failed") && probe.report.contains("ERR_UU_LOGIN_EXPIRED"))
        await check(.targetRefused, retryable: true)
        #expect(probe.repair == .route && probe.canReview)
        #expect(ProbeStage.steps(fixed: false, usesUU: true) == [
            .local, .uu, .transport, .authentication, .target, .response,
        ])
        #expect(ProbeStage.steps(fixed: false, direct: true) == [.local, .direct, .response])
        #expect(!ProbeStage.steps(fixed: false).contains(.uu) && !ProbeStage.steps(fixed: true).contains(.uu))
    }

    @Test func uuNegotiationIsNeitherAnEndpointFailureNorProofOfBlockedUDP() throws {
        let request = try #require(ProbeRequest(quick))
        let route = Route(name: "内置 UU", transport: .uu, uu: UUDestination(deviceID: "fixture"))
        let failure = result(request, request.cases[0], error: .uu, code: "ERR_UU_NEGOTIATION_FAILED")
        let finding = try #require(failure.finding(for: route))
        #expect(finding.repair == .route)
        #expect(finding.suggestion.contains("会话描述") && finding.suggestion.contains("网络"))
        #expect(finding.suggestion.contains("通用 TCP") && finding.suggestion.contains("官方端口映射"))
        #expect(!finding.suggestion.contains("允许发出 UDP"))
        let refused = result(request, request.cases[0], error: .uu, code: "ERR_UU_TARGET_REFUSED")
        let endpoint = try #require(refused.finding(for: route))
        #expect(endpoint.suggestion.contains("已连通") && endpoint.suggestion.contains("被控设备"))
        #expect(!endpoint.suggestion.contains("Linux"))
    }

    @Test(arguments: ["127.0.0.1", "192.0.2.1", "2001:db8::1", "exit.test"])
    func tcpFailureDoesNotInventManagedSessionOrObscureIdentity(host: String) throws {
        let request = try #require(ProbeRequest(quick))
        let route = Route(name: "UU · Cloudflare", dialHost: host, dialPort: "21432",
                          uu: UUDestination(deviceID: "previous-device"), hostname: "old.test")
        let health = RouteHealth(id: route.id, endpointID: route.endpointID, kind: "tcp", state: "ready")
        #expect(route.diagnosticCarrier(health) == "拨号地址：\(route.address)")
        for (code, reason) in [("ECONNREFUSED", "拒绝"), ("ETIMEDOUT", "超时"), ("ECONNRESET", "中断"),
                               ("EPIPE", "中断"), ("ERR_TUNNEL_CLOSED", "中断")] {
            let failure = result(request, request.cases[0], error: .transport, code: code)
            let finding = try #require(failure.finding(for: route))
            #expect(finding.repair == .route)
            #expect(finding.title.contains(reason) && finding.suggestion.contains(route.address))
            #expect(failure.finding?.title == finding.title)
            for label in ["UU", "Cloudflare", "Access", "登录", "设备", "previous-device", "old.test"] {
                #expect(!finding.title.contains(label) && !finding.suggestion.contains(label))
            }
            #expect(!failure.reportLine.contains(route.address))
        }
        let cert = result(request, request.cases[0], error: .transport, code: "CERT_HAS_EXPIRED")
        let token = result(request, request.cases[0], error: .authentication, code: "ERR_TUNNEL_AUTH")
        let target = result(request, request.cases[0], error: .target, code: "ECONNREFUSED")
        #expect(cert.finding(for: route)?.repair == .identity)
        #expect(token.finding(for: route)?.repair == .identity)
        #expect(target.finding(for: route)?.repair == .target)
    }

    @Test func accessLoginAdviceAppliesOnlyToCloudflare() throws {
        let request = try #require(ProbeRequest(quick))
        let failure = result(request, request.cases[0], error: .transport, code: "ERR_CLOUDFLARE_LOGIN_REQUIRED")
        let tunnel = Route(transport: .cloudflare, hostname: "edge.test")
        let tcp = Route(name: "Cloudflare", dialPort: "57725", hostname: "edge.test")
        #expect(failure.finding(for: tunnel)?.title.contains("Access") == true)
        let finding = try #require(failure.finding(for: tcp))
        #expect(!finding.title.contains("Access") && !finding.suggestion.contains("Access"))
        #expect(finding.suggestion.contains(tcp.address))
        let uu = result(request, request.cases[0], error: .uu, code: "ERR_UU_LOGIN_REQUIRED")
        #expect(uu.finding(for: Route(transport: .uu))?.repair == .account)
        let generic = try #require(uu.finding(for: tcp))
        #expect(generic.repair == .route && !generic.title.contains("登录"))
        let health = RouteHealth(id: tcp.id, endpointID: tcp.endpointID, kind: "tcp", state: "ready",
                                 code: failure.code, path: "relay")
        #expect(!health.details.contains("登录") && !health.details.contains("TURN"))
    }

    @Test func capabilityLabelsRequireReportedEvidence() {
        var health = RouteHealth(id: "r", endpointID: "e", kind: "tcp", state: "ready", healthy: true)
        #expect(health.capabilitySummary == "UDP 未确认 · IP 隧道未确认")
        health.udp = true
        health.ip = false
        #expect(health.capabilitySummary == "支持 UDP · 不支持 IP 隧道")
    }

    @Test func protocolMismatchAndDisabledCapabilitiesHaveDifferentRemedies() throws {
        let request = try #require(ProbeRequest(quick))
        let mismatch = result(request, request.cases[0], error: .transport, code: "ERR_TUNNEL_ALPN")
        let disabled = result(request, request.cases[0], error: .transport, code: "ERR_TUNNEL_CAPABILITY")
        #expect(mismatch.finding?.suggestion.contains("Wataru 出口") == true)
        #expect(disabled.finding?.suggestion.contains("UDP 或 IP 隧道") == true)
    }

    @Test func certificateAttributionAndRedaction() throws {
        let request = try #require(ProbeRequest(quick))
        var failure = result(request, request.cases[0], error: .transport, code: "ERR_TLS_CERT_ALTNAME_INVALID")
        #expect(failure.finding?.repair == .identity)
        #expect(failure.finding?.title == "证书名称不匹配")
        failure = result(request, request.cases[0], error: .response, code: "ERR_TLS_CERT_ALTNAME_INVALID")
        #expect(failure.finding?.repair == .target)
        failure.code = "PRIVATE_FILE"
        #expect(!failure.reportLine.contains("PRIVATE_FILE"))
    }

    @Test func untrustedLeafIsAttributedToTheTLSConnectionBeingChecked() throws {
        let request = try #require(ProbeRequest(quick))
        let code = "UNABLE_TO_VERIFY_LEAF_SIGNATURE"
        let exit = result(request, request.cases[0], error: .transport, code: code)
        let site = result(request, request.cases[0], error: .response, code: code)
        #expect(exit.finding?.title == "出口证书验证失败")
        #expect(exit.finding?.repair == .identity)
        #expect(site.finding?.title == "目标站点 TLS 验证失败")
        #expect(site.finding?.repair == .target)
    }

    @Test func oversizedHTTPCheckRequestIsNotAnUnreachableLocalProxy() {
        let failure = ProbeProgress(probeID: "p", caseID: "http", protocol: .http, stage: .local,
                                    outcome: .failed, code: "HPE_HEADER_OVERFLOW")
        #expect(failure.finding?.title.contains("请求") == true)
        #expect(failure.finding?.suggestion.contains("网址") == true)
        #expect(failure.finding?.repair == .target)
        #expect(failure.reportLine.contains("HPE_HEADER_OVERFLOW"))
    }

    @Test func oversizedResponseIdentifiesTheCheckClientLimit() throws {
        let request = try #require(ProbeRequest(quick))
        let failure = result(request, request.cases[0], error: .response, code: "HPE_HEADER_OVERFLOW")
        #expect(failure.finding?.title.contains("响应头") == true)
        #expect(failure.finding?.title.contains("检查客户端") == true)
        #expect(failure.finding?.repair == .target)
        #expect(failure.reportLine.contains("HPE_HEADER_OVERFLOW"))
        #expect(!failure.reportLine.contains("target.test"))
    }

    @Test func partialResultsDoNotPassOrChangeTheUsersSelection() async {
        let probe = ProbeController()
        var options = quick
        options.mode = .full
        options.socks.url = "https://target.test"
        options.http.url = "http://target.test"
        probe.start(options: options) { request, update in
            let first = result(request, request.cases[0])
            update(first)
            probe.selectedID = first.caseID
            let second = result(request, request.cases[1])
            update(second)
            return ProbeResponse(probeID: request.probeID, results: [first, second])
        }
        await waitForResult(probe)
        #expect(probe.passed == false)
        #expect(probe.summary == "检查结果不可用")
        #expect(probe.selectedItem?.protocol == .socks)
        #expect(probe.passedCount == 2)
        #expect(probe.request?.cases.map(probe.caseLabel) == ["通过", "通过", "未知"])
        #expect(probe.report.contains("CONNECT · 状态未知"))
        #expect(!probe.canReview)
    }

    @Test func lateProgressCannotInvalidateReplacementCheck() async {
        let probe = ProbeController()
        let (entered, signal) = AsyncStream.makeStream(of: Void.self)
        var release: CheckedContinuation<Void, Never>?
        probe.start(options: quick) { request, update in
            update(ProbeProgress(probeID: request.probeID, caseID: request.cases[0].id,
                                 protocol: .connect, stage: .authentication))
            await withCheckedContinuation { suspended in
                release = suspended
                signal.yield()
            }
            let failure = result(request, request.cases[0], error: .authentication)
            update(failure)
            signal.finish()
            return ProbeResponse(probeID: request.probeID, results: [failure])
        }
        var events = entered.makeAsyncIterator()
        await events.next()
        #expect(probe.status(at: .authentication) == .checking)
        probe.start(options: quick) { _, _ in Issue.record("重复检查"); throw CancellationError() }
        probe.cancel()
        #expect(probe.status(at: .authentication) == .cancelled)
        #expect(probe.status(at: .target) == .pending)
        probe.start(options: quick) { request, _ in
            release?.resume()
            return ProbeResponse(probeID: request.probeID, results: [result(request, request.cases[0])])
        }
        await waitForResult(probe)
        await events.next()
        #expect(probe.passed == true)
        probe.invalidate()
        #expect(probe.request == nil)
        #expect(probe.passed == nil)
        #expect(probe.summary == "需重新检查")
    }

    @Test func automaticReviewIsOptInBoundedAndUsesFreshRequestIDs() async {
        let (events, clock) = AsyncStream.makeStream(of: Void.self)
        let probe = ProbeController(tick: { clock.yield() })
        var ids = Set<String>()
        let fail: ProbeRunner = { request, _ in
            #expect(ids.insert(request.probeID).inserted)
            let failure = result(request, request.cases[0], error: .transport, code: "ECONNREFUSED")
            return ProbeResponse(probeID: request.probeID, results: [failure])
        }
        probe.start(options: quick, run: fail)
        await waitForResult(probe)
        #expect(ids.count == 1)
        #expect(probe.canReview)
        probe.startAutomaticReview(run: fail)
        #expect(probe.remainingSeconds == 2)
        await waitForResult(probe)
        clock.finish()
        var ticks = 0
        for await _ in events { ticks += 1 }
        #expect(ticks == 17)
        #expect(ids.count == 4)
        #expect(!probe.canReview)
        #expect(probe.passed == false)
    }

    @Test func retryCanBeStoppedAndNeverContinuesAfterAuthFailure() async {
        let probe = ProbeController(tick: {})
        let fail: ProbeRunner = { request, _ in
            let failure = result(request, request.cases[0], error: .transport, code: "ECONNREFUSED")
            return ProbeResponse(probeID: request.probeID, results: [failure])
        }
        probe.start(options: quick, run: fail)
        await waitForResult(probe)
        probe.startAutomaticReview { _, _ in Issue.record("已取消复检"); throw CancellationError() }
        probe.cancel()
        #expect(probe.cancelled)
        probe.start(options: quick, run: fail)
        await waitForResult(probe)
        probe.startAutomaticReview { request, _ in
            let failure = result(request, request.cases[0], error: .authentication, code: "ERR_TUNNEL_AUTH")
            return ProbeResponse(probeID: request.probeID, results: [failure])
        }
        await waitForResult(probe)
        #expect(probe.retryAttempt == 1)
        #expect(probe.repair == .identity)
        #expect(!probe.canReview)
    }
}
