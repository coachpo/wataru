import Foundation

/// 参与运行的一份配置和它会用到的线路。线路由内核的计划给出，控制台不推算。
struct Participant {
    let configuration: Configuration
    /// 还没有取得计划时是全部线路，接管范围按它们从严核对。
    let routes: [Route]
    /// 已经由内核确定会用到哪些线路。
    let planned: Bool

    init(_ configuration: Configuration, using ids: [String]?) {
        self.configuration = configuration
        planned = ids != nil
        routes = ids.map { ids in configuration.routes.filter { ids.contains($0.id) } } ?? configuration.routes
    }
}

/// 只在接管可能覆盖其他进程的上游时核对。确认的是直达出口这一事实，不是转发工具的类型。
@MainActor
struct TCPUpstreamReview {
    private struct Item {
        let model: AppModel
        let point: TCPDialPoint
        let label: String
        let version: String?
        let state: ServiceState
        let instance: Instance?
    }

    private var items: [Item] = []
    private(set) var blocker: String?

    init(blocker: String? = nil) {
        self.blocker = blocker
    }

    var needsConfirmation: Bool { blocker == nil && !items.isEmpty }
    var detail: String {
        items.map(\.label).joined(separator: "\n") +
            "\n\n只有这些地址都直接连接出口服务时才能继续。端口映射或其他转发程序的上游可能被再次接管，造成回环。"
    }

    mutating func include(_ participant: Participant, of model: AppModel, numericOnly: Bool) {
        for route in participant.routes where numericOnly || route.transport == .tcp {
            let label = "\(model.entryDisplayName) · \(route.name) · \(route.address)"
            guard let point = TCPDialPoint(route, in: participant.configuration), !numericOnly || point.isNumeric else {
                blocker = numericOnly
                    ? "「\(label)」的上游无法固定。请只使用分域 Fake-IP，不填目标 IP。"
                    : "无法排除「\(label)」的上游流量。请使用手动或系统代理。"
                return
            }
            if !model.confirmedDirectTCP.contains(point),
               !items.contains(where: { $0.model === model && $0.point == point }) {
                items.append(Item(model: model, point: point, label: "\(label) → \(point.serverName)",
                                  version: model.record.version, state: model.snapshot.state,
                                  instance: model.snapshot.instance))
            }
        }
    }

    /// 操作窗口只能冻结本入口；等待确认期间其他入口仍可换代、退出或提交候选。
    /// 先比对完整清单，避免给已失效的确认授予部分权限。
    func confirmDirect(matching displayed: Self) -> Bool {
        guard needsConfirmation, displayed.needsConfirmation, items.count == displayed.items.count else { return false }
        for (now, before) in zip(items, displayed.items) {
            guard now.model === before.model, now.point == before.point, now.version == before.version,
                  now.state == before.state, now.instance == before.instance else { return false }
        }
        for item in items { item.model.confirmedDirectTCP.insert(item.point) }
        return true
    }

    func validate() throws {
        if let message = blocker ?? (needsConfirmation ? "请先确认通用 TCP 线路直连出口。" : nil) {
            // 线路或其他入口停止也能消除冲突，不能把错误锁在单个接管字段上。
            throw DesktopError(code: "ERR_CONFIG", message: message)
        }
    }
}

extension AppModel {
    var hasKnownUpstreams: Bool {
        !loadFailed && !needsReload && snapshot.state != .loading && snapshot.state != .unknown
    }

    /// 运行中的配置用到的线路。1.x 的后台只在采样里列出，没有采样时按全部线路核对。
    var running: Participant {
        Participant(config, using: snapshot.routeIDs ?? snapshot.metrics?.routes?.map(\.id))
    }

    var runningRoutes: [Route] { running.routes }

    /// 预检、未完成事务和已启动的配置可能不同，任一仍会占用系统接管范围。
    var participants: [Participant] {
        var result = [Participant]()
        if let reservation { result.append(reservation) }
        if let pending = record.pending, pending.config != reservation?.configuration {
            result.append(Participant(pending.config, using: pending.routeIDs))
        }
        if snapshot.state != .absent { result.append(running) }
        return result
    }

    /// `routes` 是候选配置会用到的线路。`changing` 表示运行中的入口更换配置：本地 TUN 期间能否切换另行核对。
    func captureReview(for candidate: Configuration, routes: [Route], changing: Bool = false) -> TCPUpstreamReview {
        if !changing && entries?.localTun.ownsCapture == true {
            return TCPUpstreamReview(blocker: "请先停止本地 TUN，再启动或改动入口。")
        }
        let mode = candidate.capture.mode
        if store.isAdditional && mode != .manual {
            return TCPUpstreamReview(blocker: "请在主入口配置系统接管。")
        }
        if mode.usesNetworkExtension, let issue = entries?.workspaceIssue {
            return TCPUpstreamReview(blocker: issue)
        }
        if mode == .tun, let sharing = entries?.sharing, sharing.isRunning || sharing.busy {
            return TCPUpstreamReview(blocker: "远端 IP 隧道会让这台 Mac 提供的网络出口改从远端出去。请先停止网络出口。")
        }
        var review = TCPUpstreamReview()
        var checkOwn = mode.usesNetworkExtension
        for entry in entries?.entries ?? [] where entry.model !== self {
            let other = entry.model
            // 即使没有监听，附加入口的 Access 浏览器也必须使用登录开始时的网络。
            if mode != .manual && other.accessPhase != nil {
                return TCPUpstreamReview(blocker: "请等待「\(entry.name)」结束 Access 登录后再启用网络接管。")
            }
            if mode.usesNetworkExtension && !other.hasKnownUpstreams {
                return TCPUpstreamReview(blocker: "无法核实「\(entry.name)」的运行线路，请先重新载入配置或刷新状态。")
            }
            // 独立租约可能在后台退出或配置改回手动后仍然生效，不能只看磁盘上的接管方式。
            if entry.isPrimary {
                do {
                    if let lease = try other.capture.activeLease(), lease.profile.mode.usesNetworkExtension {
                        guard other.hasKnownUpstreams, !lease.restoring, let instance = other.snapshot.instance,
                              lease.belongs(to: instance), lease.profile == other.config.capture else {
                            return TCPUpstreamReview(blocker: "请先在主入口核对并恢复上一次接管的网络设置。")
                        }
                    }
                } catch {
                    return TCPUpstreamReview(blocker: "无法核对主入口的接管记录，请先检查网络设置。")
                }
            }
            for peer in other.participants {
                let peerMode = peer.configuration.capture.mode
                if mode == .tun || peerMode == .tun {
                    return TCPUpstreamReview(blocker: "远端 IP 隧道可能接管其他入口的外层流量。请先停止“\(entry.name)”或在主入口关闭远端 IP 隧道。")
                }
                if mode.usesNetworkExtension { review.include(peer, of: other, numericOnly: false) }
                if peerMode.usesNetworkExtension { checkOwn = true }
            }
        }
        if checkOwn {
            review.include(Participant(candidate, using: routes.map(\.id)), of: self, numericOnly: false)
        }
        return review
    }

    /// 确认窗口期间不占用资源。继续操作时仍须重新核对并预留，不能授权发生变化的拨号点。
    func pauseForCaptureReview(_ candidate: Configuration, routes: [Route], changing: Bool = false,
                               then proceed: @escaping () -> Void) -> Bool {
        let review = captureReview(for: candidate, routes: routes, changing: changing)
        if let message = review.blocker {
            issue = message
            return true
        }
        guard review.needsConfirmation else { return false }
        let workspace = entries?.workspace
        let version = record.version
        let owner = snapshot.instance
        let state = snapshot.state
        confirm(Confirmation(symbol: "network", title: "这些 TCP 线路都直连出口吗？",
                             detail: review.detail, action: "确认直连并继续") {
            guard self.entries?.workspace == workspace, !self.busy, !self.loadFailed, !self.needsReload,
                  self.record.version == version,
                  self.snapshot.state == state, self.snapshot.instance == owner,
                  self.captureReview(for: candidate, routes: routes, changing: changing)
                      .confirmDirect(matching: review) else {
                self.issue = DesktopError.conflict.message
                return
            }
            proceed()
        })
        return true
    }
}
