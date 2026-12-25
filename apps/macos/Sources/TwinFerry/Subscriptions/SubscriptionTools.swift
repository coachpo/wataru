import Foundation
import Darwin

struct SubscriptionTools: Sendable {
    static let sourceLimit = 8 * 1024 * 1024
    static let snapshotLimit = 48 * 1024 * 1024

    var download: @Sendable (SubscriptionDownloadRequest) async throws -> SubscriptionDownloadResponse
    var parse: @Sendable (Data, SubscriptionFormat, SubscriptionBehavior) throws -> ImportedRules
    var validate: @Sendable (SubscriptionSnapshot, Set<String>) throws -> Void

    private struct Input: Encodable {
        let data: Data
        let format: SubscriptionFormat
        let behavior: SubscriptionBehavior
    }

    private struct Validation: Encodable {
        let snapshot: SubscriptionSnapshot
        let targets: [String]
    }

    private struct Status: Decodable {
        var error: String?
        var valid: Bool?
        var line: Int?

        func check() throws {
            if let error {
                let position = line.map { "第 \($0) 行：" } ?? ""
                throw SubscriptionFailure(position + error)
            }
        }
    }

    static func bundled(runtime: RuntimeConfig, parser: URL = Bundle.main.bundleURL
        .appending(path: "Contents/Helpers/rule-import")) -> Self {
        let node = URL(fileURLWithPath: runtime.nodePath)
        let root = URL(fileURLWithPath: runtime.projectPath, isDirectory: true)
            .deletingLastPathComponent().appending(path: "networking/local-tun")
        let fetcher = root.appending(path: "subscription-fetch.js")
        let validator = root.appending(path: "subscriptions.js")
        return Self(
            download: { request in
                let output = try run(node, [fetcher.path], input: request, limit: 12 * 1024 * 1024)
                try JSONDecoder().decode(Status.self, from: output).check()
                let result = try JSONDecoder().decode(SubscriptionDownloadResponse.self, from: output)
                if result.notModified == true && result.data == nil && request.cache != nil { return result }
                guard let data = result.data, !data.isEmpty, data.count <= sourceLimit else {
                    throw SubscriptionFailure("订阅为空或大小超限。")
                }
                return result
            },
            parse: { bytes, format, behavior in
                let output = try run(parser, [], input: Input(data: bytes, format: format, behavior: behavior),
                                     limit: 32 * 1024 * 1024)
                try JSONDecoder().decode(Status.self, from: output).check()
                return try JSONDecoder().decode(ImportedRules.self, from: output)
            },
            validate: { snapshot, targets in
                let bytes = try run(node, [validator.path, "--validate"],
                                    input: Validation(snapshot: snapshot, targets: targets.sorted()),
                                    limit: 4096, validation: true)
                let result = try JSONDecoder().decode(Status.self, from: bytes)
                try result.check()
                guard result.valid == true else { throw SubscriptionFailure("规则校验没有返回成功。") }
            }
        )
    }

    static func encode(_ object: some Encodable) throws -> Data {
        // Base64 中的斜杠不能额外转义，否则临近上限的合法文件会超过解析器的请求边界。
        let encoder = JSONEncoder()
        encoder.outputFormatting = [.withoutEscapingSlashes]
        return try encoder.encode(object)
    }

    /// 所有数据经匿名管道传递。每个工具只处理一次请求；超时和诊断输出均不写入系统配置或日志。
    private static func run(_ executable: URL, _ args: [String], input: some Encodable,
                            limit: Int, validation: Bool = false) throws -> Data {
        let request = try encode(input)
        let process = Process()
        let stdin = Pipe(), stdout = Pipe()
        process.executableURL = executable
        process.currentDirectoryURL = executable.deletingLastPathComponent()
        process.arguments = args
        process.environment = ["PATH": "/usr/bin:/bin", "LANG": "en_US.UTF-8"]
        #if arch(x86_64)
        if executable.lastPathComponent == "node" { process.environment?["NODE_OPTIONS"] = "--jitless" }
        #endif
        process.standardInput = stdin
        process.standardOutput = stdout
        process.standardError = FileHandle.nullDevice
        let writer = stdin.fileHandleForWriting
        guard fcntl(writer.fileDescriptor, F_SETNOSIGPIPE, 1) != -1 else {
            throw SubscriptionFailure("无法准备规则组件。")
        }
        do { try process.run() }
        catch { throw SubscriptionFailure("无法运行内置规则组件，请检查应用是否完整。") }
        let deadline = DispatchWorkItem {
            if process.isRunning { process.terminate() }
        }
        DispatchQueue.global(qos: .utility).asyncAfter(deadline: .now() + 40, execute: deadline)
        defer {
            deadline.cancel()
            if process.isRunning { process.terminate() }
        }
        DispatchQueue.global(qos: .utility).async {
            defer { try? writer.close() }
            try? writer.write(contentsOf: request)
        }
        var result = Data()
        let reader = stdout.fileHandleForReading
        defer { try? reader.close() }
        while let chunk = try reader.read(upToCount: 65536), !chunk.isEmpty {
            guard result.count + chunk.count <= limit else { throw SubscriptionFailure("规则结果大小超限。") }
            result.append(chunk)
        }
        process.waitUntilExit()
        guard process.terminationReason == .exit, !result.isEmpty,
              process.terminationStatus == 0 || (validation && process.terminationStatus == 1) else {
            throw SubscriptionFailure("规则组件没有正常完成，请检查输入或稍后重试。")
        }
        return result
    }

    // macOS 自身的 /var 与 /tmp 是指向 /private 的链接。只展开这两个系统别名，
    // 不对用户目录做 resolvingSymlinksInPath，以免订阅被换成指向其他文件的链接。
    static func physicalPath(_ url: URL) -> String {
        let path = url.path
        return path.hasPrefix("/var/") || path.hasPrefix("/tmp/") ? "/private" + path : path
    }

    /// 仅用户选择的本机普通文件可用作资源；目录或文件替换为链接时拒绝跟随。
    static func file(_ url: URL, limit: Int = sourceLimit) throws -> Data {
        let bad = SubscriptionFailure("请重新选择本机普通文件，不支持链接、空文件或超过限制的文件。")
        guard url.isFileURL, (url.host ?? "").isEmpty, url.query == nil, url.fragment == nil,
              url.path.hasPrefix("/"), !url.path.utf8.contains(0) else { throw bad }
        let fd = open(physicalPath(url), O_RDONLY | O_NONBLOCK | O_CLOEXEC | O_NOFOLLOW_ANY)
        guard fd >= 0 else { throw bad }
        let input = FileHandle(fileDescriptor: fd, closeOnDealloc: true)
        defer { try? input.close() }
        var before = stat(), after = stat()
        guard fstat(fd, &before) == 0, (before.st_mode & S_IFMT) == S_IFREG,
              before.st_size > 0, before.st_size <= limit,
              let data = try input.read(upToCount: Int(before.st_size)), data.count == before.st_size,
              fstat(fd, &after) == 0, before.st_size == after.st_size,
              before.st_mtimespec.tv_sec == after.st_mtimespec.tv_sec,
              before.st_mtimespec.tv_nsec == after.st_mtimespec.tv_nsec else { throw bad }
        return data
    }
}
