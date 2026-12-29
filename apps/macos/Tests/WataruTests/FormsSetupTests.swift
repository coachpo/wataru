import Foundation
import Observation
import Testing
@testable import Wataru

struct FormsSetupTests {
    private func configuredDraft() -> WizardDraft {
        let endpoint = Endpoint(name: "测试出口", serverName: "exit.test", tokenFile: "/fixture/client.token")
        return WizardDraft(step: 3,
                           endpoint: endpoint, route: Route(name: "映射", endpointID: endpoint.id, dialPort: "57725"))
    }

    @Test func firstRouteAcceptsDeferredCheckButRejectsInvalidInput() {
        var draft = configuredDraft()
        #expect(draft.routeErrors.isEmpty)
        #expect(ProbeRequest(draft.probes) == nil)

        draft.route.dialPort = draft.proxy.listenPort
        draft.probes.connect.url = "http://example.test/"
        draft.probes.connect.expectedStatus = "600"
        #expect(Set(draft.routeErrors.keys) == ["dialPort", "url", "expectedStatus"])

        draft.proxy.listenPort = "0"
        draft.probes.connect.url = "https://example.test/"
        draft.probes.connect.expectedStatus = "204"
        #expect(draft.routeErrors.isEmpty)
        #expect(ProbeRequest(draft.probes)?.cases.first?.expectedStatus == 204)
        draft.proxy.listenPort = "65536"
        #expect(draft.routeErrors["listenPort"] != nil)
    }

    @MainActor
    @Test(arguments: ["127.0.0.1", "192.0.2.18", "exit.test"], [false, true])
    func firstTCPRouteUsesOnlyTheChosenPresetForSaveAndLaunch(host: String, preset: Bool) async throws {
        let store = ConfigStore(directory: FileManager.default.temporaryDirectory.appending(path: UUID().uuidString))
        defer { try? FileManager.default.removeItem(at: store.directory) }
        var draft = configuredDraft()
        draft.route.dialHost = host
        #expect(!draft.usesFixedProxy(in: Configuration()))
        draft.fixedProxy = preset
        draft.proxy.listenPort = "41902"
        draft.route.dialPort = "41901"
        draft.probes.connect.url = "https://example.test/"
        let control = SimulatedControl()
        let model = AppModel(store: store, control: control)
        defer { model.draftSave?.cancel(); model.toastTimer?.cancel(); model.probe.cancel() }
        model.ingest(control.current)
        model.wizard = draft
        #expect(draft.usesFixedProxy(in: model.config) == preset)
        let expected = try #require(model.wizardCandidate.launchConfig)
        #expect(expected.configuration.policy.mode == (preset ? .proxy : .smart))
        #expect(expected.selection.policy == (preset ? .locked : .automatic) && !expected.selection.direct)
        #expect(expected.inbound.connectTimeoutMs == (preset ? 45_000 : 15_000))
        #expect(expected.inbound.listenPort == 41902)
        #expect(expected.route?.dialHost == host && expected.route?.dialPort == 41901 && expected.route?.kind == .tcp)
        model.launchWizard(check: true)
        await model.operation?.value
        let saved = try store.load()
        #expect(saved.current.launchConfig == expected)
        #expect(control.calls.first { $0.action == .preflight }?.config == expected)
        var launched = expected
        launched.networkID = model.networkID
        #expect(control.calls.first { $0.action == .start }?.config == launched)
        #expect(!control.actions.contains(.uu) && !control.actions.contains(.cloudflareLogin))
        #expect(!draft.offersFixedProxy(in: saved.current))
    }

    @Test func fixedPresetRespectsPreviousDecisionsAndOnlyAppliesToFirstManualProxy() throws {
        let store = ConfigStore(directory: FileManager.default.temporaryDirectory.appending(path: UUID().uuidString))
        defer { try? FileManager.default.removeItem(at: store.directory) }
        var draft = configuredDraft()
        var config = Configuration()
        config.policy.mode = .proxy
        config.routePolicy = .locked
        #expect(!draft.usesFixedProxy(in: config))
        let additional = draft.applying(to: config)
        #expect(additional.policy.mode == .proxy && additional.routePolicy == .locked)
        #expect(additional.limits.connectSeconds == "15")
        _ = try store.save(ConfigRecord(wizard: draft))
        draft = try #require(store.load().wizard)
        let untouched = draft.applying(to: Configuration())
        #expect(untouched.policy.mode == .smart && untouched.routePolicy == .automatic)
        #expect(untouched.limits.connectSeconds == "15")

        draft.fixedProxy = true
        var custom = config
        custom.limits.connectSeconds = "28"
        custom.policy.mode = .custom
        custom.routePolicy = .preferUU
        let resumed = try #require(draft.mergingChanges(from: config, to: custom))
        #expect(!resumed.usesFixedProxy(in: custom))
        #expect(resumed.applying(to: custom).limits == custom.limits)
        #expect(resumed.applying(to: custom).policy == custom.policy)
        #expect(resumed.applying(to: custom).routePolicy == custom.routePolicy)
        var saved = untouched
        saved.limits.connectSeconds = "28"
        #expect(draft.applying(to: saved).limits == saved.limits)
        #expect(draft.applying(to: saved).routePolicy == saved.routePolicy)

        draft.proxy.fixedTarget = "localhost:8080"
        #expect(!draft.offersFixedProxy(in: config))
        draft.proxy.fixedTarget = nil
        draft.capture.mode = .system
        #expect(!draft.usesFixedProxy(in: config))
    }

    @Test(arguments: [Transport.uu, .cloudflare])
    func presetBelongsToTheEntryNotTheTransport(transport: Transport) throws {
        let config = Configuration()
        var draft = configuredDraft()
        draft.route.transport = transport
        draft.route.uu = UUDestination(deviceID: "desktop")
        draft.route.hostname = "edge.example.test"
        #expect(draft.offersFixedProxy(in: config) && !draft.usesFixedProxy(in: config))
        #expect(draft.applying(to: config).policy.mode == .smart)
        draft.fixedProxy = true
        draft = try JSONDecoder().decode(WizardDraft.self, from: JSONEncoder().encode(draft))
        #expect(draft.usesFixedProxy(in: config))
        let launch = try #require(draft.applying(to: config).launchConfig)
        #expect(launch.configuration.policy.mode == .proxy && launch.selection.policy == .locked)
        #expect(launch.inbound.connectTimeoutMs == 45_000 && launch.route?.dialPort == nil)
        #expect((launch.route?.uu != nil) == (transport == .uu))
        #expect((launch.route?.cloudflare != nil) == (transport == .cloudflare))
        draft.route.transport = .tcp
        #expect(draft.usesFixedProxy(in: config))
        let tcp = try #require(draft.applying(to: config).launchConfig?.route)
        #expect(tcp.uu == nil && tcp.cloudflare == nil && tcp.dialPort == 57725)
        draft.fixedProxy = false
        draft.route.transport = transport
        #expect(!draft.usesFixedProxy(in: config))
    }

    @Test func completedCheckBelongsToCurrentListenerRouteAndExpectation() throws {
        var draft = configuredDraft()
        draft.probes.connect.url = "https://example.test/"
        let request = try #require(ProbeRequest(draft.probes))
        var snapshot = ServiceSnapshot(state: .listening, routeID: draft.route.id)
        #expect(!draft.matchesCheck(nil, snapshot: snapshot))
        #expect(draft.matchesCheck(request, snapshot: snapshot))
        snapshot.state = .backoff
        #expect(!draft.matchesCheck(request, snapshot: snapshot))
        snapshot.state = .listening
        snapshot.routeID = "another"
        #expect(!draft.matchesCheck(request, snapshot: snapshot))
        snapshot.routeID = draft.route.id
        draft.probes.connect.url = "https://other.test/"
        #expect(!draft.matchesCheck(request, snapshot: snapshot))
        draft.probes.connect.url = "https://example.test/"
        draft.probes.connect.expectedText = "connected"
        #expect(!draft.matchesCheck(request, snapshot: snapshot))
        draft.probes.connect.expectedText = ""
        draft.probes.connect.expectedStatus = "204"
        #expect(!draft.matchesCheck(request, snapshot: snapshot))
    }

    @Test func fixedEntryDisregardsHTTPFieldsAndNeverPersistsMistypedCredentials() throws {
        var draft = configuredDraft()
        draft.probes.connect.url = "https://alice:example@test/"
        draft.probes.connect.expectedStatus = "x"
        draft.proxy.fixedTarget = "user:example@test:443"
        #expect(draft.routeErrors["fixedTarget"] != nil)
        #expect(draft.persistable.proxy.fixedTarget == "")
        #expect(draft.persistable.probes.connect.url.isEmpty)
        draft.proxy.fixedTarget = "127.0.0.1:8080"
        #expect(draft.routeErrors.isEmpty)
        #expect(draft.hasCheckTarget)
        let snapshot = ServiceSnapshot(state: .listening, routeID: draft.route.id)
        #expect(draft.matchesCheck(.fixed, snapshot: snapshot))
        let quick = try #require(ProbeRequest(ProbeOptions(connect: .init(url: "https://test/"))))
        #expect(!draft.matchesCheck(quick, snapshot: snapshot))
        draft.proxy.fixedTarget = nil
        #expect(!draft.matchesCheck(.fixed, snapshot: snapshot))
        #expect(Set(draft.routeErrors.keys) == ["url", "expectedStatus"])
    }

    @MainActor
    @Test func deferredCheckRedactsUserInfoEvenInIncompleteURLs() throws {
        let store = ConfigStore(directory: FileManager.default.temporaryDirectory.appending(path: UUID().uuidString))
        defer { try? FileManager.default.removeItem(at: store.directory) }
        let model = AppModel(store: store, control: WizardControl())
        model.wizard = configuredDraft()
        for url in ["alice:example@test:443", "//alice@test/", "https://alice:example@test:bad/path"] {
            model.showWizard = true
            model.wizard.probes.connect.url = url
            model.deferWizard()
            #expect(try store.load().wizard?.probes.connect.url == "")
            #expect(model.wizard.probes.connect.url == url)
        }
        for url in ["https://test/a@b?address=x@y", "test/a@b", "https://test:bad/path@host"] {
            model.showWizard = true
            model.wizard.probes.connect.url = url
            model.deferWizard()
            #expect(try store.load().wizard?.probes.connect.url == url)
        }
    }

    @MainActor
    @Test(arguments: [
        ProbeTarget(), ProbeTarget(url: "http://example.test/"),
        ProbeTarget(url: "https://example.test/", expectedStatus: "600")
    ])
    func switchingDeferredSetupBackToProxyRequiresAValidCheck(_ hidden: ProbeTarget) throws {
        var draft = configuredDraft()
        draft.step = 4
        draft.proxy.fixedTarget = "127.0.0.1:8080"
        draft.probes.connect = hidden
        var current = Configuration(runtime: draft.runtime, proxy: draft.proxy)
        current.upsert(draft.endpoint)
        current.upsert(draft.route)
        current.probes.connect.url = "https://saved.test/"
        let store = ConfigStore(directory: FileManager.default.temporaryDirectory.appending(path: UUID().uuidString))
        defer { try? FileManager.default.removeItem(at: store.directory) }
        _ = try store.save(ConfigRecord(current: current, wizard: draft))
        let control = WizardControl()
        let model = AppModel(store: store, control: control)
        defer { model.toastTimer?.cancel() }
        model.ingest(control.snapshot)
        current.proxy.fixedTarget = nil
        model.apply(current)
        #expect(try store.load().wizard?.step == 3)

        model.ingest(ServiceSnapshot(state: .listening, supervisorID: "managed", runID: "existing",
                                     routeID: draft.route.id, configRevision: "active"))
        model.continueSetup()
        #expect(model.wizard.probes.connect == hidden)
        model.launchWizard(check: true)
        #expect(try store.load().current == current)
        #expect(model.wizard.step == 3 && !model.showProbeOptions)
        #expect(control.requests.isEmpty)
    }

    @Test func switchingDeferredSetupKeepsValidVerificationStep() throws {
        var draft = configuredDraft()
        draft.step = 4
        draft.proxy.fixedTarget = "127.0.0.1:8080"
        draft.probes.connect.url = "https://example.test/"
        let fixed = Configuration(proxy: draft.proxy)
        let resumed = try #require(draft.mergingChanges(from: fixed, to: Configuration()))
        #expect(resumed.step == 4 && !resumed.proxy.isFixed)
        #expect(resumed.probes == draft.probes)
    }

    @Test func deferredEditsStayIndependentOfChangesToOtherFields() throws {
        var draft = configuredDraft()
        var original = Configuration(runtime: draft.runtime)
        original.upsert(draft.endpoint)
        original.upsert(draft.route)
        draft.runtime.corePath = "/fixture/draft-core"
        draft.endpoint.tokenFile = "/fixture/draft-token"
        draft.route.dialPort = "40009"
        draft.probes.connect.url = "https://draft.test/"
        var updated = original
        updated.endpoints[0].name = "新出口名称"
        updated.routes[0].name = "新线路名称"
        updated.probes.http.url = "http://check.test/"
        let resumed = try #require(draft.mergingChanges(from: original, to: updated))
        #expect(resumed.runtime == draft.runtime)
        #expect(resumed.endpoint.name == updated.endpoints[0].name)
        #expect(resumed.endpoint.tokenFile == draft.endpoint.tokenFile)
        #expect(resumed.route.name == updated.routes[0].name)
        #expect(resumed.route.dialPort == draft.route.dialPort)
        #expect(resumed.probes.connect == draft.probes.connect)
        #expect(resumed.probes.http == updated.probes.http)
        updated.runtime.corePath = "/fixture/new-core"
        let moved = try #require(draft.mergingChanges(from: original, to: updated))
        #expect(moved.runtime == updated.runtime && moved.endpoint == resumed.endpoint && moved.route == resumed.route)
    }

    @MainActor
    @Test func applyingListenerPortKeepsDeferredEntryModeAndIndependentFields() throws {
        let store = ConfigStore(directory: FileManager.default.temporaryDirectory.appending(path: UUID().uuidString))
        defer { try? FileManager.default.removeItem(at: store.directory) }
        let model = AppModel(store: store, control: WizardControl())
        defer { model.toastTimer?.cancel() }
        model.ingest(ServiceSnapshot(state: .absent))
        var draft = configuredDraft()
        draft.proxy.listenHost = "::1"
        draft.proxy.fixedTarget = "[::1]:8080"
        model.wizard = draft
        model.deferWizard()
        var saved = model.config
        saved.proxy.listenPort = "0"
        model.apply(saved)
        draft.proxy.listenPort = "0"
        #expect(try store.load().current == saved)
        #expect(try store.load().wizard == draft)
        model.continueSetup()
        #expect(model.wizard == draft)
        model.deferWizard()
        saved.proxy.fixedTarget = "localhost:8081"
        model.apply(saved)
        draft.proxy.fixedTarget = "localhost:8081"
        #expect(try store.load().wizard == draft)
    }

    @MainActor
    @Test(arguments: [false, true])
    func setupOnlySavesTheVisibleCheckFields(fixed: Bool) throws {
        var draft = configuredDraft()
        if fixed { draft.proxy.fixedTarget = "[::1]:8080" }
        var config = Configuration(runtime: draft.runtime)
        config.probes = ProbeOptions(mode: .full,
            connect: ProbeTarget(url: "https://connect.test/"),
            socks: ProbeTarget(url: "https://socks.test/", expectedStatus: "202", expectedText: "socks"),
            http: ProbeTarget(url: "http://http.test/", expectedStatus: "203", expectedText: "http"))
        let store = ConfigStore(directory: FileManager.default.temporaryDirectory.appending(path: UUID().uuidString))
        defer { try? FileManager.default.removeItem(at: store.directory) }
        _ = try store.save(ConfigRecord(current: config, wizard: draft))
        let control = WizardControl()
        let model = AppModel(store: store, control: control)
        defer { model.toastTimer?.cancel() }
        model.ingest(control.snapshot)
        model.launchWizard(check: false)
        let saved = try store.load()
        #expect(saved.wizard == nil && saved.current.selectedRoute == draft.route)
        #expect(saved.current.probes.socks == config.probes.socks)
        #expect(saved.current.probes.http == config.probes.http)
        #expect(saved.current.probes.connect == (fixed ? config.probes.connect : draft.probes.connect))
        #expect(saved.current.probes.mode == (fixed ? .full : .quick))
        #expect(control.requests.isEmpty)
    }

    @MainActor
    @Test func saveWithoutTargetDoesNotStartOrProbe() throws {
        let draft = configuredDraft()
        let store = ConfigStore(directory: FileManager.default.temporaryDirectory.appending(path: UUID().uuidString))
        defer { try? FileManager.default.removeItem(at: store.directory) }
        _ = try store.save(ConfigRecord(wizard: draft))
        let control = WizardControl()
        let model = AppModel(store: store, control: control)
        model.ingest(control.snapshot)
        model.launchWizard(check: false)
        let saved = try store.load()
        #expect(saved.wizard == nil)
        #expect(saved.current.selectedRoute == draft.route)
        #expect(saved.current.selectedEndpoint == draft.endpoint)
        #expect(saved.current.probes.connect.url.isEmpty)
        #expect(!model.busy && !model.probe.isRunning)
        #expect(!model.showWizard && model.page == .overview)
        #expect(control.requests.isEmpty)
    }

    @MainActor
    @Test(.timeLimit(.minutes(1))) func restoredListenerOnlyChecksOnExplicitRetry() async throws {
        var draft = configuredDraft()
        draft.step = 4
        draft.probes.connect.url = "https://example.test/"
        var current = Configuration(runtime: draft.runtime, probes: draft.probes)
        current.upsert(draft.endpoint)
        current.upsert(draft.route)
        current.preferences.startOnOpen = true
        let store = ConfigStore(directory: FileManager.default.temporaryDirectory.appending(path: UUID().uuidString))
        defer { try? FileManager.default.removeItem(at: store.directory) }
        _ = try store.save(ConfigRecord(current: current, wizard: draft, configRevision: "active"))
        let control = WizardControl()
        control.snapshot = ServiceSnapshot(state: .listening, supervisorID: "managed", runID: "existing",
                                           routeID: draft.route.id, configRevision: "active",
                                           boundAddress: "127.0.0.1", boundPort: 57724)
        let model = AppModel(store: store, control: control)
        await model.bootstrap()
        #expect(model.wizard == draft)
        #expect(control.requests.map(\.action) == [.snapshot])
        #expect(model.probe.request == nil)

        model.showWizard = true
        model.launchWizard(check: true)
        let expected = try #require(model.probe.request)
        let (changes, done) = AsyncStream<Void>.makeStream()
        withObservationTracking {
            _ = model.probe.passed
        } onChange: { done.finish() }
        model.launchWizard(check: true)
        for await _ in changes {}

        #expect(model.probe.passed == true)
        #expect(control.requests.compactMap { $0.probe?.probeID } == [expected.probeID])
        #expect(control.requests.allSatisfy { $0.action == .probe || $0.action == .snapshot })
        #expect(control.requests.first { $0.action == .probe }?.expected?.runID == "existing")
        #expect(model.snapshot.runID == "existing")
        model.finishWizard()
        #expect(try store.load().wizard == nil)
    }
}

@MainActor
private final class WizardControl: DesktopControlling {
    var requests: [ControlRequest] = []
    var snapshot = ServiceSnapshot(state: .absent)

    func call<T: Decodable & Sendable>(
        _ request: ControlRequest, using runtime: RuntimeConfig, progress: ProgressHandler?
    ) async throws -> T {
        requests.append(request)
        if request.action == .snapshot { return try #require(snapshot as? T) }
        guard request.action == .probe, let probe = request.probe, let item = probe.cases.first else {
            throw DesktopError.conflict
        }
        let result = ProbeProgress(probeID: probe.probeID, caseID: item.caseID, protocol: item.protocol,
                                   stage: .response, outcome: .succeeded, httpStatus: 200)
        return try #require(ProbeResponse(probeID: probe.probeID, results: [result]) as? T)
    }
}
