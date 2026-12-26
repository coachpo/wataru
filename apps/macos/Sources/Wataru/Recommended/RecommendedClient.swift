import Darwin
import Foundation

enum RecommendedAction: String, Encodable, Sendable {
    case status, update, restore
}

struct RecommendedSnapshot: Decodable, Equatable, Sendable {
    let source: String
    let url: String
    let version: String
    let digest: String
    let count: Int
    let bundled: Bool
    let domains: [String]
}

struct RecommendedRequest: Encodable, Sendable {
    var action: RecommendedAction
    var path: String
    var port: Int?
}

typealias RecommendedRunner = @Sendable (RuntimeConfig, RecommendedRequest) async throws -> RecommendedSnapshot

enum RecommendedClient {
    private struct ResultHeader: Decodable {
        let ok: Bool
    }

    /// 仅把推荐缓存位置与本次已核实的代理端口传给内置组件。配置和命令行均不提供来源覆盖。
    static func run(_ runtime: RuntimeConfig, _ request: RecommendedRequest) async throws -> RecommendedSnapshot {
        let worker = Process()
        let input = try JSONEncoder().encode(request)
        let project = URL(fileURLWithPath: runtime.projectPath, isDirectory: true)
        let script = project.deletingLastPathComponent().appending(path: "networking/local-tun/recommended.js")
        worker.executableURL = URL(fileURLWithPath: runtime.nodePath)
        worker.arguments = [script.path]
        worker.currentDirectoryURL = project
        worker.environment = ["PATH": "/usr/bin:/bin", "LANG": "en_US.UTF-8"]
        #if arch(x86_64)
        worker.environment?["NODE_OPTIONS"] = "--jitless"
        #endif
        worker.standardError = FileHandle.nullDevice
        let child = Task.detached(priority: .utility) { () throws -> RecommendedSnapshot in
            try Task.checkCancellation()
            let incoming = Pipe()
            let outgoing = Pipe()
            worker.standardInput = outgoing
            worker.standardOutput = incoming
            // 组件可能在收到输入前就退出，例如更新过程中缺少运行文件。
            guard fcntl(outgoing.fileHandleForWriting.fileDescriptor, F_SETNOSIGPIPE, 1) != -1 else {
                throw CaptureFailure("无法准备推荐规则组件。")
            }
            try worker.run()
            let timeout = DispatchWorkItem { if worker.isRunning { worker.terminate() } }
            DispatchQueue.global().asyncAfter(deadline: .now() + (request.action == .update ? 165 : 12), execute: timeout)
            defer {
                timeout.cancel()
                if worker.isRunning { worker.terminate() }
            }
            try Task.checkCancellation()
            try outgoing.fileHandleForWriting.write(contentsOf: input)
            try outgoing.fileHandleForWriting.close()
            let data = try incoming.fileHandleForReading.readToEnd() ?? Data()
            worker.waitUntilExit()
            try Task.checkCancellation()
            guard worker.terminationStatus == 0,
                  (try? JSONDecoder().decode(ResultHeader.self, from: data).ok) == true else {
                throw CaptureFailure("推荐规则操作未完成。")
            }
            let result = try JSONDecoder().decode(RecommendedSnapshot.self, from: data)
            guard result.count > 0, !result.source.isEmpty, !result.version.isEmpty,
                  result.digest.count == 64, result.digest.allSatisfy(\.isHexDigit),
                  (1...256).contains(result.domains.count) else { throw ConfigStoreError.invalid }
            return result
        }
        return try await withTaskCancellationHandler {
            try await child.value
        } onCancel: {
            child.cancel()
            if worker.isRunning { worker.terminate() }
        }
    }
}
