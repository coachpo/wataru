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
        try withConnections { child, pid, flows in
            var sweeps = 0
            let lookup = OwnerLookup(processes: { sweeps += 1; return [pid] })
            let expected = try #require(child.executableURL).resolvingSymlinksInPath().lastPathComponent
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

    @Test func restartedExecutableCannotClaimAnEarlierObservation() throws {
        var first: ProcessStamp?
        try withConnections { _, pid, _ in first = ProcessStamp.read(pid) }
        let earlier = try #require(first)
        try withConnections { _, pid, flows in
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

    @Test func intermediateProgramsDoNotBecomeSourceApps() {
        for path in ["/test/TwinFerry.app/Contents/Helpers/node", "/test/uu-client",
                     "/test/local-tun-stack", "/test/cloudflared", "/test/UURemote"] {
            let owner = Owner.identify(pid: 1, url: URL(fileURLWithPath: path), signed: nil, parent: nil)
            #expect(owner == Owner(originStatus: "forwarder"))
        }
        let helper = SignedIdentity(signingID: "local.twinferry.app.node", bundle: nil, appName: nil)
        let owner = Owner.identify(pid: 1, url: URL(fileURLWithPath: "/test/renamed"), signed: helper, parent: nil)
        #expect(owner == Owner(originStatus: "forwarder"))
    }

    @Test func browserChildReportsItsOwnSignedBundleAndVerifiedParent() throws {
        let fs = FileManager.default
        let fixture = try #require(ProcessInfo.processInfo.environment["SIMPLE_TUNNEL_FIXTURE_ROOT"])
        let root = URL(fileURLWithPath: fixture).deletingLastPathComponent().appending(path: UUID().uuidString)
        defer { try? fs.removeItem(at: root) }
        let outer = root.appending(path: "Parent.app")
        let helper = try signedFixture(outer.appending(path: "Contents/Frameworks/Child.app"), name: "Child")
        let browser = try signedFixture(outer, name: "Parent")
        try withConnections(executable: helper, parent: browser) { browser, pid, flows in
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

    private func signedFixture(_ app: URL, name: String) throws -> URL {
        let fs = FileManager.default
        let contents = app.appending(path: "Contents")
        let copy = contents.appending(path: "MacOS/" + name)
        let node = try #require(ProcessInfo.processInfo.environment["SIMPLE_TUNNEL_TEST_NODE"])
        try fs.createDirectory(at: copy.deletingLastPathComponent(), withIntermediateDirectories: true)
        try fs.copyItem(at: URL(fileURLWithPath: node).resolvingSymlinksInPath(), to: copy)
        let id = "test.twinferry." + name.lowercased()
        let plist = ["CFBundleIdentifier": id, "CFBundleExecutable": name,
                     "CFBundleName": name + " App", "CFBundlePackageType": "APPL"]
        try PropertyListEncoder().encode(plist).write(to: contents.appending(path: "Info.plist"))
        let sign = Process()
        sign.executableURL = URL(fileURLWithPath: "/usr/bin/codesign")
        sign.arguments = ["--force", "--sign", "-", "--timestamp=none", "--identifier", id, app.path]
        try sign.run()
        sign.waitUntilExit()
        try #require(sign.terminationStatus == 0)
        return copy
    }

    /// 只检查本次创建的进程和动态端口，不读取开发机上其他应用的套接字。
    private func withConnections(executable: URL? = nil, parent: URL? = nil,
                                 _ test: (Process, pid_t, [Flow]) throws -> Void) throws {
        let child = Process()
        let node = try #require(ProcessInfo.processInfo.environment["SIMPLE_TUNNEL_TEST_NODE"])
        child.executableURL = executable ?? URL(fileURLWithPath: node)
        child.arguments = ["-e", """
            const net = require('node:net');
            const servers = [], connections = [];
            async function pair(host, short) {
              const listener = net.createServer({allowHalfOpen: true}, sock => connections.push(sock));
              servers.push(listener);
              await new Promise(resolve => listener.listen(0, host, resolve));
              const sock = net.connect(listener.address().port, host);
              connections.push(sock);
              await new Promise(resolve => sock.once('connect', resolve));
              const flow = {srcIP: sock.localAddress, srcPort: sock.localPort,
                            ip: sock.remoteAddress, port: sock.remotePort};
              if (short) await new Promise(resolve => sock.end('request', resolve));
              return flow;
            }
            Promise.all(Array.from({length: 6}, (_, i) => pair(i % 2 ? '127.0.0.1' : '::1', i < 2)))
               .then(flows => console.log(JSON.stringify({ pid: process.pid, flows })));
            """]
        #if arch(x86_64)
        child.arguments?.insert("--jitless", at: 0)
        #endif
        if let parent, let executable, let arguments = child.arguments {
            child.executableURL = parent
            child.arguments = ["-e", """
                const child = require('node:child_process').spawn(process.argv[1], process.argv.slice(2),
                    { stdio: ['ignore', 'inherit', 'inherit'] });
                child.on('exit', () => process.exit());
                process.on('SIGTERM', () => child.kill());
                """, executable.path] + arguments
            #if arch(x86_64)
            child.arguments?.insert("--jitless", at: 0)
            #endif
        }
        let output = Pipe()
        child.standardOutput = output
        try child.run()
        defer {
            if child.isRunning { child.terminate() }
            child.waitUntilExit()
        }
        struct Reply: Decodable {
            let pid: pid_t
            let flows: [Flow]
        }
        var data = Data()
        while data.last != 10 {
            let chunk = output.fileHandleForReading.availableData
            try #require(!chunk.isEmpty)
            data.append(chunk)
        }
        let result = try JSONDecoder().decode(Reply.self, from: data)
        try test(child, result.pid, result.flows)
    }
}
