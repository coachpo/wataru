import Foundation
import Observation

enum Page: String, CaseIterable {
    case overview = "概览", routes = "线路", connections = "连接"
    case diagnostics = "诊断", logs = "日志", settings = "设置"

    var symbol: String {
        switch self {
        case .overview: "speedometer"
        case .routes: "arrow.triangle.branch"
        case .connections: "arrow.left.arrow.right"
        case .diagnostics: "waveform.path.ecg"
        case .logs: "doc.text"
        case .settings: "gearshape"
        }
    }
}

enum Editor: Equatable {
    case route(Route)
    case endpoint(Endpoint)
}

enum SettingsTab: CaseIterable, Hashable { case general, proxy, advanced }

enum OperationPhase { case idle, validating, starting, cancelling, stopping }

struct Confirmation: Identifiable {
    let id = UUID()
    var symbol: String
    var title: String
    var detail: String
    var action: String
    var destructive = false
    var cancel = "取消"
    var alternative: String?
    var alternativeDestructive = false
    var alternativeAction: (() -> Void)?
    var perform: () -> Void
}

/// 窗口、引导和菜单共用一个实例。配置版本和进程归属分别核对，不以界面状态代替控制回执。
@MainActor @Observable
final class AppModel {
    let store: ConfigStore
    let control: any DesktopControlling
    let uu: UUAccount
    let probe = ProbeController()
    let activity = ActivityStore()

    var record = ConfigRecord()
    var snapshot = ServiceSnapshot(state: .loading)
    var phase = OperationPhase.idle
    var page = Page.overview
    var editor: Editor?
    var settingsTab = SettingsTab.general
    var browsedEndpointID: String?
    var sidebarVisible = true
    var dirty = false
    var formResetID = 0
    var searchRequest = 0
    var issue: String?
    var formErrors: [String: String] = [:]
    var confirmation: Confirmation?
    var showProbeOptions = false
    var showWizard = false
    var wizard = WizardDraft() {
        didSet {
            if showWizard && !busy { scheduleDraftSave() }
        }
    }
    var toast: String?
    var loginNeedsApproval = false
    var notificationsDenied = false
    var loadFailed = false
    var saveFailed = false
    var needsReload = false
    var notice: String?
    var retryDate: Date?
    var isRefreshing = false
    var recovery: Recovery?

    @ObservationIgnored var operation: Task<Void, Never>?
    @ObservationIgnored var draftSave: Task<Void, Never>?
    @ObservationIgnored var toastTimer: Task<Void, Never>?
    @ObservationIgnored var generation = 0
    @ObservationIgnored var initialRefresh = true
    @ObservationIgnored var cursor: EventCursor?
    @ObservationIgnored var notifiedSupervisor: String?
    @ObservationIgnored var openConsole: () -> Void = {}
    @ObservationIgnored var quitApplication: () -> Void = {}
    @ObservationIgnored var unexpectedExit: () -> Void = {}

    init(store: ConfigStore, control: (any DesktopControlling)? = nil) {
        self.store = store
        let control = control ?? NodeControl(store: store)
        self.control = control
        uu = UUAccount(control: control)
        load()
    }

    var config: Configuration {
        if let pending = record.pending, pending.configRevision == snapshot.configRevision {
            return pending.config
        }
        return record.current
    }

    var stateDir: URL { store.stateDirectory }
    var busy: Bool { phase != .idle }
    var canEdit: Bool {
        !busy && !loadFailed && !needsReload && recovery == nil &&
            (snapshot.state == .absent || snapshot.state == .listening)
    }
    var canProbe: Bool { !busy && snapshot.state == .listening && recovery == nil }
    var canCancelStart: Bool { phase == .starting }
    var usesUU: Bool { config.selectedRoute?.transport == .uu }
    /// 本次运行的 UU 会话。组件启动中或已退出时，监管者不报告它。只有客户端在重启时，会话仍然保持。
    var uuStatus: UUStatus? { usesUU ? snapshot.transport : nil }
    var routeLabel: String {
        guard let route = config.selectedRoute, let endpoint = config.selectedEndpoint else { return "未选择线路" }
        return "\(endpoint.name) · \(route.name)"
    }

    func load() {
        do {
            record = try store.load()
            if record.version == nil {
                record.current.runtime = RuntimeConfig.suggested
            }
            wizard = record.wizard ?? WizardDraft(runtime: record.current.runtime, proxy: record.current.proxy)
            loadFailed = false
            needsReload = false
            issue = nil
            showWizard = record.current.routes.isEmpty && record.wizard == nil && record.version == nil
            if record.wizard != nil && record.current.routes.isEmpty { showWizard = true }
        } catch {
            loadFailed = true
            snapshot = ServiceSnapshot(state: .unknown)
            issue = "无法载入本机配置。\(error.localizedDescription)"
        }
    }

    func reload() {
        guard !busy else { return }
        guardChanges {
            self.generation += 1
            self.editor = nil
            self.formResetID += 1
            self.load()
            self.refresh()
        }
    }

    @discardableResult
    func persist(_ next: ConfigRecord) -> Bool {
        do {
            var updated = next
            if !showWizard, record.current != next.current, let draft = next.wizard {
                updated.wizard = draft.mergingChanges(from: record.current, to: next.current)
            }
            record = try store.save(updated)
            if !showWizard {
                wizard = record.wizard ?? WizardDraft(runtime: record.current.runtime, proxy: record.current.proxy)
            }
            saveFailed = false
            return true
        } catch {
            saveFailed = true
            needsReload = (error as? ConfigStoreError) == .conflict
            issue = error.localizedDescription
            return false
        }
    }

    func guardChanges(_ action: @escaping () -> Void) {
        let resume = {
            if self.dirty {
                self.editor = nil
                self.formResetID += 1
            }
            self.dirty = false
            self.formErrors = [:]
            action()
        }
        guard dirty else { resume(); return }
        confirm(Confirmation(symbol: "pencil", title: "放弃未保存的更改？",
                             detail: "离开后将丢弃本次编辑。", action: "放弃更改",
                             destructive: true, cancel: "继续编辑", perform: resume))
    }

    func navigate(_ destination: Page) {
        guard !busy, confirmation == nil else { return }
        if destination == page && editor == nil && !showWizard { return }
        guardChanges {
            if self.showWizard {
                guard self.persistWizard() else { return }
                self.showWizard = false
            }
            self.editor = nil
            self.page = destination
        }
    }

    func confirm(_ prompt: Confirmation) {
        guard confirmation == nil else { return }
        openConsole()
        confirmation = prompt
    }

    func notify(_ text: String) {
        toastTimer?.cancel()
        toast = text
        toastTimer = Task { [weak self] in
            try? await Task.sleep(for: .milliseconds(1500))
            if !Task.isCancelled { self?.toast = nil }
        }
    }

    func showLogs(probeID: String?, caseID: String?) {
        activity.filterLogs(probeID: probeID, caseID: caseID)
        navigate(.logs)
        refresh()
    }

    func repairIdentity() {
        if let endpoint = config.selectedEndpoint {
            page = .routes
            editor = .endpoint(endpoint)
        }
    }

    func repairRoute() {
        if let route = config.selectedRoute {
            page = .routes
            editor = .route(route)
        }
    }

    func repairProxy() {
        page = .settings
        settingsTab = .proxy
    }
}

extension RuntimeConfig {
    static var suggested: RuntimeConfig {
        let fs = FileManager.default
        let paths = (ProcessInfo.processInfo.environment["PATH"] ?? "").split(separator: ":").map(String.init)
        let node = (paths + ["/opt/homebrew/bin", "/usr/local/bin", "/usr/bin"])
            .filter { $0.hasPrefix("/") }
            .map { URL(fileURLWithPath: $0).appendingPathComponent("node").path }
            .first { fs.isExecutableFile(atPath: $0) }
        // 从构建产物逐级定位同一份项目，不执行 shell 配置或扫描个人目录。
        var dir = Bundle.main.bundleURL.deletingLastPathComponent()
        while dir.path != "/" {
            if fs.fileExists(atPath: dir.appendingPathComponent("desktop.js").path) {
                return RuntimeConfig(nodePath: node ?? "", projectPath: dir.path)
            }
            dir.deleteLastPathComponent()
        }
        return RuntimeConfig(nodePath: node ?? "")
    }
}
