import Foundation

enum AccessPhase: String {
    case pausing = "正在暂时停用网络接管…"
    case browser = "请在浏览器中完成 Cloudflare Access 验证…"
    case cancelling = "正在取消 Access 登录…"
    case resuming = "正在恢复原来的网络接管…"

    var title: String { rawValue }
}

extension AppModel {
    /// 浏览器的身份验证会经过系统网络，不能用一条直接放行整个业务域名的规则来解决循环。
    func requestAccessLogin(_ route: Route) {
        guard canEdit, !probe.isRunning, route.transport == .cloudflare, route.errors["hostname"] == nil else { return }
        guard entries?.localTun.ownsCapture != true else {
            issue = "请先停止本地 TUN，再通过浏览器登录 Access。"
            return
        }
        let host = route.cloudflareHost
        do {
            if store.isAdditional, let primary = entries?.primary,
               try primary.capture.activeLease() != nil || primary.capture.busy ||
                   primary.reservation.map({ $0.configuration.capture.mode != .manual }) == true {
                issue = "浏览器登录可能经过主入口。请先在主入口恢复手动代理，再登录 Access。"
                return
            }
            guard let lease = try capture.activeLease() else {
                beginAccessLogin(host, pausing: nil)
                return
            }
            guard let active = snapshot.instance, active.state == .listening, !lease.restoring,
                  lease.belongs(to: active), lease.profile == config.capture else { throw CaptureFailure.conflict }
            try capture.preflight(lease.profile)
            if lease.profile.mode.usesNetworkExtension,
               pauseForCaptureReview(config, routes: runningRoutes, then: { self.requestAccessLogin(route) }) { return }
            let other = lease.profile.mode == .tun || lease.profile.dnsProxy
                ? "\n重新启用时系统可能停用其他 VPN 或 DNS 代理，期间请勿切换这些设置。" : ""
            confirm(Confirmation(
                symbol: "network", title: "暂时停用\(lease.profile.mode.title)以登录 Access？",
                detail: """
                浏览器登录 \(host) 可能依赖这条线路。暂停期间，其他应用也会使用原系统网络，可能直接连接目标，已有连接可能中断。请先暂停敏感操作。

                不修改分流规则或停止本地服务。登录完成、失败或取消后，应用都会尝试恢复接管。请按系统提示授权，并核对接管状态。\(other)
                """, action: "暂停接管并登录"
            ) {
                guard self.snapshot.instance == active else { self.issue = DesktopError.conflict.message; return }
                self.beginAccessLogin(host, pausing: lease)
            })
        } catch { issue = error.localizedDescription }
    }

    func cancelAccessLogin() {
        guard accessPhase == .browser else { return }
        accessPhase = .cancelling
        operation?.cancel()
    }

    private func beginAccessLogin(_ host: String, pausing lease: CaptureLease?) {
        guard canEdit, !probe.isRunning else { return }
        periodicProbe.reset()
        pendingAutoStartVersion = nil
        // 暂停到恢复之间租约已移除，但仍须为主入口保留恢复意向，不能让另一入口在此时开始登录。
        if lease != nil { reservation = running }
        generation += 1
        accessPhase = lease == nil ? .browser : .pausing
        issue = nil
        operation = Task {
            defer {
                if lease != nil { reservation = nil }
                operation = nil
                accessPhase = nil
                showingQuitWait = false
                syncNetworkState()
                refresh()
            }
            if let lease {
                do {
                    let current = try await readSnapshot()
                    guard let owner = current.instance, owner == snapshot.instance, lease.belongs(to: owner) else {
                        throw CaptureFailure.conflict
                    }
                    if lease.profile.mode.usesNetworkExtension {
                        try captureReview(for: config, routes: runningRoutes).validate()
                    }
                    try await capture.stop(expected: owner, owner: lease.owner)
                } catch {
                    issue = "未能安全暂停接管，未发起登录：\(error.localizedDescription)"
                    return
                }
            }
            probe.invalidate()
            if !Task.isCancelled { accessPhase = .browser }
            var loginIssue: String?
            var cancelled = false
            do {
                try Task.checkCancellation()
                let request = ControlRequest(action: .cloudflareLogin, cloudflare: .init(hostname: host))
                let _: EmptyResponse = try await control.send(request, using: config.runtime)
            } catch is CancellationError {
                cancelled = true
            } catch {
                // 取消意图不是回执。即使任务已取消，守卫丢失或回收未确认也必须如实展示。
                loginIssue = error.localizedDescription
            }

            if let lease {
                accessPhase = .resuming
                do {
                    // 即使上层被取消也要用未取消的任务核对新一代监听并完成网络恢复。
                    try await Task {
                        let current = try await readSnapshot()
                        ingest(current)
                        guard current.state == .listening, let active = current.instance, lease.belongs(to: active) else {
                            throw CaptureFailure.conflict
                        }
                        try await capture.resume(lease, snapshot: current)
                    }.value
                } catch {
                    let recovery = "尚未恢复接管：\(error.localizedDescription) 请在「设置 → 系统接管」核对并重试。"
                    issue = [loginIssue, recovery].compactMap { $0 }.joined(separator: "\n")
                    return
                }
            }
            if cancelled {
                notify("Access 登录已取消，请核对接管状态")
            } else if let loginIssue {
                issue = loginIssue
            } else {
                notify("Access 登录完成，请核对接管状态并检查链路")
            }
        }
    }
}
