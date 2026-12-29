import Darwin
import Foundation

/// 只承认同一个应用包里、以本地 TUN 角色运行并直接启动本工具的内核。请求中没有可选路径或签名参数。
struct WorkerIdentity {
    let core: URL
    let identifier: String
    let callerIsCurrent: () -> Bool

    static func caller() -> Self? {
        guard getuid() != 0, getuid() == geteuid(),
              let tool = ProcessStamp.read(getpid()),
              tool.executable.lastPathComponent == "LocalTunOwner", tool.parent > 1,
              let signed = SignedIdentity.read(getpid(), executable: tool.executable),
              let app = ["local.wataru.app", "local.wataru.loopback"].first(where: {
                  signed.signingID == $0 + ".LocalTunOwner"
              }) else { return nil }
        let helpers = tool.executable.deletingLastPathComponent()
        let contents = helpers.deletingLastPathComponent()
        let core = helpers.appending(path: "wataru-core")
        guard helpers.lastPathComponent == "Helpers", contents.lastPathComponent == "Contents",
              contents.deletingLastPathComponent().pathExtension == "app",
              let stack = ProcessStamp.read(tool.parent), stack.executable == core, stack.parent > 1,
              ProcessRole.read(tool.parent) == .localTun,
              SignedIdentity.read(tool.parent, executable: core)?.signingID == app + ".wataru-core" else { return nil }
        // 只缓存调用方的签名判断。控制台退出后管道可能还在，但协议栈的父进程已改变。
        let identity = Self(core: core, identifier: app + ".wataru-core") { [pid = tool.parent] in
            ProcessStamp.read(pid) == stack && getppid() == pid
        }
        return identity.callerIsCurrent() ? identity : nil
    }
}
