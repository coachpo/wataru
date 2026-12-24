import Foundation
import Observation

/// UU 登录与设备列表。所有 UU 线路共用一份登录；引导、线路编辑和诊断看到的是同一个状态。
@MainActor @Observable
final class UUAccount {
    enum Login: Equatable {
        case idle, preparing
        case code(UULoginCode)
        case scanned, confirmed
        case failed(String)
    }

    private(set) var identity = UUStatus.Identity.unknown
    private(set) var devices: [UUDevice] = []
    private(set) var loadedAt: Date?
    private var loads = 0
    private(set) var login = Login.idle
    /// 最近一次读取状态或设备失败的说明。
    private(set) var failure: String?

    @ObservationIgnored private let control: any DesktopControlling
    @ObservationIgnored private var reading: Task<Void, Never>?
    @ObservationIgnored private var attempt: Task<Void, Never>?
    @ObservationIgnored private var attemptID: UUID?
    /// 当前的二维码。手机上退出确认后，同一张仍可重新扫描。
    @ObservationIgnored private var code: UULoginCode?
    @ObservationIgnored private var followed: UUStatus.Identity?
    /// 登录和退出各算一次。读取期间账号变了，读到的就是上一个账号的内容。
    @ObservationIgnored private var changes = 0

    init(control: any DesktopControlling) {
        self.control = control
    }

    var isLoading: Bool { loads > 0 }

    var isSigningIn: Bool {
        switch login {
        case .idle, .failed: false
        default: true
        }
    }

    private func send<T: Decodable & Sendable>(
        _ command: UUCommand.Name, using runtime: RuntimeConfig, progress: ProgressHandler? = nil
    ) async throws -> T {
        do {
            return try await control.call(ControlRequest(action: .uu, uu: UUCommand(command: command)),
                                          using: runtime, progress: progress)
        } catch let error as DesktopError where error.code == "ERR_CONTROL" {
            // 安装不完整的控制组件可能不认识这项操作。
            throw DesktopError(code: "ERR_PROJECT", message: "内置 UU 与控制组件不配套，请重新安装 TwinFerry。",
                               field: "projectPath")
        }
    }

    private func forgetDevices() {
        devices = []
        loadedAt = nil
    }

    private func dismissFailedLogin() {
        if case .failed = login { login = .idle }
    }

    /// 读取登录状态，已登录时刷新设备。不会触发扫码。离开页面会取消读取，但组件要稍后才退出；
    /// 这时重新进入，要等它结束再读一次，不能什么都不做。
    func load(using runtime: RuntimeConfig) async {
        guard runtime.errors.isEmpty else { return }
        dismissFailedLogin()
        loads += 1
        defer { loads -= 1 }
        let previous = reading
        let task = Task {
            await previous?.value
            if !Task.isCancelled { await read(using: runtime) }
        }
        reading = task
        await withTaskCancellationHandler { await task.value } onCancel: { task.cancel() }
    }

    private func read(using runtime: RuntimeConfig) async {
        let started = changes
        do {
            let status: UUClientStatus = try await send(.status, using: runtime)
            try Task.checkCancellation()
            guard started == changes else { return }
            identity = status.identity
            failure = nil
            guard identity == .authorized else {
                forgetDevices()
                return
            }
            let list: UUDeviceList = try await send(.devices, using: runtime)
            try Task.checkCancellation()
            guard started == changes else { return }
            devices = list.devices
            loadedAt = .now
        } catch is CancellationError {
        } catch where started != changes {
        } catch let error as DesktopError
            where [UUProblem.loginRequired, .loginExpired].map(\.rawValue).contains(error.code) {
            // 服务刚刚拒绝了保存的授权。
            identity = .expired
            failure = nil
            forgetDevices()
        } catch {
            failure = UUProblem.describe(error)
        }
    }

    /// 取得新的二维码。正在进行的登录先结束，组件释放登录锁后再开始下一次。
    func signIn(using runtime: RuntimeConfig) {
        let previous = attempt
        previous?.cancel()
        let id = UUID()
        attemptID = id
        code = nil
        login = .preparing
        attempt = Task {
            await previous?.value
            guard attemptID == id, !Task.isCancelled else { return }
            do {
                let _: UULoginStatus = try await send(.login, using: runtime) { update in
                    guard self.attemptID == id, case .login(let event) = update else { return }
                    self.receive(event)
                }
                guard attemptID == id else { return }
                finish(.idle)
                changes += 1
                identity = .authorized
                await load(using: runtime)
            } catch {
                guard attemptID == id else { return }
                finish(error is CancellationError ? .idle : .failed(UUProblem.describe(error)))
            }
        }
    }

    private func receive(_ event: UULoginEvent) {
        switch event {
        case .code(let next):
            code = next
            login = .code(next)
        case .progress(.waiting):
            if let code { login = .code(code) }
        case .progress(.scanned): login = .scanned
        case .progress(.confirmed): login = .confirmed
        // 旧码已不能使用，新的一张随后就到。
        case .progress(.expired), .progress(.interrupted): login = .preparing
        case .progress: break
        }
    }

    private func finish(_ result: Login) {
        attemptID = nil
        attempt = nil
        code = nil
        login = result
    }

    /// 放弃当前二维码，不影响已有的授权。
    func cancelSignIn() {
        dismissFailedLogin()
        guard isSigningIn else { return }
        let running = attempt
        running?.cancel()
        finish(.idle)
        attempt = running
    }

    func signOut(using runtime: RuntimeConfig) async throws {
        let status: UULoginStatus = try await send(.logout, using: runtime)
        changes += 1
        identity = status.state
        failure = nil
        forgetDevices()
        dismissFailedLogin()
    }

    /// 线路运行时，授权变化以组件的报告为准。只跟随变化，刚完成的登录或退出不会被组件尚未更新的状态盖回。
    func follow(_ status: UUStatus?) {
        guard !isSigningIn, status?.identity != followed else { return }
        followed = status?.identity
        if let followed, followed != .unknown { identity = followed }
    }
}
