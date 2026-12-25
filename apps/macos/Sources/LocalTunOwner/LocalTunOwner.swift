import Darwin
import Foundation

/// 来源信息只通过组件间管道传输，终端和重定向到文件时不查询应用。
@main
enum LocalTunOwner {
    static func main() {
        var pipe = OwnerPipe()
        if !isPipe(STDIN_FILENO) || !isPipe(STDOUT_FILENO) {
            pipe.lookup.processes = { [] }
            pipe.worker = nil
        }
        while let result = readBatch(&pipe) {
            do {
                if !result.isEmpty { try FileHandle.standardOutput.write(contentsOf: result) }
            } catch { return }
        }
    }

    private static func isPipe(_ fd: Int32) -> Bool {
        var details = stat()
        guard fstat(fd, &details) == 0 else { return false }
        let type = details.st_mode & S_IFMT
        return type == S_IFIFO || type == S_IFSOCK
    }

    private static func readBatch(_ pipe: inout OwnerPipe) -> Data? {
        autoreleasepool {
            let bytes = FileHandle.standardInput.availableData
            return bytes.isEmpty ? nil : pipe.accept(bytes)
        }
    }
}

struct OwnerPipe {
    var lookup = OwnerLookup()
    lazy var worker = WorkerIdentity.caller()
    private var partial = Data()

    private enum Query: Decodable {
        case owner(Flow)
        case verify(pid_t?, Flow?)

        private enum Keys: String, CodingKey { case verifyPID }
        init(from decoder: Decoder) throws {
            let fields = try decoder.container(keyedBy: Keys.self)
            // 即使 PID 是 null、超出范围或其余字段错误，也不得降级为查询应用信息。
            if fields.contains(.verifyPID) {
                self = .verify(try? fields.decode(pid_t.self, forKey: .verifyPID), try? Flow(from: decoder))
            } else {
                self = .owner(try Flow(from: decoder))
            }
        }
    }

    mutating func accept(_ bytes: Data) -> Data {
        partial.append(bytes)
        guard let end = partial.lastIndex(of: 10) else { return Data() }
        let decoder = JSONDecoder()
        let lines = partial[..<end].split(separator: 10, omittingEmptySubsequences: false)
        let queries = lines.map { try? decoder.decode(Query.self, from: $0) }
        let flows = queries.map { query -> Flow? in
            if case .owner(let flow) = query { return flow }
            return nil
        }
        partial.removeSubrange(...end)
        // 即使中间一行无效，也必须为它输出一行，不能让后续归属错位。
        var output = Data()
        let encoder = JSONEncoder()
        for (query, owner) in zip(queries, lookup.resolve(flows)) {
            if case .verify(let pid, let flow) = query {
                let accepted = lookup.verify(pid, flow: flow, expected: worker)
                output.append(Data((accepted ? #"{"verified":true}"# : #"{"verified":false}"#).utf8))
            } else {
                output.append((try? encoder.encode(owner)) ?? Data("{}".utf8))
            }
            output.append(10)
        }
        return output
    }
}
