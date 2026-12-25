import Foundation

/// 一次 IPC 会话对应一个租约。特权侧不接受接口名、系统命令、网关或 DNS 服务器参数。
protocol NetworkResources: AnyObject {
    var fd: Int32 { get }
    var name: String { get }
    func beginActivation(until deadline: ContinuousClock.Instant)
    func check(_ plan: NetworkPlan, active: Bool) throws
    func configureInterface() throws
    func addRoute(_ arguments: [String]) throws
    func publishDNS(_ domains: [String]) throws
    func close()
}

extension NetworkResources {
    func beginActivation(until deadline: ContinuousClock.Instant) {}
}

/// 调用者串行操作；先交付 fd，普通用户侧数据面就绪后才发布路由，最后接管 DNS。
final class NetworkLease {
    private let plan: NetworkPlan
    private let resources: any NetworkResources
    private enum Phase { case prepared, active, stopped }
    private var phase = Phase.prepared

    var fd: Int32 { resources.fd }
    var name: String { resources.name }

    convenience init(fakeIP: Bool, domains: [String], networks: [String], exclude: [String]) throws {
        let plan = try NetworkPlan(fakeIP: fakeIP, domains: domains, networks: networks, exclude: exclude)
        try self.init(plan: plan, resources: DarwinNetwork())
    }

    init(plan: NetworkPlan, resources: any NetworkResources) throws {
        self.plan = plan
        self.resources = resources
        do {
            try resources.check(plan, active: false)
        } catch {
            stop()
            throw error
        }
    }

    func activate(now: () -> ContinuousClock.Instant = { .now }) throws {
        guard phase == .prepared else { throw NetworkFault.changed }
        // 整次配置共享预算，在 XPC 调用的 15 秒内为回收与回复留出时间。
        let deadline = now() + .seconds(9)
        func checkTime() throws {
            guard now() < deadline else { throw NetworkFault.timeout }
        }
        do {
            resources.beginActivation(until: deadline)
            try resources.check(plan, active: false)
            try checkTime()
            try resources.configureInterface()
            for route in plan.routes {
                try checkTime()
                try resources.addRoute(route)
            }
            try checkTime()
            if !plan.domains.isEmpty { try resources.publishDNS(plan.domains) }
            try checkTime()
            phase = .active
            try validate()
            try checkTime()
        } catch {
            stop()
            throw error
        }
    }

    func validate() throws {
        guard phase != .stopped else { throw NetworkFault.changed }
        do {
            try resources.check(plan, active: phase == .active)
        } catch {
            stop()
            throw error
        }
    }

    func stop() {
        guard phase != .stopped else { return }
        phase = .stopped
        resources.close()
    }

    deinit { stop() }
}
