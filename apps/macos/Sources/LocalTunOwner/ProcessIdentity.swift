import Darwin
import Foundation
import Security

struct ProcessStamp: Equatable {
    let executable: URL
    let parent: pid_t
    let startMicros: UInt64

    static func read(_ pid: pid_t) -> Self? {
        var bsd = proc_bsdinfo()
        let size = Int32(MemoryLayout.size(ofValue: bsd))
        guard proc_pidinfo(pid, PROC_PIDTBSDINFO, 0, &bsd, size) == size,
              bsd.pbi_pid == pid, bsd.pbi_uid == getuid(), bsd.pbi_ruid == getuid(),
              bsd.pbi_flags & UInt32(PROC_FLAG_INEXIT) == 0, let parent = pid_t(exactly: bsd.pbi_ppid)
        else { return nil }
        var path = [UInt8](repeating: 0, count: 4 * Int(MAXPATHLEN))
        let bytes = proc_pidpath(pid, &path, UInt32(path.count))
        guard bytes > 0, let name = String(bytes: path.prefix(Int(bytes)), encoding: .utf8),
              name.hasPrefix("/") else { return nil }
        return Self(executable: URL(fileURLWithPath: name), parent: parent,
                    startMicros: bsd.pbi_start_tvsec * 1_000_000 + bsd.pbi_start_tvusec)
    }
}

/// 内核只有一个可执行文件，按第一个参数区分角色。参数取自系统的进程记录，不采用请求里的声明。
enum ProcessRole: String {
    case client
    case localTun = "local-tun"

    static func read(_ pid: pid_t) -> Self? {
        var name = [CTL_KERN, KERN_PROCARGS2, pid]
        var size = 0
        guard sysctl(&name, 3, nil, &size, nil, 0) == 0, size > MemoryLayout<Int32>.size else { return nil }
        var bytes = [UInt8](repeating: 0, count: size)
        guard sysctl(&name, 3, &bytes, &size, nil, 0) == 0, size > MemoryLayout<Int32>.size else { return nil }
        // 依次是参数个数、可执行文件路径、补齐用的零，然后才是以零结尾的各个参数。
        let count = bytes.withUnsafeBytes { $0.loadUnaligned(as: Int32.self) }
        let record = bytes[MemoryLayout<Int32>.size..<size]
        guard count >= 2, let end = record.firstIndex(of: 0) else { return nil }
        let arguments = record[end...].drop { $0 == 0 }
        // 空的第 0 个参数与补齐用的零无法区分，会使后面的参数前移。正常启动时它就是可执行文件路径。
        guard let next = arguments.firstIndex(of: 0), arguments[..<next] == record[..<end] else { return nil }
        let role = arguments[(next + 1)...].prefix { $0 != 0 }
        return String(bytes: role, encoding: .utf8).flatMap(Self.init)
    }
}

struct SignedIdentity {
    let signingID: String
    let bundle: String?
    let appName: String?

    static func read(_ pid: pid_t, executable: URL) -> Self? {
        var guest: SecCode?
        var code: SecStaticCode?
        var metadata: CFDictionary?
        let attributes = [kSecGuestAttributePid as String: pid] as CFDictionary
        guard SecCodeCopyGuestWithAttributes(nil, attributes, [], &guest) == errSecSuccess, let guest,
              SecCodeCheckValidity(guest, [], nil) == errSecSuccess,
              SecCodeCopyStaticCode(guest, [], &code) == errSecSuccess, let code,
              SecCodeCopySigningInformation(code, [], &metadata) == errSecSuccess,
              let info = metadata as? [String: Any],
              (info[kSecCodeInfoMainExecutable as String] as? URL)?.path == executable.path,
              let identifier = info[kSecCodeInfoIdentifier as String] as? String, !identifier.isEmpty
        else { return nil }
        // 单文件也可能有签名标识，但不能据此捏造 Bundle ID。
        guard let plist = info[kSecCodeInfoPList as String] as? [String: Any],
              plist["CFBundleExecutable"] as? String == executable.lastPathComponent,
              let bundle = plist["CFBundleIdentifier"] as? String, !bundle.isEmpty else {
            return Self(signingID: identifier, bundle: nil, appName: nil)
        }
        let name = (plist["CFBundleDisplayName"] as? String) ?? (plist["CFBundleName"] as? String)
        return Self(signingID: identifier, bundle: bundle, appName: name)
    }
}

struct Owner: Codable, Equatable {
    var process: String?
    var bundle: String?
    var pid: pid_t?
    var processPath: String?
    var signingID: String?
    var appName: String?
    var parentBundle: String?
    var originStatus: String?

    static let unknown = Owner()

    private static let forwarders: Set<String> = [
        "twinferry-core", "localtunowner", "localtunservice",
        "twinferry", "twinferry loopback", "twinferrynetwork", "uu-client", "uu-host",
        "cloudflared", "uuremote", "uuremotehelper", "uuremoteservice", "uuremoteserver", "uuremotedaemon",
    ]

    static func identify(pid: pid_t, url: URL, signed: SignedIdentity?, parent: String?) -> Owner {
        let name = url.lastPathComponent
        let internalID = [signed?.signingID, signed?.bundle].compactMap { $0?.lowercased() }.contains { id in
            ["local.twinferry", "com.netease.uuremote", "com.cloudflare.cloudflared"].contains {
                id == $0 || id.hasPrefix($0 + ".")
            }
        }
        // 升级应用不会停止仍在运行的 1.0.0 后台。它的内核是包内的 node，文件被替换后读不到签名；
        // 普通 Node 应用不能仅凭名称排除。
        let legacyCore = name == "node" && url.path.hasSuffix("/Contents/Helpers/node")
        if internalID || legacyCore || forwarders.contains(name.lowercased()) {
            return Owner(originStatus: "forwarder")
        }
        return Owner(process: name, bundle: signed?.bundle, pid: pid, processPath: url.path,
                     signingID: signed?.signingID, appName: signed?.appName,
                     parentBundle: parent, originStatus: "socket")
    }
}
