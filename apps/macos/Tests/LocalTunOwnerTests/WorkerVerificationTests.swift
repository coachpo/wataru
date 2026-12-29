import Darwin
import Foundation
import Testing
@testable import LocalTunOwner

private let yes = Data("{\"verified\":true}\n".utf8)
private let no = Data("{\"verified\":false}\n".utf8)

struct WorkerVerificationTests {
    @Test func invalidVerificationMustNotBecomeAnApplicationLookup() {
        var pipe = OwnerPipe()
        pipe.worker = nil
        pipe.lookup.processes = { Issue.record("核验不应枚举应用"); return [] }
        pipe.lookup.image = { _ in Issue.record("不应检查其他进程"); return nil }
        pipe.lookup.role = { _ in Issue.record("不应读取其他进程的角色"); return nil }
        let fields = #""srcIP":"127.0.0.1","srcPort":50001,"ip":"127.0.0.1","port":50002,"openedAtMs":1"#
        let input = ["null", "-1", "2147483648", "false", #""1""#, "123"]
            .map { "{\"verifyPID\":\($0),\(fields)}\n" }.joined()
        #expect(pipe.accept(Data(input.utf8)) == Data(String(repeating: "{\"verified\":false}\n", count: 6).utf8))
    }

    @Test func signedWorkerMustOwnBothTheListenerAndAcceptedSocketInTheRightGeneration() throws {
        try SignedFixture.run { fixture in
            let id = "local.wataru.loopback.wataru-core"
            let core = try fixture.install("Fixture.app/Contents/Helpers/wataru-core", identifier: id)
            var pipe = OwnerPipe()
            pipe.lookup.processes = { Issue.record("核验必须限定指定的进程"); return [] }
            let allowed = WorkerIdentity(core: core, identifier: id, callerIsCurrent: { true })
            try withWorker(core) { first, release in
                pipe.worker = WorkerIdentity(core: core, identifier: "local.wataru.app.wataru-core",
                                             callerIsCurrent: { true })
                #expect(pipe.accept(first.line()) == no)
                pipe.worker = WorkerIdentity(core: core.deletingLastPathComponent().appending(path: "other"),
                                             identifier: id, callerIsCurrent: { true })
                #expect(pipe.accept(first.line()) == no)
                pipe.worker = allowed
                #expect(pipe.accept(first.line()) == yes)
                #expect(pipe.accept(first.line(reversed: true)) == no)
                #expect(pipe.accept(first.line(host: "127.0.0.2")) == no)
                #expect(pipe.accept(first.line(time: 1)) == no)
                // 旧进程仍存活，但另一个同路径、同签名的进程已取得原监听端口。
                try release()
                #expect(pipe.accept(first.line()) == no)
                try withWorker(core, port: first.srcPort) { next, _ in
                    #expect(next.srcPort == first.srcPort)
                    #expect(first.pid != next.pid)
                    #expect(pipe.accept(next.line(pid: first.pid)) == no)
                    #expect(pipe.accept(next.line(time: first.openedAtMs)) == no)
                    #expect(pipe.accept(next.line()) == yes)
                }
            }
        }
    }

    /// 出口、监管者和本地 TUN 都是同一个签名文件，只有入口角色可以得到目标。
    @Test func otherRolesOfTheSameSignedCoreAreNotEntries() throws {
        try SignedFixture.run { fixture in
            let id = "local.wataru.loopback.wataru-core"
            let core = try fixture.install("Fixture.app/Contents/Helpers/wataru-core", identifier: id)
            var pipe = OwnerPipe()
            pipe.worker = WorkerIdentity(core: core, identifier: id, callerIsCurrent: { true })
            for role in ["server", "supervise", "local-tun", "Client", ""] {
                try withWorker(core, role: role) { worker, _ in
                    #expect(pipe.accept(worker.line()) == no, "\(role)")
                    pipe.lookup.role = { _ in .client }
                    #expect(pipe.accept(worker.line()) == yes, "\(role)")
                    pipe.lookup.role = ProcessRole.read
                }
            }
        }
    }

    @Test func rolesComeFromTheArgumentsRecordedByTheSystem() throws {
        try SignedFixture.run { fixture in
            let program = fixture.program
            let cases: [([String], ProcessRole?)] = [
                (["client"], .client), (["client", "--port", "0"], .client), (["local-tun"], .localTun),
                ([], nil), ([""], nil), (["", "client"], nil), (["server"], nil), (["server", "client"], nil),
                (["clients"], nil), (["--client"], nil),
                // 替身代为启动，可以另外给出第 0 个参数。它为空时，后面的参数不能依次前移。
                (["host", "spawn", program.path, program.path, "client"], .client),
                (["host", "spawn", program.path, "", "server", "client"], nil),
            ]
            for (arguments, expected) in cases {
                try SignedFixture.launch(program, arguments) { _, _, output in
                    let started = try JSONDecoder().decode(Started.self, from: SignedFixture.line(from: output))
                    #expect(ProcessRole.read(started.pid) == expected, "\(arguments)")
                }
            }
        }
    }

    /// 核验工具由真实的签名父进程启动。只有同一个应用包里以本地 TUN 角色运行的内核能得到肯定答复。
    @Test func onlyTheLocalTunCoreOfTheSameApplicationIsAnswered() throws {
        try SignedFixture.run { fixture in
            let core = "local.wataru.loopback.wataru-core", tool = "local.wataru.loopback.LocalTunOwner"
            let app = try Helpers(core: core, tool: tool, in: fixture)
            let other = try Helpers(core: core, tool: tool, in: fixture)
            try withWorker(app.core) { worker, _ in
                let answer = try app.ask(worker)
                #expect(answer == yes)
                for role in ["client", "server", "supervise", ""] {
                    #expect(try app.ask(worker, role: role) == no, "\(role)")
                }
                // 由其他程序启动，或者与内核之间隔着另一个进程。
                #expect(try reply(from: app.tool, [], to: worker) == no)
                let nested = ["local-tun", "spawn", "/bin/sh", "sh", "-c", "'\(app.tool.path)'; exit $?"]
                #expect(try reply(from: app.core, nested, to: worker) == no)
                // 启动者有同样的角色和签名，但属于另一个应用包。
                #expect(try app.ask(worker, from: other.core) == no)
            }
            for (core, tool, expected) in [
                ("local.wataru.app.wataru-core", "local.wataru.app.LocalTunOwner", yes),
                ("local.wataru.app.wataru-core", "local.wataru.loopback.LocalTunOwner", no),
                ("test.wataru-core", "local.wataru.loopback.LocalTunOwner", no),
                ("test.wataru-core", "test.LocalTunOwner", no),
            ] {
                let app = try Helpers(core: core, tool: tool, in: fixture)
                try withWorker(app.core) { worker, _ in
                    let answer = try app.ask(worker)
                    #expect(answer == expected, "\(core) \(tool)")
                }
            }
        }
    }

    /// 控制台退出后内核会被系统收养，它在收尾期间也不再得到肯定答复。
    @Test func anOrphanedCoreIsNotAnswered() throws {
        try SignedFixture.run { fixture in
            let app = try Helpers(core: "local.wataru.loopback.wataru-core",
                                  tool: "local.wataru.loopback.LocalTunOwner", in: fixture)
            let detach = #"exec 3<&0; "$0" local-tun spawn "$1" "$1" <&3 & exec 3<&-"#
            let console = URL(fileURLWithPath: "/bin/sh")
            try withWorker(app.core) { worker, _ in
                try SignedFixture.launch(console, ["-c", detach, app.core.path, app.tool.path]) { console, input, output in
                    console.waitUntilExit()
                    try input.write(contentsOf: worker.line())
                    #expect(try SignedFixture.line(from: output) == no)
                }
            }
        }
    }

    @Test func anOpenPipeLosesItsAuthorityWhenTheConsoleExits() throws {
        try SignedFixture.run { fixture in
            let app = try Helpers(core: "local.wataru.loopback.wataru-core",
                                  tool: "local.wataru.loopback.LocalTunOwner", in: fixture)
            let arguments = ["console", "spawn", app.core.path, app.core.path,
                             "local-tun", "spawn", app.tool.path, app.tool.path]
            try withWorker(app.core) { worker, _ in
                try SignedFixture.launch(fixture.program, arguments) { console, input, output in
                    let request = worker.line()
                    try input.write(contentsOf: request)
                    try #require(SignedFixture.line(from: output) == yes)
                    // 替身会向子进程转发 SIGTERM。只结束控制台，保留原内核、助手和管道。
                    try #require(kill(console.processIdentifier, SIGKILL) == 0)
                    console.waitUntilExit()
                    try input.write(contentsOf: request)
                    try input.close()
                    #expect(try output.readToEnd() == no)
                }
            }
        }
    }

    /// 一个应用包里的内核替身和真实的核验工具。
    private struct Helpers {
        let core: URL
        let tool: URL

        init(core: String, tool: String, in fixture: SignedFixture) throws {
            let folder = UUID().uuidString + ".app/Contents/Helpers/"
            self.core = try fixture.install(folder + "wataru-core", identifier: core)
            self.tool = try fixture.install(folder + "LocalTunOwner", identifier: tool, from: SignedFixture.ownerTool)
        }

        /// 由内核以 `role` 启动核验工具，返回它对一次核验的答复。
        func ask(_ worker: Worker, role: String = "local-tun", from parent: URL? = nil) throws -> Data {
            try reply(from: parent ?? core, [role, "spawn", tool.path, tool.path], to: worker)
        }
    }

    private struct Started: Decodable { let pid: pid_t }

    private func withWorker(_ core: URL, role: String = "client", port: UInt16 = 0,
                            test: (Worker, () throws -> Void) throws -> Void) throws {
        try SignedFixture.launch(core, [role, "serve", String(port)]) { process, input, output in
            let worker = try JSONDecoder().decode(Worker.self, from: SignedFixture.line(from: output))
            try #require(worker.pid == process.processIdentifier)
            try test(worker) {
                try input.write(contentsOf: Data([10]))
                try #require(SignedFixture.line(from: output) == Data("released\n".utf8))
                try #require(process.isRunning)
            }
        }
    }
}

/// 启动程序，向它的标准输入提出一次核验，返回全部输出。
private func reply(from program: URL, _ arguments: [String], to worker: Worker) throws -> Data {
    var answer = Data()
    try SignedFixture.launch(program, arguments) { process, input, output in
        try input.write(contentsOf: worker.line())
        try input.close()
        answer = try output.readToEnd() ?? Data()
        process.waitUntilExit()
        #expect(process.terminationStatus == 0)
    }
    return answer
}

private struct Worker: Decodable {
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
