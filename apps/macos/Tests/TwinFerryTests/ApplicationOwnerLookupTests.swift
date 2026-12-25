import Foundation
import Testing
@testable import TwinFerry

@MainActor
@Suite(.timeLimit(.minutes(1)))
struct ApplicationOwnerLookupTests {
    private func request(_ id: String, run: String = "current", peer: String = "127.0.0.1",
                         local: String = "127.0.0.1", port: Int? = 32123) -> ApplicationOwnerRequest {
        .init(runID: run, tunnelID: id, peerHost: peer, peerPort: port, localHost: local,
              localPort: 31234, openedAtMs: 200)
    }

    @Test func onlyCompleteLoopbackTuplesReachTheHelper() async throws {
        let valid = request("mapped", peer: "::ffff:127.0.0.2")
        let source = try #require(ApplicationOwnerSocket(valid))
        #expect(source.srcIP == "127.0.0.2")
        #expect(source.ip == "127.0.0.1")
        #expect(source.srcPort == 32123 && source.port == 31234 && source.openedAtMs == 200)
        let ipv6 = request("v6", peer: "::1", local: "::1")
        #expect(ApplicationOwnerSocket(ipv6)?.srcIP == "::1")
        let bad = [
            request("missing", port: nil), request("zero", port: 0), request("large", port: 65536),
            request("external", peer: "192.0.2.1"), request("wildcard", local: "0.0.0.0"),
            request("self", port: 31234), request("mixed", local: "::1"),
            request("name", peer: "localhost"), request("duplicate"), request("duplicate"),
        ]
        let lookup = ApplicationOwnerLookup { requests in
            #expect(requests == [source])
            return [.init(process: "Test", bundle: nil, pid: 123, originStatus: "socket")]
        }
        var matches: [ApplicationOwnerKey: ApplicationOwner] = [:]
        let job = lookup.reconcile(bad + [valid]) { matches = $0 }
        await job?.value
        #expect(matches.count == 1 && matches[valid.key]?.pid == 123)
        let repeatJob = lookup.reconcile([valid]) { _ in Issue.record("重复查询") }
        #expect(repeatJob == nil)
    }

    @Test func lateAnswersCannotCrossRunsOrSurviveClosedAndReusedPorts() async {
        let first = request("id", run: "old")
        let next = request("id", run: "new")
        let survivor = request("still-alive", port: 40000)
        let started = AsyncStream<Void>.makeStream()
        let release = AsyncStream<Void>.makeStream()
        let lookup = ApplicationOwnerLookup { requests in
            let original = requests.count == 2
            if original {
                started.continuation.yield(())
                var gate = release.stream.makeAsyncIterator()
                await gate.next()
            }
            let name = original ? "Original" : "Replacement"
            return requests.map { _ in .init(process: name, bundle: nil, originStatus: "socket") }
        }
        var results: [ApplicationOwnerKey: ApplicationOwner] = [:]
        let old = lookup.reconcile([first, survivor]) { results.merge($0) { _, rhs in rhs } }
        var ready = started.stream.makeAsyncIterator()
        await ready.next()
        let new = lookup.reconcile([next, survivor]) { results.merge($0) { _, rhs in rhs } }
        release.continuation.yield(())
        await old?.value
        await new?.value
        #expect(results[first.key] == nil)
        #expect(results[survivor.key]?.process == "Original")
        #expect(results[next.key]?.process == "Replacement")

        let changed = request("id", run: "new", port: 41000)
        let closing = lookup.reconcile([changed]) { _ in Issue.record("不应补查已结束的连接") }
        lookup.reconcile([]) { _ in Issue.record("不应查询空快照") }
        await closing?.value
        #expect(closing?.isCancelled == true)
    }

    @Test func connectionGoneBeforeTheQueuedLookupDoesNotTriggerInspection() async {
        let lookup = ApplicationOwnerLookup { _ in
            Issue.record("不应查询已消失的连接")
            return []
        }
        let task = lookup.reconcile([request("gone")]) { _ in Issue.record("迟到的来源") }
        lookup.reconcile([]) { _ in Issue.record("空快照") }
        await task?.value
        #expect(task?.isCancelled == true)
    }

    @Test func missingOrStaleRepliesCannotCreateAnApplication() async {
        let lookup = ApplicationOwnerLookup { _ in
            [.init(process: "local-tun-stack", bundle: nil, originStatus: "forwarder"), nil]
        }
        let job = lookup.reconcile([request("a"), request("b", port: 31000)]) { _ in Issue.record("误认转发来源") }
        await job?.value
        let incomplete = lookup.reconcile([request("c")]) { _ in Issue.record("应答未对齐") }
        await incomplete?.value
    }

    @Test func helperReceivesNoTrackingIDsAndKeepsEmptyRepliesAligned() async throws {
        let fixture = try #require(ProcessInfo.processInfo.environment["SIMPLE_TUNNEL_FIXTURE_ROOT"])
        let file = URL(fileURLWithPath: fixture).deletingLastPathComponent().appending(path: UUID().uuidString)
        let mock = #"""
            #!/bin/sh
            while IFS= read -r line; do
              case "$line" in
                *runID*|*tunnelID*) exit 1 ;;
                *32123*) echo '{"process":"Fixture","pid":77,"signingID":"test.fixture","originStatus":"socket"}' ;;
                *) echo '{}' ;;
              esac
            done
            """#
        try Data(mock.utf8).write(to: file)
        defer { try? FileManager.default.removeItem(at: file) }
        try FileManager.default.setAttributes([.posixPermissions: 0o700], ofItemAtPath: file.path)
        let rows = [request("one"), request("two", port: 41111)].compactMap(ApplicationOwnerSocket.init)
        let replies = await ApplicationOwnerTool.lookup(rows, helper: file)
        #expect(replies == [.init(process: "Fixture", bundle: nil, pid: 77,
                                  signingID: "test.fixture", originStatus: "socket"), nil])
    }
}
