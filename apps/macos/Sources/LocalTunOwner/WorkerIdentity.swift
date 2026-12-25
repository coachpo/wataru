import Darwin
import Foundation

/// 只承认同一个应用包的栈、选路子进程和核验工具。请求中没有可选路径或签名参数。
struct WorkerIdentity {
    let node: URL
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
        let node = helpers.appending(path: "node")
        let stack = helpers.appending(path: "local-tun-stack")
        guard helpers.lastPathComponent == "Helpers", contents.lastPathComponent == "Contents",
              contents.deletingLastPathComponent().pathExtension == "app",
              let policy = ProcessStamp.read(tool.parent), policy.executable == node, policy.parent > 1,
              let parent = ProcessStamp.read(policy.parent), parent.executable == stack,
              SignedIdentity.read(tool.parent, executable: node)?.signingID == app + ".node",
              SignedIdentity.read(policy.parent, executable: stack)?.signingID == app + ".local-tun-stack",
              ProcessStamp.read(tool.parent) == policy, ProcessStamp.read(policy.parent) == parent,
              getppid() == tool.parent else { return nil }
        return Self(node: node, identifier: app + ".node")
    }
}
