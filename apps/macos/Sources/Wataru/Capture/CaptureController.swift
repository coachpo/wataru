import Foundation
import Observation

@MainActor
@Observable
final class CaptureController {
    private enum Recovery: Equatable {
        case restore(owner: String)
        case rebind(owner: String, run: String)
    }

    private let ledger: CaptureLedger
    private let system: SystemProxyDriver
    private let extensions: any ExtensionManaging
    private(set) var busy = false
    private(set) var statusText = "接管状态待确认"
    private(set) var issue: String?
    @ObservationIgnored private var check: Task<Void, Never>?
    @ObservationIgnored private var attemptedRecovery: Recovery?
    @ObservationIgnored var validateUpstreams: (CaptureLease, CaptureBridge) async throws -> Void = { _, _ in }

    init(directory: URL, system: SystemProxyDriver = SystemProxyDriver(),
         extensions: any ExtensionManaging = CaptureExtensions()) {
        self.ledger = CaptureLedger(directory: directory)
        self.system = system
        self.extensions = extensions
    }

    /// 后台不存在但旧接管尚未恢复时，不能生成无法管理该记录的新 supervisorID。
    func prepareToLaunch() async throws {
        await finishReconciliation()
        guard try ledger.load() == nil else {
            throw CaptureFailure("请先在「设置 → 系统接管」恢复上一次接管的网络设置。")
        }
    }

    /// 仅核对配置和随包提供的能力；在中断旧服务前执行，不申请授权或修改偏好。
    func preflight(_ profile: CaptureProfile) throws {
        if let error = profile.validationError { throw CaptureFailure(error) }
        if profile.mode.usesNetworkExtension { try extensions.preflight() }
    }

    func start(_ profile: CaptureProfile, snapshot: ServiceSnapshot, fixed: Bool) async throws {
        try await install(profile, snapshot: snapshot, fixed: fixed, resuming: nil)
    }

    /// 仅用于用户明确确认的暂时停用后恢复。不能替换另一次接管或为另一后台重开代理。
    func resume(_ previous: CaptureLease, snapshot: ServiceSnapshot) async throws {
        try await install(previous.profile, snapshot: snapshot, fixed: false, resuming: previous)
    }

    private func install(_ profile: CaptureProfile, snapshot: ServiceSnapshot, fixed: Bool,
                         resuming: CaptureLease?) async throws {
        try await perform {
            try preflight(profile)
            if profile.mode == .manual {
                guard try ledger.load() == nil else { throw CaptureFailure.conflict }
                statusText = fixed ? "固定 TCP" : CaptureMode.manual.title
                return
            }
            guard !fixed, let instance = snapshot.instance else { throw CaptureFailure.offline }
            let lease = try CaptureLease(profile, instance: instance)
            let bridge = profile.mode.usesNetworkExtension ? try snapshot.liveBridge() : nil
            if let bridge { try await validateUpstreams(lease, bridge) }
            try await ledger.locked {
                if let resuming {
                    guard !resuming.restoring, resuming.belongs(to: instance), try ledger.load() == nil,
                          profile.mode != .system || resuming.proxies != nil else { throw CaptureFailure.conflict }
                } else if let old = try ledger.load() {
                    guard old.belongs(to: instance) else { throw CaptureFailure.conflict }
                    try await release(old)
                }
                do {
                    if let bridge {
                        try await extensions.activate()
                        if resuming != nil { try await extensions.checkResume(profile) }
                        try Task.checkCancellation()
                        try await startExtension(lease, bridge: bridge)
                        try await reportExtension(lease, bridge: bridge)
                    } else {
                        try await system.apply(lease, to: snapshot.proxyListener(), ledger: ledger, resuming: resuming?.proxies)
                        statusText = systemStatus(profile)
                    }
                } catch {
                    if let pending = try ledger.load() { try await release(pending) }
                    throw error
                }
            }
        }
    }

    func activeLease() throws -> CaptureLease? { try ledger.load() }

    /// 系统授权及偏好写入期间，其余入口仍在采样。启动前后都须确认上游，失败由持锁方撤销本次租约。
    private func startExtension(_ lease: CaptureLease, bridge: CaptureBridge) async throws {
        try await validateUpstreams(lease, bridge)
        try ledger.save(lease)
        try await extensions.start(lease, bridge: bridge)
        try await validateUpstreams(lease, bridge)
    }

    func stop(expected: Instance? = nil, owner: String? = nil) async throws {
        try await perform {
            let existing = try ledger.load()
            if existing != nil || owner != nil {
                try await ledger.locked {
                    guard let lease = try ledger.load() else {
                        if owner != nil { throw CaptureFailure.conflict }
                        return
                    }
                    if let owner, owner != lease.owner { throw CaptureFailure.conflict }
                    if let expected, !lease.belongs(to: expected) { throw CaptureFailure.conflict }
                    try await release(lease)
                }
            }
            statusText = "系统接管已关闭"
        }
    }

    private func perform(_ operation: () async throws -> Void) async throws {
        guard !busy else { throw CaptureFailure.conflict }
        busy = true
        defer { busy = false }
        await finishReconciliation()
        attemptedRecovery = nil
        issue = nil
        do {
            try await operation()
        } catch {
            failed(error)
            throw error
        }
    }

    private func failed(_ error: Error) {
        issue = error.localizedDescription
        statusText = "接管未确认"
    }

    private func release(_ lease: CaptureLease) async throws {
        var ending = lease
        ending.restoring = true
        try ledger.save(ending)
        attemptedRecovery = .restore(owner: lease.owner)
        if let changes = lease.proxies {
            try await system.restore(changes)
        } else if lease.profile.mode.usesNetworkExtension {
            try await extensions.stop(lease)
        }
        try ledger.clear()
        statusText = "系统接管已关闭"
    }

    /// 仅核对已记账的接管。单独存在的配置、待提交的编辑或未确认的后台状态不能触发新接管。
    func reconcile(_ profile: CaptureProfile, snapshot: ServiceSnapshot, fixed: Bool) {
        guard !busy, check == nil else { return }
        switch snapshot.state {
        case .unknown, .loading:
            statusText = "后台状态待确认"
            return
        case .starting, .backoff, .stopping:
            statusText = "监听未就绪"
            return
        case .absent, .listening: break
        }
        do {
            guard let lease = try ledger.load() else {
                if snapshot.state == .absent {
                    statusText = "系统接管已关闭"
                    issue = nil
                } else if profile.mode == .manual {
                    statusText = fixed ? "固定 TCP" : CaptureMode.manual.title
                    issue = nil
                } else {
                    statusText = "\(profile.mode.title)未启用"
                    issue = issue ?? "本地入口已监听，请重试接管。"
                }
                return
            }
            // 只读采样不打断界面；恢复、换代可能需要系统授权，不能在半途再次启动或退出。
            let recovery: Recovery?
            if snapshot.state == .absent || lease.restoring {
                recovery = .restore(owner: lease.owner)
            } else if let run = snapshot.runID, lease.runID != run || lease.proxies?.previous != nil {
                recovery = .rebind(owner: lease.owner, run: run)
            } else {
                recovery = nil
            }
            if let recovery {
                // 授权被拒绝、其他软件改写代理等不能在每次采样时重新弹窗或强行接管。
                guard recovery != attemptedRecovery else { return }
                busy = true
            }
            check = Task {
                defer {
                    if recovery != nil { busy = false }
                    check = nil
                }
                do { try await refresh(lease, profile: profile, snapshot: snapshot, fixed: fixed, recovery: recovery) }
                catch { failed(error) }
            }
        } catch { failed(error) }
    }

    /// 等待当前一次核对，不启动新的轮询。
    func finishReconciliation() async { await check?.value }

    private func refresh(_ lease: CaptureLease, profile: CaptureProfile, snapshot: ServiceSnapshot,
                         fixed: Bool, recovery: Recovery?) async throws {
        if case .restore = recovery {
            try await ledger.locked {
                guard let current = try ledger.load(), current.owner == lease.owner else { return }
                try await release(current)
            }
            issue = nil
            return
        }
        guard !fixed, profile == lease.profile, let instance = snapshot.instance,
              lease.belongs(to: instance), instance.runID != nil else { throw CaptureFailure.conflict }
        if case .rebind(_, let run) = recovery {
            try await ledger.locked {
                guard let current = try ledger.load(), current.owner == lease.owner, !current.restoring else {
                    throw CaptureFailure.conflict
                }
                attemptedRecovery = recovery
                try await rebind(current, run: run, snapshot: snapshot)
            }
        }
        guard let current = try ledger.load(), current.owner == lease.owner else { throw CaptureFailure.conflict }
        if current.profile.mode == .system {
            guard let changes = current.proxies else { throw CaptureFailure.conflict }
            try await system.verifyOwnership(changes)
            statusText = systemStatus(profile)
            issue = nil
        } else {
            try await reportExtension(current, bridge: snapshot.liveBridge())
        }
    }

    private func rebind(_ lease: CaptureLease, run: String, snapshot: ServiceSnapshot) async throws {
        var next = lease
        next.runID = run
        if let changes = lease.proxies {
            let listener = try snapshot.proxyListener()
            if changes.listener == listener && changes.previous == nil {
                try await system.verifyOwnership(changes)
                try ledger.save(next)
            } else {
                try await system.apply(next, to: listener, ledger: ledger)
            }
        } else {
            let bridge = try snapshot.liveBridge()
            let status = try await extensions.status(lease, matching: bridge)
            guard status.phase != .missing, !lease.profile.dnsProxy || status.dnsEnabled else {
                throw CaptureFailure.changed
            }
            // 同一监管者通常复用扩展通道。换代不应先拆掉仍在重新建链的 VPN 或短暂关掉 DNS。
            if status.matchesBridge {
                try ledger.save(next)
                return
            }
            try await validateUpstreams(next, bridge)
            try await extensions.stop(lease)
            try ledger.clear()
            do { try await startExtension(next, bridge: bridge) }
            catch {
                if let pending = try ledger.load() { try await release(pending) }
                throw error
            }
        }
    }

    private func systemStatus(_ profile: CaptureProfile) -> String {
        "系统代理 · 已配置 \(Set(profile.serviceIDs).count) 项服务"
    }

    private func reportExtension(_ lease: CaptureLease, bridge: CaptureBridge) async throws {
        let current = try await extensions.status(lease, matching: bridge)
        statusText = current.title(for: lease.profile)
        if current.phase == .missing || current.phase == .disconnected {
            issue = current.detail ?? "网络扩展未连接，请检查系统授权和线路后重试。"
        } else if lease.profile.dnsProxy && !current.dnsEnabled {
            issue = "DNS 代理配置已被停用，请核对系统设置。"
        } else if !current.matchesBridge {
            statusText = "接管未确认"
            issue = "扩展与本地入口的通道不一致，请重试接管。"
        } else {
            issue = nil
        }
    }
}

private extension ServiceSnapshot {
    func proxyListener() throws -> ProxyListener {
        guard let boundAddress, let boundPort else { throw CaptureFailure.offline }
        return try ProxyListener(host: boundAddress, port: boundPort)
    }

    func liveBridge() throws -> CaptureBridge {
        guard let bridge, bridge.isValid else {
            throw CaptureFailure("未收到当前监听的扩展通道，请检查后台版本和状态。")
        }
        return bridge
    }
}
