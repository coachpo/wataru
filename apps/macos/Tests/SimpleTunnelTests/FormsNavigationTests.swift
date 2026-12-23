import Foundation
import Testing
@testable import SimpleTunnel

@MainActor
struct FormsNavigationTests {
    private func withRoutes(_ body: (AppModel, Route, Route) throws -> Void) throws {
        let directory = FileManager.default.temporaryDirectory.appending(path: UUID().uuidString)
        defer { try? FileManager.default.removeItem(at: directory) }
        let store = ConfigStore(directory: directory)
        let endpoint = Endpoint(name: "测试出口", serverName: "exit.test", tokenFile: "/fixture/test.token")
        let first = Route(name: "同名线路", endpointID: endpoint.id, dialPort: "57725")
        let second = Route(name: "同名线路", endpointID: endpoint.id, dialPort: "40512")
        let config = Configuration(endpoints: [endpoint], routes: [first, second], selectedRouteID: first.id)
        _ = try store.save(ConfigRecord(current: config))
        let model = AppModel(store: store)
        defer {
            model.toastTimer?.cancel()
            model.confirmation = nil
        }
        model.page = .routes
        model.snapshot = ServiceSnapshot(state: .absent)
        try body(model, first, second)
    }

    private func confirm(_ model: AppModel) throws {
        let prompt = try #require(model.confirmation)
        model.confirmation = nil
        prompt.perform()
    }

    @Test func decliningDiscardKeepsEditorAndFieldErrors() throws {
        try withRoutes { model, first, second in
            model.editor = .route(first)
            model.dirty = true
            model.formErrors = ["dialPort": "端口冲突"]
            model.selectRoute(second)
            #expect(model.confirmation?.destructive == true)
            model.confirmation = nil
            #expect(model.dirty)
            #expect(model.editor == .route(first))
            #expect(model.formErrors["dialPort"] != nil)
            #expect(model.config.selectedRouteID == first.id)

            model.selectRoute(second)
            try confirm(model)
            #expect(model.editor == nil)
            #expect(!model.dirty)
            #expect(model.formErrors.isEmpty)
            #expect(try model.store.load().current.selectedRouteID == second.id)
        }
    }

    @Test func deletionDoesNotActivateAnAdjacentRouteOrDropItsSharedIdentity() throws {
        try withRoutes { model, first, second in
            let identity = try #require(model.config.selectedEndpoint)
            model.deleteEndpoint(identity)
            #expect(model.confirmation == nil)
            model.deleteRoute(first)
            model.confirmation = nil
            #expect(try model.store.load().current.selectedRouteID == first.id)

            model.deleteRoute(first)
            try confirm(model)
            let after = try model.store.load().current
            #expect(after.selectedRouteID == nil)
            #expect(after.routes == [second])
            #expect(after.endpoints == [identity])
            model.deleteRoute(second)
            try confirm(model)
            #expect(model.config.routes.isEmpty)
            #expect(model.config.endpoints == [identity])
            model.deleteEndpoint(identity)
            try confirm(model)
            #expect(try model.store.load().current.endpoints.isEmpty)
        }
    }

    @Test func transitionsAndUncertainOwnershipBlockRouteChanges() throws {
        try withRoutes { model, first, second in
            let original = model.record
            model.deleteRoute(first)
            model.snapshot = ServiceSnapshot(state: .listening, routeID: first.id)
            try confirm(model)
            #expect(model.record == original)
            model.deleteRoute(first)
            #expect(model.confirmation == nil)

            for state in [ServiceState.loading, .unknown, .starting, .backoff, .stopping] {
                model.snapshot = ServiceSnapshot(state: state)
                #expect(!model.canEdit)
                model.deleteRoute(first)
                model.selectRoute(second)
                #expect(model.confirmation == nil)
                #expect(model.record == original)
            }
            #expect(try model.store.load() == original)
        }
    }
}
