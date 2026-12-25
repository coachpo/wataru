import Darwin
import Foundation

/// 只承认同一个应用包里、以本地 TUN 角色运行并直接启动本工具的内核。请求中没有可选路径或签名参数。
struct WorkerIdentity {
    let core: URL
    let identifier: String

    static func caller() -> Self? {
        guard getuid() != 0, getuid() == geteuid(),
              let tool = ProcessStamp.read(getpid()),
              tool.executable.lastPathComponent == "LocalTunOwner", tool.parent > 1,
              let signed = SignedIdentity.read(getpid(), executable: tool.executable),
              let app = ["local.twinferry.app", "local.twinferry.loopback"].first(where: {
                  signed.signingID == $0 + ".LocalTunOwner"
              }) else { return nil }
        let helpers = tool.executable.deletingLastPathComponent()
        let contents = helpers.deletingLastPathComponent()
        let core = helpers.appending(path: "twinferry-core")
        guard helpers.lastPathComponent == "Helpers", contents.lastPathComponent == "Contents",
              contents.deletingLastPathComponent().pathExtension == "app",
              let stack = ProcessStamp.read(tool.parent), stack.executable == core, stack.parent > 1,
              ProcessRole.read(tool.parent) == .localTun,
              SignedIdentity.read(tool.parent, executable: core)?.signingID == app + ".twinferry-core",
              ProcessStamp.read(tool.parent) == stack,
              getppid() == tool.parent else { return nil }
        return Self(core: core, identifier: app + ".twinferry-core")
    }
}
