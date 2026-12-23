import Foundation
import Observation
import Testing
@testable import SimpleTunnel

struct FormsSetupTests {
    private func configuredDraft() -> WizardDraft {
        let endpoint = Endpoint(name: "测试出口", serverName: "exit.test", tokenFile: "/fixture/client.token")
        return WizardDraft(step: 3, runtime: .init(nodePath: "/fixture/node", projectPath: "/fixture/app"),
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
