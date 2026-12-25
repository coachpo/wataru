import Darwin
import Foundation
import Testing
@testable import LocalTunOwner

struct OwnerLookupTests {
    @Test func malformedAndIncompleteRequestsCannotTriggerALookup() {
        var pipe = OwnerPipe()
        pipe.lookup.processes = { Issue.record("无效请求不应枚举应用"); return [] }
        for line in [
            "not JSON", "{}",
            #"{"srcIP":"::1","srcPort":0,"ip":"::1","port":443}"#,
            #"{"srcIP":"127.0.0.1","srcPort":90,"ip":"::1","port":80}"#,
            #"{"srcIP":"127.0.0.1","srcPort":90,"ip":"example.test","port":80}"#,
            #"{"srcIP":"127.0.0.1","srcPort":90,"ip":"127.0.0.1\u0000x","port":80}"#,
            #"{"srcIP":"::1","srcPort":90,"ip":"::1","port":65536}"#,
        ] {
            #expect(pipe.accept(Data((line + "\n").utf8)) == Data("{}\n".utf8))
        }
    }

    @Test func concurrentLoopbackClientsRequireExactTuplesAndLiveOwnership() throws {
        try SignedFixture.run { fixture in
            try withConnections(fixture.program) { child, pid, flows in
                var sweeps = 0
                let lookup = OwnerLookup(processes: { sweeps += 1; return [pid] })
                let expected = fixture.program.lastPathComponent
                #expect(flows.count == 6)
                #expect(Set(flows.map(\.ip)) == ["127.0.0.1", "::1"])
                #expect(lookup.resolve(flows).map(\.process) == Array(repeating: expected, count: 6))
                #expect(sweeps == 1)
                for flow in flows {
                    let other = Flow(srcIP: flow.srcIP, srcPort: flow.srcPort,
                                     ip: flow.ip == "::1" ? "::2" : "127.0.0.2", port: flow.port)
                    let wrongPort = Flow(srcIP: flow.srcIP, srcPort: flow.srcPort, ip: flow.ip, port: flow.port &+ 1)
                    #expect(lookup.resolve([other, wrongPort]) == [.unknown, .unknown])
                }
                let flow = try #require(flows.first)
                let ambiguous = OwnerLookup(processes: { [pid, pid] })
                #expect(ambiguous.resolve([flow]) == [.unknown])

                var stale = flow
                stale.openedAtMs = 1
                #expect(lookup.resolve([stale]) == [.unknown])

                var reads = 0
                let reused = OwnerLookup(processes: { [pid] }, image: { _ in
                    reads += 1
                    return ProcessStamp(executable: URL(fileURLWithPath: "/test/Browser"), parent: 1,
                                        startMicros: UInt64(reads))
                }, signature: { _, _ in nil })
                #expect(reused.resolve([flow]) == [.unknown])

                let closing = OwnerLookup(processes: { [pid] }, signature: { _, _ in
                    child.terminate()
                    child.waitUntilExit()
                    return nil
                })
                #expect(closing.resolve([flow]) == [.unknown])
                #expect(!child.isRunning)
                #expect(lookup.resolve([flow]) == [.unknown])
            }
        }
    }

    @Test func restartedExecutableCannotClaimAnEarlierObservation() throws {
        try SignedFixture.run { fixture in
            var first: ProcessStamp?
            try withConnections(fixture.program) { _, pid, _ in first = ProcessStamp.read(pid) }
            let earlier = try #require(first)
            try withConnections(fixture.program) { _, pid, flows in
                let current = try #require(ProcessStamp.read(pid))
                #expect(current.executable == earlier.executable)
                #expect(current.startMicros > earlier.startMicros)
                let lookup = OwnerLookup(processes: { [pid] })
                let live = try #require(flows.first)
                // 即使来迟的旧记录恰好使用了与新连接完全相同的本地和远端端口，也不能认领。
                var stale = live
                stale.openedAtMs = earlier.startMicros / 1000
                let owners = lookup.resolve([stale, live])
                #expect(owners.first == .unknown)
                #expect(owners.last?.pid == pid)
            }
        }
    }

    @Test func intermediateProgramsDoNotBecomeSourceApps() {
        // 升级应用后仍在运行的 1.0.0 后台，内核是包内的 node。
        for path in ["/test/twinferry-core", "/test/TwinFerry.app/Contents/Helpers/node", "/test/uu-client",
                     "/test/cloudflared", "/test/UURemote"] {
            let owner = Owner.identify(pid: 1, url: URL(fileURLWithPath: path), signed: nil, parent: nil)
            #expect(owner == Owner(originStatus: "forwarder"))
        }
        for id in ["local.twinferry.app.twinferry-core", "local.twinferry.loopback.twinferry-core",
                   "local.twinferry.app.node", "local.twinferry.app.local-tun-stack"] {
            let helper = SignedIdentity(signingID: id, bundle: nil, appName: nil)
            let owner = Owner.identify(pid: 1, url: URL(fileURLWithPath: "/test/renamed"), signed: helper, parent: nil)
            #expect(owner == Owner(originStatus: "forwarder"))
        }
        // 普通 Node 应用仍是来源应用。
        let other = Owner.identify(pid: 1, url: URL(fileURLWithPath: "/test/bin/node"), signed: nil, parent: nil)
        #expect(other.process == "node" && other.originStatus == "socket")
    }

    @Test func browserChildReportsItsOwnSignedBundleAndVerifiedParent() throws {
        try SignedFixture.run { fixture in
            let helper = try application("Parent.app/Contents/Frameworks/Child.app", name: "Child", in: fixture)
            let browser = try application("Parent.app", name: "Parent", in: fixture)
            try withConnections(helper, parent: browser) { browser, pid, flows in
                var pipe = OwnerPipe()
                pipe.lookup.processes = { [browser.processIdentifier, pid] }
                let flow = try #require(flows.first)
                let line = """
                    {"srcIP":"\(flow.srcIP)","srcPort":\(flow.srcPort),"ip":"\(flow.ip)","port":\(flow.port)}
                    """
                #expect(pipe.accept(Data(line.prefix(8).utf8)).isEmpty)
                let result = pipe.accept(Data("\(line.dropFirst(8))\n{}\n\(line)\n".utf8))
                let replies = try result.split(separator: 10).map {
                    try JSONDecoder().decode(Owner.self, from: $0)
                }
                let child = Owner(process: "Child", bundle: "test.twinferry.child", pid: pid,
                                  processPath: helper.path, signingID: "test.twinferry.child",
                                  appName: "Child App", parentBundle: "test.twinferry.parent", originStatus: "socket")
                #expect(replies == [child, .unknown, child])
                pipe.lookup.processes = { [pid] }
                #expect(pipe.lookup.resolve([flow]).first?.parentBundle == nil)
            }
        }
    }

    private func application(_ path: String, name: String, in fixture: SignedFixture) throws -> URL {
        let id = "test.twinferry." + name.lowercased()
        let app = fixture.root.appending(path: path)
        let contents = app.appending(path: "Contents")
        try FileManager.default.createDirectory(at: contents, withIntermediateDirectories: true)
        let plist = ["CFBundleIdentifier": id, "CFBundleExecutable": name,
                     "CFBundleName": name + " App", "CFBundlePackageType": "APPL"]
        try PropertyListEncoder().encode(plist).write(to: contents.appending(path: "Info.plist"))
        return try fixture.install(path + "/Contents/MacOS/" + name, identifier: id, signing: app)
    }

    /// 只检查本次创建的进程和动态端口，不读取开发机上其他应用的套接字。给出 `parent` 时由它启动 `program`。
    private func withConnections(_ program: URL, parent: URL? = nil,
                                 _ test: (Process, pid_t, [Flow]) throws -> Void) throws {
        struct Reply: Decodable {
            let pid: pid_t
            let flows: [Flow]
        }
        var arguments = ["browser", "connect"]
        if parent != nil { arguments = ["browser", "spawn", program.path, program.path] + arguments }
        try SignedFixture.launch(parent ?? program, arguments) { child, _, output in
            let reply = try JSONDecoder().decode(Reply.self, from: SignedFixture.line(from: output))
            try test(child, reply.pid, reply.flows)
        }
    }
}
