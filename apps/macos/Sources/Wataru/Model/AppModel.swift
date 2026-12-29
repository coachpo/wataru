import Foundation
import Observation

enum Page: String, CaseIterable {
    case overview = "概览", routes = "出口与线路", policy = "分流规则", connections = "连接"
    case diagnostics = "诊断", logs = "日志", sharing = "提供网络出口", settings = "设置"

    var symbol: String {
        switch self {
        case .overview: "speedometer"
        case .routes: "arrow.triangle.branch"
        case .policy: "slider.horizontal.3"
        case .connections: "arrow.left.arrow.right"
        case .diagnostics: "waveform.path.ecg"
        case .logs: "doc.text"
        case .sharing: "dot.radiowaves.left.and.right"
        case .settings: "gearshape"
        }
    }
}

enum Editor: Equatable {
    case route(Route)
    case endpoint(Endpoint)
}

enum SettingsTab: String, CaseIterable, Hashable {
    case general = "通用", proxy = "本地代理", capture = "系统接管", dns = "DNS", routing = "线路偏好"
    case advanced = "高级", backup = "备份与恢复", about = "关于"
}

enum OperationPhase {
    case idle, validating, starting, cancelling, stopping
    /// 运行中的入口正在改用另一份配置，监听和已有连接保持不变。
    case switching
}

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

/// 一个入口的窗口、引导和菜单共用一个实例。配置版本和进程归属分别核对。
@MainActor @Observable
final class AppModel {
    @ObservationIgnored weak var entries: EntryCollection?
    var captureModes: [CaptureMode] { store.isAdditional ? [.manual] : CaptureMode.allCases }
    let store: ConfigStore
    let control: any DesktopControlling
    let uu: UUAccount
    let capture: CaptureController
    // 确认仅适用于本次打开的入口和具体拨号点，不随备份、复制入口或工作区恢复而转移。
    var confirmedDirectTCP: Set<TCPDialPoint> = []
    let probe = ProbeController()
    let periodicProbe: PeriodicProbe
    let activity = ActivityStore()

    var record = ConfigRecord() {
        didSet {
            if (oldValue.periodicProbeSeconds == nil) != (record.periodicProbeSeconds == nil) ||
                oldValue.current.proxy.fixedTarget != record.current.proxy.fixedTarget ||
                oldValue.current.probes.connect != record.current.probes.connect {
                periodicProbe.reset()
            }
            if !confirmedDirectTCP.isEmpty,
               oldValue.current.routes != record.current.routes || oldValue.current.endpoints != record.current.endpoints {
                let current = record.current
                confirmedDirectTCP.formIntersection(current.routes.compactMap { TCPDialPoint($0, in: current) })
            }
            if oldValue.current.preferences.appearance != record.current.preferences.appearance {
                syncAppearance()
            }
        }
    }
    var snapshot = ServiceSnapshot(state: .loading)
    var phase = OperationPhase.idle
    var page = Page.overview
    var policySeed: PolicyRule?
    var editingPolicyRule = false
    var editor: Editor? {
        didSet {
            if let editor, failedRouteID != nil, editor != failedEditor {
                formErrors = [:]
            }
        }
    }
    var settingsTab = SettingsTab.general
    var captureDraftMode: CaptureMode?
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
        didSet {
            showingSaveError = false
            if issue == nil { failedOutbound = nil }
        }
    }
    /// 没有换成的去向。原来的仍在使用，原因见 `issue`。
    var failedOutbound: Outbound?
    /// 正在换到的去向，入口确认之前原来的仍在使用。
    var switchTarget: Outbound?
    /// 切换途中又选的去向，只保留最后一次。
    @ObservationIgnored var queuedOutbound: Outbound?
    // 取消操作的回执独立于保存故障和其他界面提示，直到这笔请求完成核对。
    var cancellationIssue: String?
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
    var monitoringInBackground = false
    var toast: String? {
        guard showingQuitWait else { return successMessage }
        return canCancelStart ? "请等待启动完成，或先取消启动。" : "请等待当前操作完成后再退出。"
    }
    var loginNeedsApproval = false
    var notificationsDenied = false
    var loadFailed = false
    var recoveryLease: CaptureLease?
    var recoveringNetworkOnly = false
    var accessPhase: AccessPhase?
    @ObservationIgnored var selectedComponent: RouteHealth?
    var routeChecks: [String: RouteCheck] = [:]
    private var failedSave: SaveSource?
    var saveFailed: Bool { failedSave != nil }
    var cancellationNeedsSave = false
    var needsReload = false
    var notice: String?
    var retryDate: Date?
    var networkID = NetworkCategory.other.newID()
    @ObservationIgnored var pendingNetworkID: String?
    @ObservationIgnored var networkUpdate: Task<Void, Never>?
    var generation = 0
    var refreshingGeneration: Int?
    var isRefreshing: Bool { refreshingGeneration == generation }
    var recovery: Recovery?

    @ObservationIgnored var operation: Task<Void, Never>?
    @ObservationIgnored var reservation: Participant?
    @ObservationIgnored var draftSave: Task<Void, Never>?
    @ObservationIgnored var toastTimer: Task<Void, Never>?
    @ObservationIgnored var initialRefresh = true
    // 等待其余入口时只绑定已保存的配置；采样换代不是用户撤销启动的意图。
    @ObservationIgnored var pendingAutoStartVersion: String?
    var cursor: EventCursor? { activity.cursor }
    @ObservationIgnored var notifiedSupervisor: String?
    @ObservationIgnored var openConsole: () -> Void = {}
    @ObservationIgnored var quitApplication: () -> Void = {}
    @ObservationIgnored var unexpectedExit: (String) -> Void = { _ in }

    init(store: ConfigStore, control: (any DesktopControlling)? = nil, capture: CaptureController? = nil,
         periodicProbe: PeriodicProbe = PeriodicProbe()) {
        self.store = store
        self.periodicProbe = periodicProbe
        self.capture = capture ?? CaptureController(directory: store.directory)
        let control = control ?? CoreControl(store: store)
        self.control = control
        uu = UUAccount(control: control)
        self.capture.validateUpstreams = { [weak self] lease, bridge in
            guard let self else { throw CaptureFailure.conflict }
            // 接管期间常规采样暂停，界面快照不能证明监管者仍在使用同一代监听和桥。
            let actual = try await self.readSnapshot()
            try Task.checkCancellation()
            guard self.hasKnownUpstreams, let owner = self.snapshot.instance,
                  owner.state == .listening, lease.belongs(to: owner), lease.runID == owner.runID,
                  actual.instance == owner, actual.bridge == bridge, self.snapshot.bridge == bridge,
                  actual.boundAddress == self.snapshot.boundAddress, actual.boundPort == self.snapshot.boundPort,
                  lease.profile == self.config.capture else { throw CaptureFailure.conflict }
            try self.captureReview(for: self.config, routes: self.runningRoutes).validate()
        }
        load()
    }

    var config: Configuration {
        if let pending = record.pending, pending.configRevision == snapshot.configRevision {
            return pending.config
        }
        return record.current
    }

    var stateDir: URL { store.stateDirectory }
    var busy: Bool { phase != .idle || capture.busy || recoveringNetworkOnly || accessPhase != nil }
    // 退避或重载时 recovery 可以短暂为空。仅启动已保存配置不会更换独立编辑的基线。
    var pendingReplacesDraft: Bool { record.pending.map { $0.config != record.current } ?? false }
    // 入口及已挂载表单都要遵循同一编辑基线；不能只在进入引导时判断。
    var canEditDraft: Bool { !busy && !pendingReplacesDraft }
    var canNavigate: Bool { !busy && !editingPolicyRule && confirmation == nil }
    var canEdit: Bool {
        !busy && !loadFailed && !needsReload && recovery == nil &&
            (snapshot.state == .absent || snapshot.state == .listening)
    }
    var canProbe: Bool { !busy && snapshot.state == .listening && recovery == nil }
    var canCancelStart: Bool { phase == .starting && !capture.busy }
    var usesUU: Bool { serviceConfig.remoteRoute?.transport == .uu }
    /// 本次运行的 UU 会话。组件启动中或已退出时，监管者不报告它。只有客户端在重启时，会话仍然保持。
    var uuStatus: UUStatus? { usesUU ? snapshot.transport : nil }
    var routeLabel: String { serviceConfig.outbound.map(serviceConfig.title) ?? "尚未选择出口" }

    func load() {
        recoveryLease = nil
        let previous = record.pending
        do {
            record = try store.load()
            wizard = record.wizard ?? WizardDraft(configuration: record.current)
            loadFailed = false
            failedSave = nil
            needsReload = false
            // 重载只解决配置冲突，不能证明这次取消的组件已经退出。
            issue = cancellationIssue
            if record.pending?.phase != .cancelling || record.pending?.requestID != previous?.requestID ||
                record.pending?.configRevision != previous?.configRevision {
                cancellationIssue = nil
            }
            // 首次使用从引导开始。选过本机直连后，未完成的出口配置由用户自己继续。
            showWizard = record.current.routes.isEmpty && !record.current.usesLocal &&
                (record.wizard != nil || record.version == nil)
        } catch {
            loadFailed = true
            snapshot = ServiceSnapshot(state: .unknown)
            issue = "无法载入本机配置。\(error.localizedDescription)"
            readRecoveryLease()
        }
    }

    func reload() {
        guard !busy, saveCancellationIfNeeded() else { return }
        guardChanges(includingWizard: true) {
            self.pendingAutoStartVersion = nil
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
            if record.current.proxy.isFixed != next.current.proxy.isFixed ||
                !record.current.probeAddress.utf8.elementsEqual(next.current.probeAddress.utf8) {
                updated.periodicProbeSeconds = nil
            }
            if !showWizard, record.current != next.current, let draft = next.wizard {
                updated.wizard = draft.mergingChanges(from: record.current, to: next.current)
            }
            record = try store.save(updated)
            cancellationNeedsSave = false
            if !showWizard {
                wizard = record.wizard ?? WizardDraft(configuration: record.current)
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
        if (error as? ConfigStoreError) == .conflict {
            needsReload = true
            periodicProbe.reset()
        }
        // 取消记录未写回与组件清理未确认是两个结果。保留后者，反馈区另行提示保存失败。
        if source == .record, let cancellationIssue {
            issue = cancellationIssue
            return
        }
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
        let submitted = pendingReplacesDraft && [.starting, .applying].contains(record.pending?.phase) &&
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

    // 后台重拉只经过客户端入口，不能代替控制适配器及身份预检。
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
        guard let route = config.routes.first(where: { $0.id == (failedRouteID ?? config.remoteRoute?.id) }) else {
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
        if case .policy = rejectedField?.owner { return page == .policy }
        if case .routes = rejectedField?.owner { return page == .routes && editor == nil }
        if let failedEditor { return page == .routes && editor == failedEditor }
        return page == .settings && settingsTab == failedSettingsTab
    }

    var offersConfigurationRepair: Bool {
        guard !showWizard, editor == nil, !dirty else { return false }
        return page == .overview || (!formErrors.isEmpty && !showingFailedForm)
    }

    func repairConfiguration() {
        if case .policy = rejectedField?.owner {
            page = .policy
        } else if case .routes = rejectedField?.owner {
            page = .routes
        } else if let failedEditor {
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
        settingsTab = config.proxy.isFixed ? .advanced : .proxy
    }
}
