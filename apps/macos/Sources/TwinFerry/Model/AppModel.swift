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

enum SaveSource { case record, editor, wizard, probes }

struct Confirmation: Identifiable {
    let id = UUID()
    var symbol: String
    var title: String
    var detail: String
    var action: String
    var destructive = false
    var cancel = "取消"
    var alternative: String?
    var alternativeFirst = false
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

    var record = ConfigRecord() {
        didSet {
            if oldValue.current.preferences.appearance != record.current.preferences.appearance {
                syncAppearance()
            }
        }
    }
    var snapshot = ServiceSnapshot(state: .loading)
    var phase = OperationPhase.idle
    var page = Page.overview
    var editor: Editor? {
        didSet {
            if let editor, failedRouteID != nil, editor != failedEditor {
                formErrors = [:]
            }
        }
    }
    var settingsTab = SettingsTab.general
    var browsedEndpointID: String?
    var sidebarVisible = true
    var dirty = false {
        didSet {
            if oldValue && !dirty { discardSaveFailure(for: .editor) }
        }
    }
    var formResetID = 0
    var searchRequest = 0
    @ObservationIgnored private var showingSaveError = false
    var issue: String? {
        didSet { showingSaveError = false }
    }
    var rejectedField: RejectedField?
    var failedRouteID: String? { rejectedField?.routeID }
    @ObservationIgnored private(set) var observedListenerID: String?
    var formErrors: [String: String] = [:] {
        didSet {
            if formErrors.isEmpty {
                rejectedField = nil
                if let issue, oldValue.values.contains(issue) { self.issue = nil }
            }
        }
    }
    var confirmation: Confirmation?
    var showProbeOptions = false
    var showWizard = false {
        didSet { if !showWizard { identityReloadRunID = nil } }
    }
    // 重读同一路径的意图只针对用户看到的那一代。查询暂时失联不代表它已经退出。
    private var identityReloadRunID: String?
    var reloadWizardIdentity: Bool {
        get { snapshot.state == .listening && identityReloadRunID != nil && identityReloadRunID == snapshot.runID }
        set { identityReloadRunID = newValue ? snapshot.runID : nil }
    }
    var wizard = WizardDraft() {
        didSet {
            if showWizard && !busy { scheduleDraftSave() }
        }
    }
    private var successMessage: String?
    var showingQuitWait = false
    var toast: String? {
        guard showingQuitWait else { return successMessage }
        return canCancelStart ? "请等待启动完成，或先取消启动。" : "请等待当前操作完成后再退出。"
    }
    var loginNeedsApproval = false
    var notificationsDenied = false
    var loadFailed = false
    private var failedSave: SaveSource?
    var saveFailed: Bool { failedSave != nil }
    var cancellationNeedsSave = false
    var needsReload = false
    var notice: String?
    var retryDate: Date?
    var generation = 0
    var refreshingGeneration: Int?
    var isRefreshing: Bool { refreshingGeneration == generation }
    var recovery: Recovery?

    @ObservationIgnored var operation: Task<Void, Never>?
    @ObservationIgnored var draftSave: Task<Void, Never>?
    @ObservationIgnored var toastTimer: Task<Void, Never>?
    @ObservationIgnored var initialRefresh = true
    var cursor: EventCursor? { activity.cursor }
    @ObservationIgnored var notifiedSupervisor: String?
    @ObservationIgnored var openConsole: () -> Void = {}
    @ObservationIgnored var quitApplication: () -> Void = {}
    @ObservationIgnored var unexpectedExit: (String) -> Void = { _ in }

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
    // 退避或重载时 recovery 可以短暂为空。仅启动已保存配置不会更换独立编辑的基线。
    var pendingReplacesDraft: Bool { record.pending.map { $0.config != record.current } ?? false }
    // 入口及已挂载表单都要遵循同一编辑基线；不能只在进入引导时判断。
    var canEditDraft: Bool { !busy && !pendingReplacesDraft }
    var canNavigate: Bool { !busy && confirmation == nil }
    var canEdit: Bool {
        !busy && !loadFailed && !needsReload && recovery == nil &&
            (snapshot.state == .absent || snapshot.state == .listening)
    }
    var canProbe: Bool { !busy && snapshot.state == .listening && recovery == nil }
    var canCancelStart: Bool { phase == .starting }
    var usesUU: Bool { serviceConfig.selectedRoute?.transport == .uu }
    /// 本次运行的 UU 会话。组件启动中或已退出时，监管者不报告它。只有客户端在重启时，会话仍然保持。
    var uuStatus: UUStatus? { usesUU ? snapshot.transport : nil }
    var routeLabel: String {
        guard let route = serviceConfig.selectedRoute, let endpoint = serviceConfig.selectedEndpoint else { return "未选择线路" }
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
            failedSave = nil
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
        guard !busy, saveCancellationIfNeeded() else { return }
        guardChanges(includingWizard: true) {
            self.generation += 1
            // 即使运行实例相同，磁盘上的检查目标也可能已变；重读期间不能沿用旧回执。
            self.ingest(ServiceSnapshot(state: .loading))
            self.draftSave?.cancel()
            self.showWizard = false
            self.editor = nil
            self.formResetID += 1
            self.load()
            self.refresh()
        }
    }

    @discardableResult
    func persist(_ next: ConfigRecord, from source: SaveSource = .record) -> Bool {
        do {
            var updated = next
            if !showWizard, record.current != next.current, let draft = next.wizard {
                updated.wizard = draft.mergingChanges(from: record.current, to: next.current)
            }
            record = try store.save(updated)
            cancellationNeedsSave = false
            if !showWizard {
                wizard = record.wizard ?? WizardDraft(runtime: record.current.runtime, proxy: record.current.proxy)
            }
            clearSaveFailure()
            return true
        } catch {
            reportSaveFailure(error, from: source)
            return false
        }
    }

    func reportSaveFailure(_ error: Error, from source: SaveSource = .record) {
        failedSave = source
        // 后续 I/O 失败不能证明本机已取得新版本。只有载入或锁内合并后才解除冲突。
        if (error as? ConfigStoreError) == .conflict { needsReload = true }
        issue = needsReload ? ConfigStoreError.conflict.localizedDescription : error.localizedDescription
        showingSaveError = true
    }

    func clearSaveFailure() {
        failedSave = nil
        if showingSaveError { issue = nil }
    }

    // 恢复已保存输入或放弃编辑并不写盘，只能撤掉该编辑的临时故障。
    // 版本冲突、取消标记和候选写回仍需按各自的事务处理。
    func discardSaveFailure(for source: SaveSource) {
        guard !needsReload, failedSave == source else { return }
        clearSaveFailure()
    }

    func guardChanges(includingWizard: Bool = false, _ action: @escaping () -> Void) {
        // 提交期间的草稿由当前操作持有。此时不能承诺关窗会丢弃它，也不能占用重启确认框。
        guard !busy else { return }
        // 启动回执丢失不等于提交失败。候选仍可能在重连时生效，离开表单不能撤销它。
        // 已确认启动失败的编辑、菜单启动时无关的输入仍属于用户草稿。
        let submitted = pendingReplacesDraft && record.pending?.phase == .starting &&
            (recovery == nil || recovery == .writeBack)
        let unsavedEdit = dirty && !submitted
        let resume = {
            if unsavedEdit {
                self.editor = nil
                self.formResetID += 1
            }
            self.dirty = false
            self.formErrors = [:]
            action()
        }
        // 普通导航会先保存引导；重新载入会直接替换内存草稿，必须先确认丢弃。
        guard unsavedEdit || (includingWizard && showWizard && wizard != record.wizard) else { resume(); return }
        confirm(Confirmation(symbol: "pencil", title: "放弃未保存的更改？",
                             detail: "离开后将丢弃本次编辑。", action: "放弃更改",
                             destructive: true, cancel: "继续编辑", perform: resume))
    }

    func navigate(_ destination: Page, onEntry: @escaping () -> Void = {}) {
        guard canNavigate else { return }
        if destination == page && editor == nil && !showWizard { onEntry(); return }
        guardChanges {
            if self.showWizard {
                guard self.persistWizard() else { return }
                self.showWizard = false
            }
            self.editor = nil
            self.page = destination
            onEntry()
        }
    }

    func confirm(_ prompt: Confirmation) {
        guard confirmation == nil else { return }
        openConsole()
        confirmation = prompt
    }

    func notify(_ text: String) {
        toastTimer?.cancel()
        successMessage = text
        toastTimer = Task { [weak self] in
            try? await Task.sleep(for: .milliseconds(1500))
            if !Task.isCancelled { self?.successMessage = nil }
        }
    }

    func showLogs(probeID: String?, caseID: String?) {
        navigate(.logs) {
            self.activity.filterLogs(probeID: probeID, caseID: caseID)
            self.refresh()
        }
    }

    // 后台重拉只经过客户端入口，不能代替选择器中的启动器、desktop.js 及身份预检。
    // 重新接回同一代或重试写盘都不产生新的监听证明。
    func acceptLaunchValidation() {
        guard snapshot.state == .listening, let runID = snapshot.runID, runID != observedListenerID else { return }
        if let pending = record.pending, pending.phase == .cancelling,
           snapshot.requestID == pending.requestID { return }
        observedListenerID = runID
        recheckFiles(using: config.runtime)
        if let rejectedField, rejectedField.requiresListener, rejectedField.matches(config) {
            formErrors = [:]
        }
    }

    private var fileReview: (runtime: RuntimeConfig, id: UUID)?

    func recheckFiles(using runtime: RuntimeConfig) {
        fileReview = (runtime, UUID())
    }

    func fileReviewID(for runtime: RuntimeConfig) -> UUID? {
        fileReview?.runtime == runtime ? fileReview?.id : nil
    }

    // 切换预检失败时仍在运行原线路。错误归属于候选，不能把用户引向原线路的有效凭据。
    private var failedEditor: Editor? {
        guard let route = config.routes.first(where: { $0.id == (failedRouteID ?? config.selectedRouteID) }) else {
            return nil
        }
        switch rejectedField?.owner {
        case .endpoint:
            return config.endpoints.first(where: { $0.id == route.endpointID }).map(Editor.endpoint)
        case .route:
            return .route(route)
        default: return nil
        }
    }

    private var failedSettingsTab: SettingsTab {
        if case .settings(let tab) = rejectedField?.owner { return tab }
        return .advanced
    }

    var showingFailedForm: Bool {
        if let failedEditor { return page == .routes && editor == failedEditor }
        return page == .settings && settingsTab == failedSettingsTab
    }

    var offersConfigurationRepair: Bool {
        guard !showWizard, editor == nil, !dirty else { return false }
        return page == .overview || (!formErrors.isEmpty && !showingFailedForm)
    }

    func repairConfiguration() {
        if let failedEditor {
            page = .routes
            editor = failedEditor
            switch failedEditor {
            case .route(let route): browsedEndpointID = route.endpointID
            case .endpoint(let endpoint): browsedEndpointID = endpoint.id
            }
        } else {
            page = .settings
            settingsTab = failedSettingsTab
        }
    }

    func repairIdentity() {
        if let endpoint = config.selectedEndpoint {
            browsedEndpointID = endpoint.id
            page = .routes
            editor = .endpoint(endpoint)
        }
    }

    func repairRoute() {
        if let route = config.selectedRoute {
            browsedEndpointID = route.endpointID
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
