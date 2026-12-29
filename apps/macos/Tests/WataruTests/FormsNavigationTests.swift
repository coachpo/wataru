import Foundation
import SwiftUI
import Testing
@testable import Wataru

@MainActor
struct FormsNavigationTests {
    @Test(arguments: [false, true])
    func applyingExternalPreferencesUpdatesThisApplicationImmediately(cancelling: Bool) throws {
        _ = NSApplication.shared
        let previous = NSApp.appearance
        defer { NSApp.appearance = previous }
        try withRoutes { model, _, _ in
            var value = model.config.preferences
            value.appearance = .light
            model.updatePreferences(value)
            try #require(NSApp.appearance?.name == .aqua)
            if cancelling {
                var next = model.record
                next.pending = PendingChange(phase: .starting, config: next.current)
                try #require(model.persist(next))
            }
            var disk = try model.store.load()
            disk.current.preferences.appearance = .dark
            disk.pending?.config.preferences.appearance = .dark
            _ = try model.store.save(disk)
            if cancelling {
                model.cancellationNeedsSave = true
                try #require(model.saveCancellationIfNeeded())
                #expect(model.record.pending?.phase == .cancelling)
            } else {
                try #require(!model.persist(model.record))
                #expect(model.needsReload && NSApp.appearance?.name == .aqua)
                model.load()
            }
            #expect(model.config.preferences.appearance == .dark)
            #expect(NSApp.appearance?.name == .darkAqua)
            disk = try model.store.load()
            disk.current.preferences.appearance = .system
            disk.pending?.config.preferences.appearance = .system
            _ = try model.store.save(disk)
            model.load()
            #expect(NSApp.appearance == nil)
        }
    }

    @Test(arguments: [false, true])
    func checkGuidanceUsesActualServiceStateRatherThanButtonAvailability(fixed: Bool) throws {
        try withRoutes { model, _, _ in
            if fixed { model.record.current.proxy.fixedTarget = "[::1]:8080" }
            model.record.current.probes.connect.url = "https://target.test/"
            model.snapshot = ServiceSnapshot(state: .absent)
            #expect(model.newCheckHint.contains("启动"))
            model.phase = .validating
            #expect(model.newCheckHint.contains("校验"))
            model.snapshot = ServiceSnapshot(state: .listening, boundAddress: "::1", boundPort: 49170)
            #expect(model.newCheckHint.contains("校验"))
            #expect(model.entryAddress == "[::1]:49170" && model.address == nil)
            let kind: CopyKind = fixed ? .address : .http
            #expect(model.entryValue(kind) == (fixed ? "[::1]:49170" : "http://[::1]:49170"))
            #expect(model.copyValue(kind) == nil)
            model.phase = .stopping
            #expect(model.entryAddress == nil && model.copyValue(kind) == nil)
            model.phase = .idle
            model.recovery = .writeBack
            #expect(!model.canProbe && model.newCheckHint.contains("变更"))
            model.recovery = nil
            #expect(model.canProbe && !model.newCheckHint.contains("启动"))
            for state in [ServiceState.unknown, .loading, .backoff, .starting, .stopping] {
                model.snapshot = ServiceSnapshot(state: state)
                #expect(!model.canProbe && model.newCheckHint == model.serviceTitle)
            }
        }
    }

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

    @Test func switchingToProxyRemovesTheMountedTargetField() throws {
        try withRoutes { model, _, _ in
            _ = NSApplication.shared
            @Bindable var form = model
            model.wizard.proxy.fixedTarget = "127.0.0.1:8080"
            let view = NSHostingView(rootView: EntryModeFields(proxy: $form.wizard.proxy, errors: [:])
                .environment(model))
            let window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 640, height: 240),
                                  styleMask: .borderless, backing: .buffered, defer: false)
            window.contentView = view
            defer { window.contentView = nil }
            view.layoutSubtreeIfNeeded()
            let fixedHeight = view.fittingSize.height
            model.wizard.proxy.fixedTarget = nil
            view.layoutSubtreeIfNeeded()
            #expect(view.fittingSize.height < fixedHeight)
            #expect(!model.wizard.proxy.isFixed)
            model.wizard.proxy.fixedTarget = "localhost:443"
            view.layoutSubtreeIfNeeded()
            #expect(view.fittingSize.height == fixedHeight)
        }
    }

    @Test(arguments: [SettingsTab.proxy, .advanced])
    func mountedSettingsFollowReconciledListener(tab: SettingsTab) throws {
        try withRoutes { model, first, _ in
            _ = NSApplication.shared
            var candidate = model.config
            candidate.proxy.listenHost = "::1"
            candidate.limits.connectSeconds = "45"
            let change = PendingChange(phase: .starting, config: candidate)
            var pending = model.record
            pending.pending = change
            try #require(model.persist(pending))
            model.page = .settings
            model.settingsTab = tab
            model.snapshot = ServiceSnapshot(state: .loading)
            let view = NSHostingView(rootView: ConsoleRoot().environment(model))
            let window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 960, height: 640),
                                  styleMask: .borderless, backing: .buffered, defer: false)
            window.contentView = view
            defer { window.contentView = nil }
            @MainActor func values(_ element: NSView) -> [String] {
                if let field = element as? NSTextField, field.isEditable { return [field.stringValue] }
                return element.subviews.flatMap { values($0) }
            }
            view.layoutSubtreeIfNeeded()
            let before = tab == .proxy ? "127.0.0.1" : "15"
            let after = tab == .proxy ? "::1" : "45"
            try #require(values(view).contains(before))
            model.ingest(ServiceSnapshot(state: .listening, supervisorID: "owner", runID: "new",
                                         requestID: change.requestID, routeID: first.id,
                                         configRevision: change.configRevision, boundAddress: "::1", boundPort: 57724))
            view.layoutSubtreeIfNeeded()
            #expect(try model.store.load().current == candidate)
            #expect(values(view).contains(after))
            #expect(!values(view).contains(before))
            #expect(!model.dirty)
        }
    }

    @Test(arguments: [SettingsTab.proxy, .advanced], [true, false])
    func pendingRecoveryDoesNotAcceptEditsItWillReplace(tab: SettingsTab, restored: Bool) throws {
        try withRoutes { model, first, _ in
            _ = NSApplication.shared
            var candidate = model.config
            candidate.proxy.listenPort = "51562"
            candidate.limits.connectSeconds = "45"
            let change = PendingChange(phase: .starting, config: candidate)
            var pending = model.record
            pending.pending = change
            try #require(model.persist(pending))
            model.ingest(ServiceSnapshot(state: .backoff, restartCount: 1, supervisorID: "owner", runID: "exited",
                                         requestID: change.requestID, routeID: first.id, configRevision: change.configRevision))
            model.page = .settings
            model.settingsTab = tab
            let view = NSHostingView(rootView: ConsoleRoot().environment(model))
            let window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 960, height: 640),
                                  styleMask: .borderless, backing: .buffered, defer: false)
            window.contentView = view
            defer { window.contentView = nil }
            @MainActor func inputs(_ element: NSView) -> [NSTextField] {
                if let field = element as? NSTextField, field.isEditable { return [field] }
                return element.subviews.flatMap { inputs($0) }
            }
            view.layoutSubtreeIfNeeded()
            #expect(!inputs(view).contains { $0.isEnabled })
            let original = model.record.current
            if restored {
                model.ingest(ServiceSnapshot(state: .listening, supervisorID: "owner", runID: "new",
                                             requestID: change.requestID, routeID: first.id,
                                             configRevision: change.configRevision, boundAddress: "127.0.0.1", boundPort: 51562))
            } else {
                model.ingest(ServiceSnapshot(state: .absent))
                model.abandonChange()
            }
            view.layoutSubtreeIfNeeded()
            let expected = restored ? candidate : original
            let value = tab == .proxy ? expected.proxy.listenPort : expected.limits.connectSeconds
            #expect(inputs(view).contains { $0.isEnabled && $0.stringValue == value })
            #expect(try model.store.load().current == expected)
        }
    }

    @Test func decliningDiscardKeepsEditorAndFieldErrors() throws {
        try withRoutes { model, first, second in
            model.editor = .route(first)
            model.dirty = true
            model.formErrors = ["dialPort": "端口冲突"]
            model.choose(.route(id: second.id))
            #expect(model.confirmation?.destructive == true)
            model.confirmation = nil
            #expect(model.dirty)
            #expect(model.editor == .route(first))
            #expect(model.formErrors["dialPort"] != nil)
            #expect(model.config.selectedRouteID == first.id)

            model.choose(.route(id: second.id))
            try confirm(model)
            #expect(model.editor == nil)
            #expect(!model.dirty)
            #expect(model.formErrors.isEmpty)
            #expect(try model.store.load().current.selectedRouteID == second.id)
        }
    }

    @Test func stoppedSelectionCannotSaveAConflictingRouteOrDiscardDraft() throws {
        try withRoutes { model, first, second in
            var config = model.config
            config.proxy.listenPort = second.dialPort
            model.apply(config)
            let before = try model.store.load()
            model.choose(.route(id: second.id))
            #expect(model.config.selectedRouteID == first.id)
            #expect(try model.store.load() == before)
            #expect(model.issue?.contains("冲突") == true)
            model.editor = .endpoint(config.endpoints[0])
            model.choose(.route(id: second.id))
            #expect(model.offersConfigurationRepair && model.failedRouteID == second.id)
            model.repairConfiguration()
            #expect(model.editor == .route(second))
            model.dirty = true
            model.editor = .route(first)
            model.choose(.route(id: second.id))
            #expect(model.confirmation == nil)
            #expect(model.dirty && model.editor == .route(first))
        }
    }

    @Test func leavingTheFailedFieldRetiresOnlyItsOwnBanner() throws {
        try withRoutes { model, _, _ in
            model.showError(DesktopError(code: "ERR_SELF", message: "端口冲突", field: "dialPort"))
            model.formErrors = [:]
            #expect(model.issue == nil)
            model.showError(DesktopError(code: "ERR_SELF", message: "端口冲突", field: "dialPort"))
            model.issue = "后台服务意外退出"
            model.formErrors = [:]
            #expect(model.issue == "后台服务意外退出")
        }
    }

    @Test func repairActionDisappearsWhenItsDestinationIsVisible() throws {
        try withRoutes { model, _, _ in
            for (field, tab) in [("listenPort", SettingsTab.proxy), ("listenHost", .proxy),
                                 ("fixedTarget", .advanced), ("corePath", .advanced)] {
                model.navigate(.overview)
                model.showError(DesktopError(code: "ERR_CONFIG", message: "输入错误", field: field))
                #expect(model.offersConfigurationRepair)
                model.repairConfiguration()
                #expect(model.page == .settings && model.settingsTab == tab)
                #expect(!model.offersConfigurationRepair)
                #expect(model.formErrors[field] == "输入错误")
            }
        }
    }

    @Test func deferredWizardRemainsReachableWhenSelectedRouteIsDeleted() throws {
        try withRoutes { model, first, second in
            var next = model.record
            next.wizard = WizardDraft(step: 2, endpoint: Endpoint(name: "稍后配置"))
            try #require(model.persist(next))
            model.choose(.route(id: first.id))
            model.deleteRoute(first)
            try confirm(model)
            try #require(model.config.outbound == nil && model.config.routes == [second])
            model.navigate(.overview)
            _ = NSApplication.shared
            let view = NSHostingView(rootView: CheckSummary().environment(model).environment(\.accessibilityEnabled, true))
            let window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 960, height: 640),
                                  styleMask: .borderless, backing: .buffered, defer: false)
            window.contentView = view
            defer { window.contentView = nil }
            view.layoutSubtreeIfNeeded()
            @MainActor func findContinue(_ node: AnyObject) -> AnyObject? {
                if node.accessibilityRole?() == .button,
                   (node.accessibilityLabel?() ?? node.accessibilityTitle?() ?? "").hasPrefix("继续配置") {
                    return node
                }
                for child in node.accessibilityChildren?() ?? [] {
                    if let button = findContinue(child as AnyObject) { return button }
                }
                return nil
            }
            let button = try #require(findContinue(view))
            #expect(button.accessibilityPerformPress?() == true)
            #expect(model.showWizard && model.wizard.endpoint.name == "稍后配置")
            #expect(model.config.selectedRouteID == nil)
        }
    }

    @Test(arguments: [true, false])
    func deletionPreservesSharedIdentityAndRespectsTheLineSelection(locked: Bool) throws {
        try withRoutes { model, first, second in
            if locked { model.choose(.route(id: first.id)) }
            let identity = try #require(model.config.selectedEndpoint)
            model.deleteEndpoint(identity)
            #expect(model.confirmation?.detail.contains("2 条线路") == true)
            model.confirmation = nil
            #expect(try model.store.load().current.routes == [first, second])
            model.deleteRoute(first)
            model.confirmation = nil
            #expect(try model.store.load().current.selectedRouteID == first.id)

            model.deleteRoute(first)
            try confirm(model)
            let after = try model.store.load().current
            #expect(after.selectedRouteID == (locked ? nil : second.id))
            #expect(after.outbound == (locked ? nil : Outbound.automatic(endpointID: identity.id)))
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
            // 明确选定的线路是默认业务唯一的去向，运行期间不能删除。
            model.choose(.route(id: first.id))
            let original = model.record
            model.deleteRoute(first)
            model.snapshot = ServiceSnapshot(state: .listening, routeID: first.id)
            try confirm(model)
            #expect(model.record == original)
            model.deleteRoute(first)
            #expect(model.confirmation == nil && model.issue?.contains("默认出口") == true)

            for state in [ServiceState.loading, .unknown, .starting, .backoff, .stopping] {
                model.snapshot = ServiceSnapshot(state: state)
                #expect(!model.canEdit)
                model.deleteRoute(first)
                model.choose(.route(id: second.id))
                #expect(model.confirmation == nil)
                #expect(model.record == original)
            }
            #expect(try model.store.load() == original)
        }
    }
}
