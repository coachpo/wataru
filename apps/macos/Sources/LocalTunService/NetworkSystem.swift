import Darwin
import Foundation
import SystemConfiguration

/// 路由仅绑定本次新建的 utun；最后一个描述符关闭时系统删除接口与附属路由。
/// DNS 只添加会话临时键，不覆盖网络服务配置，也不回写曾经读取的系统快照。
final class DarwinNetwork: NetworkResources {
    private(set) var fd: Int32
    let name: String
    private let index: UInt32
    private let dnsKey = "State:/Network/Service/\(UUID().uuidString)/DNS"
    private var store: SCDynamicStore?
    private var published: NSDictionary?
    private var baseline: [String]?
    private var deadline: ContinuousClock.Instant?

    init() throws {
        guard geteuid() == 0,
              let session = SCDynamicStoreCreate(nil, "Wataru Local TUN" as CFString, nil, nil)
        else { throw NetworkFault.unavailable }
        store = session
        let socket = Darwin.socket(PF_SYSTEM, SOCK_DGRAM, SYSPROTO_CONTROL)
        guard socket >= 0 else { throw NetworkFault.unavailable }
        do {
            guard fcntl(socket, F_SETFD, FD_CLOEXEC) != -1 else { throw NetworkFault.unavailable }
            var info = ctl_info()
            withUnsafeMutableBytes(of: &info.ctl_name) { target in
                target.copyBytes(from: UTUN_CONTROL_NAME.utf8CString.map { UInt8(bitPattern: $0) })
            }
            // CTLIOCGINFO = _IOWR('N', 3, struct ctl_info)，Swift 无法导入这个宏。
            let request = UInt(0xc0004e03) | UInt(MemoryLayout<ctl_info>.size) << 16
            guard ioctl(socket, request, &info) == 0 else { throw NetworkFault.unavailable }
            var address = sockaddr_ctl()
            address.sc_len = UInt8(MemoryLayout<sockaddr_ctl>.size)
            address.sc_family = UInt8(AF_SYSTEM)
            address.ss_sysaddr = UInt16(AF_SYS_CONTROL)
            address.sc_id = info.ctl_id
            let status = withUnsafePointer(to: &address) { ptr in
                ptr.withMemoryRebound(to: sockaddr.self, capacity: 1) {
                    Darwin.connect(socket, $0, socklen_t(MemoryLayout<sockaddr_ctl>.size))
                }
            }
            var buffer = [CChar](repeating: 0, count: Int(IFNAMSIZ))
            var length = socklen_t(buffer.count)
            guard status == 0, getsockopt(socket, SYSPROTO_CONTROL, UTUN_OPT_IFNAME, &buffer, &length) == 0
            else { throw NetworkFault.unavailable }
            let interface = String(decoding: buffer.prefix { $0 != 0 }.map { UInt8(bitPattern: $0) }, as: UTF8.self)
            let identifier = if_nametoindex(interface)
            guard identifier != 0, interface.hasPrefix("utun"), UInt32(interface.dropFirst(4)) != nil
            else { throw NetworkFault.unavailable }
            name = interface
            index = identifier
            fd = socket
        } catch {
            Darwin.close(socket)
            throw error
        }
    }

    func beginActivation(until deadline: ContinuousClock.Instant) {
        self.deadline = deadline
    }

    private func perform(_ path: String, _ arguments: [String]) throws {
        guard fd >= 0, if_nametoindex(name) == index else { throw NetworkFault.changed }
        guard let deadline else { throw NetworkFault.changed }
        try NetworkCommand.run(path, arguments, until: min(deadline, .now + .seconds(3)))
    }

    func configureInterface() throws {
        try perform("/sbin/ifconfig", [name, "inet", "198.18.0.2", "198.18.0.2",
                                       "netmask", "255.255.255.255", "mtu", "1500", "up"])
        try perform("/sbin/ifconfig", [name, "inet6", "fd7a:7761:7461:7275::2", "prefixlen", "128", "alias"])
    }

    func addRoute(_ arguments: [String]) throws {
        try perform("/sbin/route", ["-n", "add"] + arguments + ["-interface", name])
    }

    func publishDNS(_ domains: [String]) throws {
        let dns: NSDictionary = [
            kSCPropNetDNSServerAddresses: ["198.18.0.1", "fd7a:7761:7461:7275::1"],
            kSCPropNetDNSSupplementalMatchDomains: domains,
            "SupplementalMatchDomainsNoSearch": 1
        ]
        guard let store, SCDynamicStoreAddTemporaryValue(store, dnsKey as CFString, dns)
        else { throw NetworkFault.conflict }
        published = dns
    }

    func check(_ plan: NetworkPlan, active: Bool) throws {
        guard let store, fd >= 0, if_nametoindex(name) == index else { throw NetworkFault.changed }
        let globals = ["State:/Network/Global/IPv4", "State:/Network/Global/IPv6"]
        let keys = globals + ["State:/Network/Global/DNS"]
        let patterns = ["State:/Network/Service/[^/]+/DNS", "Setup:/Network/Service/[^/]+/DNS",
                        "State:/Network/Service/[^/]+/IPv4", "State:/Network/Service/[^/]+/IPv6"]
        guard let values = SCDynamicStoreCopyMultiple(store, keys as CFArray, patterns as CFArray)
            as? [String: NSDictionary] else { throw NetworkFault.unavailable }
        let primary = try Self.uplinks(globals.compactMap { key in values[key] }) { if_nametoindex($0) }
        guard baseline == nil || baseline == primary else { throw NetworkFault.changed }
        baseline = primary
        if let published, values[dnsKey] != published { throw NetworkFault.changed }

        try Self.checkResolvers(plan, values: values, ownedKey: dnsKey)
        try plan.check(routes: NetworkRoute.snapshot(), owner: index, active: active)
    }

    /// configd 会合并活动服务手填与动态获取的 DNS；还需保护全局有效解析器。
    static func checkResolvers(_ plan: NetworkPlan, values: [String: NSDictionary], ownedKey: String) throws {
        let primary = Set(["IPv4", "IPv6"].compactMap { family in
            values["State:/Network/Global/" + family]?["PrimaryService"] as? String
        })
        for (key, value) in values where key != ownedKey && key.hasSuffix("/DNS") {
            if key.hasPrefix("Setup:/Network/Service/") {
                let id = String(key.dropFirst("Setup:/Network/Service/".count).dropLast("/DNS".count))
                let state = "State:/Network/Service/" + id + "/"
                if !primary.contains(id) && values[state + "IPv4"] == nil && values[state + "IPv6"] == nil {
                    continue
                }
            }
            try plan.checkDNS(servers: value[kSCPropNetDNSServerAddresses] as? [String] ?? [],
                              suffixes: value[kSCPropNetDNSSupplementalMatchDomains] as? [String] ?? [])
        }
    }

    /// IP_BOUND_IF 依赖网卡编号；同名设备重建后不能继续沿用已有的直连出口。
    static func uplinks(_ globals: [NSDictionary], lookup: (String) -> UInt32) throws -> [String] {
        var result: [String] = []
        for value in globals {
            guard let device = value["PrimaryInterface"] as? String else { continue }
            guard !device.hasPrefix("utun"), !device.hasPrefix("ppp"), !device.hasPrefix("lo") else {
                throw NetworkFault.conflict
            }
            let id = lookup(device)
            guard id != 0 else { throw NetworkFault.changed }
            result += [device, String(id), value["PrimaryService"] as? String ?? "", value["Router"] as? String ?? ""]
        }
        guard !result.isEmpty else { throw NetworkFault.changed }
        return result
    }

    func close() {
        store = nil
        guard fd >= 0 else { return }
        Darwin.close(fd)
        fd = -1
    }

    deinit { close() }
}
