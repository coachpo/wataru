import Darwin
import Foundation

/// 方向必须是用户进程发出的原 TCP 连接，目标可能仍是 Fake-IP。
struct Flow: Decodable {
    let srcIP: String
    let srcPort: UInt16
    let ip: String
    let port: UInt16
    var openedAtMs: UInt64?
}

private struct SocketKey: Hashable {
    let local: Data
    let remote: Data
    let localPort: Int32
    let remotePort: Int32

    init?(_ flow: Flow) {
        guard flow.srcPort != 0, flow.port != 0,
              let local = Self.parse(flow.srcIP), let remote = Self.parse(flow.ip),
              local.count == remote.count else { return nil }
        self.local = local
        self.remote = remote
        localPort = Int32(flow.srcPort.bigEndian)
        remotePort = Int32(flow.port.bigEndian)
    }

    private static func parse(_ ip: String) -> Data? {
        guard !ip.utf8.contains(0) else { return nil }
        var v4 = in_addr()
        var v6 = in6_addr()
        if inet_pton(AF_INET, ip, &v4) == 1 { return withUnsafeBytes(of: v4) { Data($0) } }
        if inet_pton(AF_INET6, ip, &v6) == 1 { return withUnsafeBytes(of: v6) { Data($0) } }
        return nil
    }

    func matches(_ tcp: tcp_sockinfo) -> Bool {
        let ip = tcp.tcpsi_ini
        // 短请求可能在查询归属前就结束写入，但进程仍持有读取回复的 FD。
        switch tcp.tcpsi_state {
        case TSI_S_SYN_SENT, TSI_S_ESTABLISHED, TSI_S_FIN_WAIT_1, TSI_S_FIN_WAIT_2: break
        default: return false
        }
        guard ip.insi_lport == localPort, ip.insi_fport == remotePort else { return false }
        if ip.insi_vflag == INI_IPV4 {
            return withUnsafeBytes(of: ip.insi_laddr.ina_46.i46a_addr4) { local.elementsEqual($0) } &&
                withUnsafeBytes(of: ip.insi_faddr.ina_46.i46a_addr4) { remote.elementsEqual($0) }
        }
        if ip.insi_vflag == INI_IPV6 {
            return withUnsafeBytes(of: ip.insi_laddr.ina_6) { local.elementsEqual($0) } &&
                withUnsafeBytes(of: ip.insi_faddr.ina_6) { remote.elementsEqual($0) }
        }
        return false
    }
}

private struct SocketStamp: Equatable {
    let key: SocketKey
    let pid: pid_t
    let descriptor: Int32
    let generation: UInt64
    let handle: UInt64

    static func tcp(pid: pid_t, descriptor: Int32) -> socket_fdinfo? {
        var info = socket_fdinfo()
        let size = Int32(MemoryLayout.size(ofValue: info))
        guard proc_pidfdinfo(pid, descriptor, PROC_PIDFDSOCKETINFO, &info, size) == size,
              info.pfi.fi_status & UInt32(PROC_FP_SHARED) == 0,
              info.psi.soi_kind == SOCKINFO_TCP, info.psi.soi_protocol == IPPROTO_TCP,
              info.psi.soi_type == SOCK_STREAM else { return nil }
        return info
    }

    init?(pid: pid_t, descriptor: Int32, candidates: [Int32: [SocketKey]]) {
        guard let info = Self.tcp(pid: pid, descriptor: descriptor) else { return nil }
        self.init(pid: pid, descriptor: descriptor, candidates: candidates, info: info)
    }

    init?(pid: pid_t, descriptor: Int32, candidates: [Int32: [SocketKey]], info: socket_fdinfo) {
        let tcp = info.psi.soi_proto.pri_tcp
        guard let key = candidates[tcp.tcpsi_ini.insi_lport]?.first(where: { $0.matches(tcp) })
        else { return nil }
        self.key = key
        self.pid = pid
        self.descriptor = descriptor
        generation = tcp.tcpsi_ini.insi_gencnt
        handle = info.psi.soi_so
    }
}

struct OwnerLookup {
    var processes: () -> [pid_t] = {
        let user = getuid()
        guard user != 0, user == geteuid() else { return [] }
        return table(pid_t()) { proc_listpids(UInt32(PROC_UID_ONLY), user, $0, $1) }
    }

    var image: (pid_t) -> ProcessStamp? = ProcessStamp.read
    var signature: (pid_t, URL) -> SignedIdentity? = SignedIdentity.read
    var role: (pid_t) -> ProcessRole? = ProcessRole.read

    /// SOCKS 问候后、交付目标前检查服务端。只查已选入口的一个 PID，
    /// 核对它同时持有监听和本次接受的连接；同端口重绑不继承旧进程授权。
    func verify(_ pid: pid_t?, flow: Flow?, expected: WorkerIdentity?) -> Bool {
        guard let expected, let pid, pid > 1, let flow, let opened = flow.openedAtMs,
              opened > 0, opened <= UInt64(Date.now.timeIntervalSince1970 * 1000),
              flow.srcIP == "127.0.0.1", flow.ip == "127.0.0.1", flow.srcPort != flow.port,
              let key = SocketKey(flow), let before = image(pid),
              before.executable == expected.core, role(pid) == .client,
              before.startMicros / 1000 <= opened else { return false }
        let candidates = [key.localPort: [key]]
        let files = Self.table(proc_fdinfo()) { proc_pidinfo(pid, PROC_PIDLISTFDS, 0, $0, $1) }
        var accepted: SocketStamp?
        var listening = false
        for file in files where file.proc_fdtype == PROX_FDTYPE_SOCKET {
            let fd = file.proc_fd
            guard let info = SocketStamp.tcp(pid: pid, descriptor: fd) else { continue }
            let tcp = info.psi.soi_proto.pri_tcp
            let ip = tcp.tcpsi_ini
            guard ip.insi_lport == key.localPort, ip.insi_vflag == INI_IPV4,
                  ip.insi_laddr.ina_46.i46a_addr4.s_addr == INADDR_LOOPBACK.bigEndian else { continue }
            if tcp.tcpsi_state == TSI_S_LISTEN { listening = true }
            if tcp.tcpsi_state == TSI_S_ESTABLISHED,
               let match = SocketStamp(pid: pid, descriptor: fd, candidates: candidates, info: info) {
                guard accepted == nil else { return false }
                accepted = match
            }
        }
        guard listening, let accepted,
              signature(pid, before.executable)?.signingID == expected.identifier,
              image(pid) == before,
              let info = SocketStamp.tcp(pid: pid, descriptor: accepted.descriptor),
              info.psi.soi_proto.pri_tcp.tcpsi_state == TSI_S_ESTABLISHED,
              SocketStamp(pid: pid, descriptor: accepted.descriptor, candidates: candidates, info: info) == accepted
        else { return false }
        return expected.callerIsCurrent()
    }

    /// 并发流共用一次当前用户的描述符扫描；不把归属或签名结果带到下一批。
    func resolve(_ flows: [Flow?]) -> [Owner] {
        let keys = flows.map { $0.flatMap(SocketKey.init) }
        let candidates = Dictionary(grouping: Set(keys.compactMap { $0 }), by: \.localPort)
        guard !candidates.isEmpty else { return Array(repeating: .unknown, count: keys.count) }
        var matches: [SocketKey: SocketStamp] = [:]
        var ambiguous: Set<SocketKey> = []
        let current = processes()
        for pid in current where pid > 0 {
            let files = Self.table(proc_fdinfo()) { proc_pidinfo(pid, PROC_PIDLISTFDS, 0, $0, $1) }
            for file in files where file.proc_fdtype == PROX_FDTYPE_SOCKET {
                guard let socket = SocketStamp(pid: pid, descriptor: file.proc_fd, candidates: candidates) else { continue }
                if matches.updateValue(socket, forKey: socket.key) != nil { ambiguous.insert(socket.key) }
            }
        }
        var images: [pid_t: (ProcessStamp, Owner)] = [:]
        let visible = Set(current)
        return zip(flows, keys).map { flow, key in
            guard let key, !ambiguous.contains(key), let match = matches[key] else { return .unknown }
            let pid = match.pid
            if images[pid] == nil, let stamp = image(pid) {
                let signed = signature(pid, stamp.executable)
                let parent = signed?.bundle == nil ? nil : parentBundle(of: stamp, visible: visible)
                images[pid] = (stamp, Owner.identify(pid: pid, url: stamp.executable, signed: signed, parent: parent))
            }
            // 读取代码签名期间 PID、文件描述符乃至四元组都可能已经被复用。
            guard let (stamp, owner) = images[pid], stamp.startMicros / 1000 <= (flow?.openedAtMs ?? .max),
                  image(pid) == stamp,
                  SocketStamp(pid: pid, descriptor: match.descriptor, candidates: candidates) == match
            else { return .unknown }
            return owner
        }
    }

    /// 仅把直属、仍在运行的签名宿主作为关系展示；不把宿主身份用于匹配子进程。
    private func parentBundle(of child: ProcessStamp, visible: Set<pid_t>) -> String? {
        let pid = child.parent
        guard pid > 1, visible.contains(pid), let host = image(pid), host.startMicros <= child.startMicros,
              host.executable != child.executable else { return nil }
        let contents = host.executable.deletingLastPathComponent().deletingLastPathComponent()
        guard contents.lastPathComponent == "Contents",
              contents.deletingLastPathComponent().pathExtension == "app",
              child.executable.path.hasPrefix(contents.path + "/"),
              let bundle = signature(pid, host.executable)?.bundle, image(pid) == host else { return nil }
        return bundle
    }

    private static func table<T>(_ empty: T, read: (UnsafeMutableRawPointer?, Int32) -> Int32) -> [T] {
        let estimate = read(nil, 0)
        let stride = MemoryLayout<T>.stride
        guard estimate > 0, estimate < Int32.max - Int32(stride) else { return [] }
        var storage = Array(repeating: empty, count: Int(estimate) / stride + 1)
        let bytes = storage.withUnsafeMutableBytes { read($0.baseAddress, Int32($0.count)) }
        guard bytes > 0, bytes < storage.count * stride, Int(bytes) % stride == 0 else { return [] }
        storage.removeLast(storage.count - Int(bytes) / stride)
        return storage
    }
}
