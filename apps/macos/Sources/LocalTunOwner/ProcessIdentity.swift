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
        "local-tun-stack", "localtunstack", "localtunowner", "localtunservice",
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
        // 普通 Node 应用不是双渡的控制内核；不能仅凭可执行名称一并排除。
        let bundledNode = name == "node" && url.path.hasSuffix("/Contents/Helpers/node")
        if internalID || bundledNode || forwarders.contains(name.lowercased()) {
            return Owner(originStatus: "forwarder")
        }
        return Owner(process: name, bundle: signed?.bundle, pid: pid, processPath: url.path,
                     signingID: signed?.signingID, appName: signed?.appName,
                     parentBundle: parent, originStatus: "socket")
    }
}
