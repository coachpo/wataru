import Darwin
import Foundation
import Testing
@testable import LocalTunOwner

struct WorkerVerificationTests {
    @Test func invalidVerificationMustNotBecomeAnApplicationLookup() {
        var pipe = OwnerPipe()
        pipe.worker = nil
        pipe.lookup.processes = { Issue.record("核验不应枚举应用"); return [] }
        pipe.lookup.image = { _ in Issue.record("不应检查其他进程"); return nil }
        let fields = #""srcIP":"127.0.0.1","srcPort":50001,"ip":"127.0.0.1","port":50002,"openedAtMs":1"#
        let input = ["null", "-1", "2147483648", "false", #""1""#, "123"]
            .map { "{\"verifyPID\":\($0),\(fields)}\n" }.joined()
        #expect(pipe.accept(Data(input.utf8)) == Data(String(repeating: "{\"verified\":false}\n", count: 6).utf8))
    }

    @Test func signedWorkerMustOwnBothTheListenerAndAcceptedSocketInTheRightGeneration() throws {
        let fs = FileManager.default
        let fixture = try #require(ProcessInfo.processInfo.environment["SIMPLE_TUNNEL_FIXTURE_ROOT"])
        let node = try #require(ProcessInfo.processInfo.environment["SIMPLE_TUNNEL_TEST_NODE"])
        let dir = URL(fileURLWithPath: fixture).deletingLastPathComponent().appending(path: UUID().uuidString)
        let copy = dir.appending(path: "Fixture.app/Contents/Helpers/node")
        try fs.createDirectory(at: copy.deletingLastPathComponent(), withIntermediateDirectories: true)
        defer { try? fs.removeItem(at: dir) }
        try fs.copyItem(at: URL(fileURLWithPath: node).resolvingSymlinksInPath(), to: copy)
        let id = "local.twinferry.loopback.node"
        let sign = Process()
        sign.executableURL = URL(fileURLWithPath: "/usr/bin/codesign")
        sign.arguments = ["--force", "--sign", "-", "--timestamp=none", "--identifier", id, copy.path]
        try sign.run()
        sign.waitUntilExit()
        try #require(sign.terminationStatus == 0)
        var pipe = OwnerPipe()
        pipe.lookup.processes = { Issue.record("核验必须限定指定的进程"); return [] }
        let allowed = WorkerIdentity(node: copy, identifier: id)
        let yes = Data("{\"verified\":true}\n".utf8)
        let no = Data("{\"verified\":false}\n".utf8)
        try withWorker(copy, port: 0) { first, release in
            pipe.worker = WorkerIdentity(node: copy, identifier: "local.twinferry.app.node")
            #expect(pipe.accept(first.line()) == no)
            pipe.worker = WorkerIdentity(node: copy.deletingLastPathComponent().appending(path: "other"), identifier: id)
            #expect(pipe.accept(first.line()) == no)
            pipe.worker = allowed
            #expect(pipe.accept(first.line()) == yes)
            #expect(pipe.accept(first.line(reversed: true)) == no)
            #expect(pipe.accept(first.line(host: "127.0.0.2")) == no)
            #expect(pipe.accept(first.line(time: 1)) == no)
            // 旧进程仍存活，但另一个同路径、同签名的进程已取得原监听端口。
            try release()
            try withWorker(copy, port: first.srcPort) { next, _ in
                #expect(next.srcPort == first.srcPort)
                #expect(first.pid != next.pid)
                #expect(pipe.accept(next.line(pid: first.pid)) == no)
                #expect(pipe.accept(next.line(time: first.openedAtMs)) == no)
                #expect(pipe.accept(next.line()) == yes)
            }
        }
    }

    private struct Reply: Decodable {
        let pid: pid_t
        let srcPort: UInt16
        let port: UInt16
        let openedAtMs: UInt64

        func line(pid other: pid_t? = nil, time: UInt64? = nil, host: String = "127.0.0.1",
                  reversed: Bool = false) -> Data {
            let request = """
            {"verifyPID":\(other ?? pid),"srcIP":"\(host)","srcPort":\(reversed ? port : srcPort),"ip":"127.0.0.1","port":\(reversed ? srcPort : port),"openedAtMs":\(time ?? openedAtMs)}
            """
            return Data((request + "\n").utf8)
        }
    }

    private func withWorker(_ node: URL, port: UInt16, test: (Reply, () throws -> Void) throws -> Void) throws {
        let process = Process()
        let input = Pipe(), output = Pipe()
        process.executableURL = node
        process.standardInput = input
        process.standardOutput = output
        process.arguments = ["-e", """
            const net = require('node:net');
            const server = net.createServer(peer => {
              peer.on('error', () => {});
              peer.once('data', () => peer.write(Buffer.from([5, 0])));
            });
            server.listen(Number(process.argv[1]), '127.0.0.1', () => {
              const openedAtMs = Date.now(), srcPort = server.address().port;
              const s = net.connect(srcPort, '127.0.0.1');
              s.once('connect', () => s.write(Buffer.from([5, 1, 0])));
              s.once('data', () => console.log(JSON.stringify({pid:process.pid, srcPort, port:s.localPort, openedAtMs})));
              process.stdin.on('data', () => {
                s.resetAndDestroy();
                server.close(() => console.log('released'));
              });
            });
            """, String(port)]
        #if arch(x86_64)
        process.arguments?.insert("--jitless", at: 0)
        #endif
        try process.run()
        defer {
            if process.isRunning { process.terminate() }
            process.waitUntilExit()
        }
        let row = try JSONDecoder().decode(Reply.self, from: output.fileHandleForReading.availableData)
        try #require(row.pid == process.processIdentifier)
        try test(row) {
            try input.fileHandleForWriting.write(contentsOf: Data([10]))
            try #require(output.fileHandleForReading.availableData == Data("released\n".utf8))
            try #require(process.isRunning)
        }
    }
}
