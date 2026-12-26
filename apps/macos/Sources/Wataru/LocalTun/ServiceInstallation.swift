import Foundation
import LocalTunIPC

extension LocalTunServiceClient {
    /// An existing launch record can belong to a prior build. Only status() verifies the live peer.
    static var hasInstallation: Bool { ServiceInstallation.hasRecord }

    static func install() throws {
        let plan = try ServiceInstallation.current()
        try plan.authorize(.install)
        try checkRegistration()
    }

    static func repair() throws {
        let plan = try ServiceInstallation.current()
        try plan.checkInstallation()
        // A missing launchd registration makes XPC unavailable. This is not permission
        // to unload a job: repair can only submit the exact, already installed record.
        if case .success(true) = Result(catching: status) {
            throw TunServiceError("请先在持有接管的控制台停止本地 TUN。")
        }
        try plan.authorize(.repair)
        try checkRegistration()
    }

    private static func checkRegistration() throws {
        let busy: Bool
        do { busy = try status() }
        catch {
            throw TunServiceError("尚未确认服务可用。请在系统设置中核对后台项目批准状态，再刷新或修复服务。")
        }
        guard !busy else { throw TunServiceError("服务已响应，另一个控制台正在接管。") }
    }

    static func uninstall() throws {
        let plan = try ServiceInstallation.current()
        try plan.checkInstallation()
        let busy: Bool
        do { busy = try status() }
        catch {
            throw TunServiceError("无法确认服务空闲，已保留安装。请用原安装用户打开匹配的 Wataru 版本，检查系统批准状态并停止本地 TUN 后再卸载。")
        }
        guard !busy else { throw TunServiceError("请先停止本地 TUN。") }
        try plan.authorize(.uninstall)
    }
}

/// 仅安装和移除经过系统管理员授权，不向常驻的特权服务提供执行命令或读写路径的接口。
struct ServiceInstallation {
    private static let executable = "/Library/PrivilegedHelperTools/" + TunSignature.label
    private static let plist = TunSignature.launchRecord
    private static let bundled = Bundle.main.bundleURL.appending(path: "Contents/Helpers/LocalTunService")
    private let app: TunSignature
    private let helper: TunSignature
    private let uid: uid_t
    private let source: URL

    static var hasRecord: Bool {
        var metadata = stat()
        return lstat(plist, &metadata) == 0 && metadata.st_uid == 0 &&
            (metadata.st_mode & S_IFMT) == S_IFREG
    }

    private init(app: TunSignature, helper: TunSignature, uid: uid_t, source: URL) throws {
        guard uid != 0, TunSignature.applicationIDs.contains(app.identifier),
              helper.identifier == app.identifier + ".localtun", source.isFileURL,
              !source.path.utf8.contains(0) else { throw TunServiceError("请以普通用户身份打开 Wataru 管理服务。") }
        self.app = app
        self.helper = helper
        self.uid = uid
        self.source = source
    }

    static func bundledHelper() throws -> TunSignature {
        try TunSignature(file: bundled, identifier: (Bundle.main.bundleIdentifier ?? "") + ".localtun")
    }

    static func current() throws -> ServiceInstallation {
        let helper = try bundledHelper()
        let app = try TunSignature(file: Bundle.main.bundleURL, identifier: Bundle.main.bundleIdentifier ?? "", nested: true)
        return try ServiceInstallation(app: app, helper: helper, uid: getuid(), source: bundled)
    }

    var manifest: [String: Any] {
        ["Label": TunSignature.label, "UserName": "root",
         "ProgramArguments": [Self.executable, String(uid), app.identifier, app.hash],
         "MachServices": [TunSignature.label: true]]
    }

    private func receipt() throws -> Data {
        try PropertyListSerialization.data(fromPropertyList: manifest, format: .xml, options: 0)
    }

    func matches(receipt data: Data, installed: TunSignature) throws -> Bool {
        // Validate the entire launch description, not just its label or executable.
        try data == receipt() && installed.requirement == helper.requirement
    }

    func checkInstallation() throws {
        var binary = stat()
        guard Self.hasRecord,
              lstat(Self.executable, &binary) == 0, binary.st_uid == 0, binary.st_mode & S_IFMT == S_IFREG,
              let installed = try? TunSignature(file: URL(fileURLWithPath: Self.executable), identifier: helper.identifier),
              let data = try? Data(contentsOf: URL(fileURLWithPath: Self.plist)),
              try matches(receipt: data, installed: installed)
        else {
            throw TunServiceError("安装用户、版本或服务文件不匹配。请由原安装用户通过原来的 Wataru 应用停止并卸载服务，再授权安装新版。")
        }
    }

    enum Operation { case install, repair, uninstall }

    func command(for operation: Operation) throws -> String {
        let paths = """
        set -eu
        umask 077
        export PATH=/usr/bin:/bin:/usr/sbin:/sbin
        exe=\(Self.executable)
        plist=\(Self.plist)
        job=system/\(TunSignature.label)

        """
        let prepare = operation == .install ? """
        if ! test -e /Library/PrivilegedHelperTools; then
          test ! -L /Library/PrivilegedHelperTools
          /usr/bin/install -d -o root -g wheel -m 755 /Library/PrivilegedHelperTools
        fi

        """ : ""
        let check = """
        for directory in /Library/PrivilegedHelperTools /Library/LaunchDaemons; do
          test ! -L "$directory"
          test -d "$directory"
          test "$(/usr/bin/stat -f '%u:%g:%Lp' "$directory")" = 0:0:755
        done

        """
        let action = try operation == .install ? installCommand() : manageCommand(repair: operation == .repair)
        return paths + prepare + check + action
    }

    private func installCommand() throws -> String {
        let encoded = try receipt()
        let quoted = source.path.replacingOccurrences(of: "'", with: "'\\''")
        // 先在 root 私有目录内验证最终副本。发布使用不覆盖已有文件的链接，失败仅撤销自己的 inode。
        return """
        for item in "$exe" "$plist"; do test ! -e "$item" && test ! -L "$item" || exit 1; done
        if /bin/launchctl print "$job" >/dev/null 2>&1; then exit 1; fi
        src='\(quoted)'
        test -f "$src"
        test ! -L "$src"
        stage=$(/usr/bin/mktemp -d /Library/PrivilegedHelperTools/.wataru.XXXXXXXX)
        published=no
        cleanup() {
          if test "$published" = no; then
            if test "$exe" -ef "$stage/helper"; then /bin/rm "$exe"; fi
            if test "$plist" -ef "$stage/daemon"; then /bin/rm "$plist"; fi
          fi
          /bin/rm -f "$stage/helper" "$stage/daemon"
          /bin/rmdir "$stage"
        }
        trap cleanup EXIT
        /bin/cp "$src" "$stage/helper"
        /usr/bin/printf '%s' '\(encoded.base64EncodedString())' | /usr/bin/base64 -D > "$stage/daemon"
        /usr/sbin/chown root:wheel "$stage/helper" "$stage/daemon"
        /bin/chmod -N "$stage/helper" "$stage/daemon"
        /bin/chmod 755 "$stage/helper"
        /bin/chmod 644 "$stage/daemon"
        /usr/bin/codesign --verify --strict -R='\(helper.requirement)' "$stage/helper"
        /usr/bin/plutil -lint "$stage/daemon" >/dev/null
        /bin/ln "$stage/helper" "$exe"
        /bin/ln "$stage/daemon" "$plist"
        /bin/launchctl bootstrap system "$plist"
        published=yes
        """
    }

    private func manageCommand(repair: Bool) throws -> String {
        let action = repair ? """
        if ! /bin/launchctl print "$job" >/dev/null 2>&1; then
          /bin/launchctl bootstrap system "$plist"
        fi
        """ : """
        /bin/launchctl print "$job" >/dev/null
        /bin/launchctl bootout system "$plist"
        /bin/rm "$plist" "$exe"
        """
        // 仅在未被租约锁定时操作，且不允许锁工具创建、替换或自动删除安装记录。
        return """
        /usr/bin/lockf -kn -t 0 "$plist" /bin/sh -eu -s -- "$exe" "$plist" "$job" <<'MANAGE'
        exe=$1
        plist=$2
        job=$3
        for item in "$exe" "$plist"; do test -f "$item"; test ! -L "$item"; done
        test "$(/usr/bin/stat -f '%u:%g:%Lp' "$plist")" = 0:0:644
        test "$(/usr/bin/stat -f '%u:%g:%Lp' "$exe")" = 0:0:755
        /usr/bin/printf '%s' '\(try receipt().base64EncodedString())' | /usr/bin/base64 -D | /usr/bin/cmp -s - "$plist"
        /usr/bin/codesign --verify --strict -R='\(helper.requirement)' "$exe"
        \(action)
        MANAGE
        """
    }

    func authorize(_ operation: Operation) throws {
        let command = try command(for: operation)
        let task = Process()
        task.executableURL = URL(fileURLWithPath: "/usr/bin/osascript")
        task.arguments = ["-e", "on run argv\n do shell script (item 1 of argv) with administrator privileges\nend run", command]
        task.environment = ["PATH": "/usr/bin:/bin:/usr/sbin:/sbin"]
        task.standardInput = FileHandle.nullDevice
        task.standardOutput = FileHandle.nullDevice
        task.standardError = FileHandle.nullDevice
        try task.run()
        task.waitUntilExit()
        guard task.terminationStatus == 0 else {
            if operation == .repair {
                throw TunServiceError("未能恢复服务注册。请核对管理员授权、服务版本、后台项目批准状态和其他控制台的接管状态。")
            }
            if operation == .uninstall {
                throw TunServiceError("卸载未完成。请检查管理员授权、服务归属和其他正在使用本地 TUN 的窗口。")
            }
            throw TunServiceError("服务管理未完成。请确认管理员授权；升级前请先卸载原服务。")
        }
    }
}
