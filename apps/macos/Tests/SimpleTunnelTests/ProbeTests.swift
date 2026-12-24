import Foundation
import Observation
import Testing
@testable import SimpleTunnel

@MainActor
@Suite(.timeLimit(.minutes(1)))
struct ProbeTests {
    private var quick: ProbeOptions {
        ProbeOptions(connect: ProbeTarget(url: "https://target.test/private", expectedText: "fixture-body"))
    }

    private func waitForResult(_ probe: ProbeController) async {
        while probe.isRunning {
            await withCheckedContinuation { waiter in
                withObservationTracking {
                    _ = probe.isRunning
                } onChange: {
                    waiter.resume()
                }
            }
        }
    }

    private func result(_ request: ProbeRequest, _ item: ProbeRequest.Item,
                        error: ProbeStage? = nil, code: String? = nil) -> ProbeProgress {
        ProbeProgress(probeID: request.probeID, caseID: item.caseID, protocol: item.protocol,
                      stage: error ?? .response, outcome: error == nil ? .succeeded : .failed, code: code,
                      resultByte: error == .target ? 4 : nil, httpStatus: error == nil ? 200 : nil,
                      elapsedMs: 42, finishedAt: "2026-01-01T10:00:00.123Z", retryable: code == "ECONNREFUSED")
    }

    @Test func onlyUserConfiguredRequestsAndValidProtocols() throws {
        #expect(ProbeRequest(ProbeOptions()) == nil)
        for url in ["https://user:pass@target.test/", "http://target.test", "file:///tmp/test", "https://",
                    "https://target.test:0/", "https://target.test:65536/", "https://target.test/a b"] {
            #expect(ProbeTarget(url: url).error(for: .connect) != nil)
        }
        let target = ProbeTarget(url: "https://[::1]:443/a?q=x@y")
        #expect(target.error(for: .connect) == nil)
        #expect(target.error(for: .socks) == nil)
        #expect(target.error(for: .http) != nil)
        for status in ["199", "600", "+200", "", "2xx"] {
            #expect(ProbeTarget(url: target.url, expectedStatus: status).error(for: .connect) != nil)
        }
        let request = try #require(ProbeRequest(quick))
        #expect(request.cases.map(\.protocol) == [.connect])
        #expect(request.deadlineMs == 75_000)
        let data = try JSONEncoder().encode(request)
        let json = try #require(try JSONSerialization.jsonObject(with: data) as? [String: Any])
        let first = try #require((json["cases"] as? [[String: Any]])?.first)
        #expect(first["protocol"] as? String == "CONNECT")
        #expect(first["expectedStatus"] as? Int == 200)
        #expect(first["expectedText"] as? String == "fixture-body")
    }

    @Test func fullCheckPreservesFailureAndSelectsItsExactLogKey() async {
        let probe = ProbeController()
        var options = quick
        options.mode = .full
        options.socks.url = "https://target.test"
        #expect(ProbeRequest(options) == nil)
        options.http.url = "http://target.test"
        probe.start(options: options) { request, update in
            #expect(request.cases.map(\.protocol) == [.socks, .http, .connect])
            let results = request.cases.map { item in
                item.protocol == .http ? result(request, item, error: .target, code: "ERR_TARGET") : result(request, item)
            }
            results.forEach(update)
            #expect(probe.passed == nil)
            return ProbeResponse(probeID: request.probeID, results: results)
        }
        await waitForResult(probe)
        #expect(probe.passed == false)
        #expect(probe.passedCount == 2)
        #expect(probe.selectedID == probe.request?.cases[1].caseID)
        #expect(probe.failure?.probeID == probe.request?.probeID)
        #expect(probe.detail == "目标主机不可达")
        #expect(probe.status(at: .authentication) == .passed)
        #expect(probe.status(at: .target) == .failed)
        #expect(probe.status(at: .response) == .pending)
        #expect(probe.durationText == "126 ms")
        #expect(probe.report.contains("RESULT 0x04"))
        #expect(probe.report.contains("2026-01-01T10:00:00.123Z"))
        #expect(!probe.report.contains("target.test"))
        #expect(!probe.report.contains("fixture-body"))
        #expect(!probe.canReview)
        probe.selectedID = probe.request?.cases.last?.caseID
        #expect(probe.status(at: .response) == .passed)
        #expect(probe.passed == false)
    }

    @Test func fixedCheckSendsNoProxyOrHTTPOptionsAndStopsAtOpenResult() async throws {
        let probe = ProbeController()
        probe.startFixed { request, _ in
            let data = try JSONEncoder().encode(request)
            let json = try #require(try JSONSerialization.jsonObject(with: data) as? [String: Any])
            #expect(json["mode"] as? String == "fixed")
            let cases = try #require(json["cases"] as? [[String: String]])
            #expect(cases == [["caseID": "fixed", "protocol": "TCP"]])
            let result = ProbeProgress(probeID: request.probeID, caseID: "fixed", protocol: .tcp,
                                       stage: .target, outcome: .succeeded)
            return ProbeResponse(probeID: request.probeID, results: [result])
        }
        await waitForResult(probe)
        #expect(probe.passed == true)
        #expect(ProbeStage.steps(fixed: true) == [.local, .transport, .authentication, .target])
        #expect(probe.status(at: .target) == .passed)
        #expect(probe.status(at: .response) == .pending)
        #expect(!probe.report.contains("HTTP"))
        probe.startFixed { request, _ in
            let wrong = ProbeProgress(probeID: request.probeID, caseID: "fixed", protocol: .tcp,
                                       stage: .transport, outcome: .succeeded)
            return ProbeResponse(probeID: request.probeID, results: [wrong])
        }
        await waitForResult(probe)
        #expect(probe.passed == false)
        #expect(probe.status(at: .transport) == .unknown)
        #expect(!probe.report.contains("succeeded"))
        probe.startFixed { request, update in
            update(ProbeProgress(probeID: request.probeID, caseID: "fixed", protocol: .tcp, stage: .target))
            throw DesktopError.offline
        }
        await waitForResult(probe)
        #expect(probe.status(at: .transport) == .unknown)
        #expect(probe.status(at: .target) == .unknown)
    }

    @Test func fixedFailureRepairsRouteOrEntryRatherThanProbeURL() {
        let denied = ProbeProgress(probeID: "p", caseID: "fixed", protocol: .tcp,
                                   stage: .target, outcome: .failed, resultByte: 2)
        #expect(denied.finding?.repair == .proxy)
        #expect(denied.reportLine.contains("RESULT 0x02"))
        let loop = ProbeProgress(probeID: "p", caseID: "fixed", protocol: .tcp,
                                 stage: .transport, outcome: .failed, code: "ERR_SELF")
        #expect(loop.finding?.repair == .route)
        #expect(loop.reportLine.contains("ERR_SELF"))
    }

    @Test func outerSessionFailuresAreSeparateFromTLSAndOnlyTemporaryOnesAreRetried() async {
        let probe = ProbeController()
        func check(_ problem: UUProblem, retryable: Bool) async {
            probe.start(options: quick) { request, _ in
                var failure = result(request, request.cases[0], error: .uu, code: problem.rawValue)
                failure.retryable = retryable
                return ProbeResponse(probeID: request.probeID, results: [failure])
            }
            await waitForResult(probe)
        }
        await check(.sessionLost, retryable: true)
        #expect(probe.detail == "UU 会话已中断" && probe.canReview)
        #expect(probe.status(at: .local) == .passed)
        #expect(probe.status(at: .uu) == .failed)
        #expect(probe.status(at: .transport) == .pending)
        await check(.loginExpired, retryable: false)
        #expect(probe.repair == .account && !probe.canReview)
        #expect(probe.report.contains("CONNECT · UU · failed") && probe.report.contains("ERR_UU_LOGIN_EXPIRED"))
        await check(.targetRefused, retryable: true)
        #expect(probe.repair == .route && probe.canReview)
        #expect(ProbeStage.steps(fixed: false, managed: true) == ProbeStage.allCases)
        #expect(!ProbeStage.steps(fixed: false).contains(.uu) && !ProbeStage.steps(fixed: true).contains(.uu))
    }

    @Test func certificateAttributionAndRedaction() throws {
        let request = try #require(ProbeRequest(quick))
        var failure = result(request, request.cases[0], error: .transport, code: "ERR_TLS_CERT_ALTNAME_INVALID")
        #expect(failure.finding?.repair == .identity)
        #expect(failure.finding?.title == "证书名称不匹配")
        failure = result(request, request.cases[0], error: .response, code: "ERR_TLS_CERT_ALTNAME_INVALID")
        #expect(failure.finding?.repair == .target)
        failure.code = "PRIVATE_FILE"
        #expect(!failure.reportLine.contains("PRIVATE_FILE"))
    }

    @Test func partialResultsDoNotPassOrChangeTheUsersSelection() async {
        let probe = ProbeController()
        var options = quick
        options.mode = .full
        options.socks.url = "https://target.test"
        options.http.url = "http://target.test"
        probe.start(options: options) { request, update in
            let first = result(request, request.cases[0])
            update(first)
            probe.selectedID = first.caseID
            let second = result(request, request.cases[1])
            update(second)
            return ProbeResponse(probeID: request.probeID, results: [first, second])
        }
        await waitForResult(probe)
        #expect(probe.passed == false)
        #expect(probe.summary == "检查结果不可用")
        #expect(probe.selectedItem?.protocol == .socks)
        #expect(probe.passedCount == 2)
        #expect(!probe.canReview)
    }

    @Test func lateProgressCannotInvalidateReplacementCheck() async {
        let probe = ProbeController()
        let (entered, signal) = AsyncStream.makeStream(of: Void.self)
        var release: CheckedContinuation<Void, Never>?
        probe.start(options: quick) { request, update in
            update(ProbeProgress(probeID: request.probeID, caseID: request.cases[0].id,
                                 protocol: .connect, stage: .authentication))
            await withCheckedContinuation { suspended in
                release = suspended
                signal.yield()
            }
            let failure = result(request, request.cases[0], error: .authentication)
            update(failure)
            signal.finish()
            return ProbeResponse(probeID: request.probeID, results: [failure])
        }
        var events = entered.makeAsyncIterator()
        await events.next()
        #expect(probe.status(at: .authentication) == .checking)
        probe.start(options: quick) { _, _ in Issue.record("重复检查"); throw CancellationError() }
        probe.cancel()
        #expect(probe.status(at: .authentication) == .cancelled)
        #expect(probe.status(at: .target) == .pending)
        probe.start(options: quick) { request, _ in
            release?.resume()
            return ProbeResponse(probeID: request.probeID, results: [result(request, request.cases[0])])
        }
        await waitForResult(probe)
        await events.next()
        #expect(probe.passed == true)
        probe.invalidate()
        #expect(probe.request == nil)
        #expect(probe.passed == nil)
        #expect(probe.summary == "需重新检查")
    }

    @Test func automaticReviewIsOptInBoundedAndUsesFreshRequestIDs() async {
        let (events, clock) = AsyncStream.makeStream(of: Void.self)
        let probe = ProbeController(tick: { clock.yield() })
        var ids = Set<String>()
        let fail: ProbeRunner = { request, _ in
            #expect(ids.insert(request.probeID).inserted)
            let failure = result(request, request.cases[0], error: .transport, code: "ECONNREFUSED")
            return ProbeResponse(probeID: request.probeID, results: [failure])
        }
        probe.start(options: quick, run: fail)
        await waitForResult(probe)
        #expect(ids.count == 1)
        #expect(probe.canReview)
        probe.startAutomaticReview(run: fail)
        #expect(probe.remainingSeconds == 2)
        await waitForResult(probe)
        clock.finish()
        var ticks = 0
        for await _ in events { ticks += 1 }
        #expect(ticks == 17)
        #expect(ids.count == 4)
        #expect(!probe.canReview)
        #expect(probe.passed == false)
    }

    @Test func retryCanBeStoppedAndNeverContinuesAfterAuthFailure() async {
        let probe = ProbeController(tick: {})
        let fail: ProbeRunner = { request, _ in
            let failure = result(request, request.cases[0], error: .transport, code: "ECONNREFUSED")
            return ProbeResponse(probeID: request.probeID, results: [failure])
        }
        probe.start(options: quick, run: fail)
        await waitForResult(probe)
        probe.startAutomaticReview { _, _ in Issue.record("已取消复检"); throw CancellationError() }
        probe.cancel()
        #expect(probe.cancelled)
        probe.start(options: quick, run: fail)
        await waitForResult(probe)
        probe.startAutomaticReview { request, _ in
            let failure = result(request, request.cases[0], error: .authentication, code: "ERR_TUNNEL_AUTH")
            return ProbeResponse(probeID: request.probeID, results: [failure])
        }
        await waitForResult(probe)
        #expect(probe.retryAttempt == 1)
        #expect(probe.repair == .identity)
        #expect(!probe.canReview)
    }
}
