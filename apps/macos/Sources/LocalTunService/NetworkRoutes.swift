import Darwin
import Foundation

/// 读取系统路由只为了检测冲突或确认本次接口的归属，不删除已有记录。
struct NetworkRoute {
    let destination: NetworkIP
    let bits: Int
    let index: UInt32

    static func snapshot() throws -> [NetworkRoute] {
        var mib: [Int32] = [CTL_NET, PF_ROUTE, 0, 0, NET_RT_DUMP, 0]
        var size = 0
        guard sysctl(&mib, 6, nil, &size, nil, 0) == 0 else { throw NetworkFault.unavailable }
        size += 16384
        var data = Data(count: size)
        let result = data.withUnsafeMutableBytes { raw in
            sysctl(&mib, 6, raw.baseAddress, &size, nil, 0)
        }
        guard result == 0 else { throw NetworkFault.unavailable }
        data.count = size
        return try decode(data)
    }

    static func decode(_ data: Data) throws -> [NetworkRoute] {
        var routes: [NetworkRoute] = []
        let headerSize = MemoryLayout<rt_msghdr>.size
        var offset = 0
        while offset < data.count {
            guard offset + headerSize <= data.count else { throw NetworkFault.unavailable }
            let h = data.withUnsafeBytes { $0.loadUnaligned(fromByteOffset: offset, as: rt_msghdr.self) }
            let end = offset + Int(h.rtm_msglen)
            guard h.rtm_version == RTM_VERSION, end <= data.count, end > offset + headerSize else {
                throw NetworkFault.unavailable
            }
            offset += headerSize
            defer { offset = end }
            guard h.rtm_addrs & RTA_DST != 0, h.rtm_flags & RTF_UP != 0 else { continue }
            // Darwin 路由消息的 sockaddr 按 4 字节对齐，/0 掩码可以是零长度。
            func next() throws -> Data {
                guard offset < end else { throw NetworkFault.unavailable }
                let length = Int(data[offset])
                let padded = max(4, (length + 3) & ~3)
                guard offset + padded <= end else { throw NetworkFault.unavailable }
                defer { offset += padded }
                return data.subdata(in: offset..<offset + length)
            }
            let dst = try next()
            guard dst.count > 1, [AF_INET, AF_INET6].contains(Int32(dst[1])) else { continue }
            let v4 = dst[1] == AF_INET
            let start = v4 ? 4 : 8
            let length = v4 ? 4 : 16
            guard dst.count >= start + length else { throw NetworkFault.unavailable }
            let ip = NetworkIP(bytes: Array(dst[start..<start + length]))
            var bits = length * 8
            if h.rtm_flags & RTF_HOST == 0 {
                guard h.rtm_addrs & RTA_NETMASK != 0 else { continue }
                if h.rtm_addrs & RTA_GATEWAY != 0 { _ = try next() }
                let mask = try next()
                bits = mask.dropFirst(start).prefix(length).reduce(0) { $0 + $1.nonzeroBitCount }
            }
            routes.append(NetworkRoute(destination: ip, bits: bits, index: UInt32(h.rtm_index)))
        }
        return routes
    }
}

extension NetworkPlan {
    func check(routes: [NetworkRoute], owner: UInt32, active: Bool) throws {
        guard owner != 0 else { throw NetworkFault.changed }
        var pending = Set(hosts)
        var v4 = domains.isEmpty
        var v6 = domains.isEmpty
        for route in routes {
            let ip = route.destination
            let mine = active && route.index == owner
            if ip.synthetic {
                if active && (ip.text == "198.18.0.2" || ip.text == "fd7a:7761:7461:7275::2") &&
                    route.bits == ip.bytes.count * 8 { continue }
                guard mine else { throw NetworkFault.conflict }
                if route.bits == 15 && ip.v4 { v4 = true }
                if route.bits == 64 && !ip.v4 { v6 = true }
            } else if route.bits == ip.bytes.count * 8 && hosts.contains(ip) {
                guard mine else { throw NetworkFault.conflict }
                pending.remove(ip)
            }
        }
        guard !active || (v4 && v6 && pending.isEmpty) else { throw NetworkFault.changed }
    }
}
