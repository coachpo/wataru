import Foundation
import Observation

extension Configuration {
    var probeAddress: String { proxy.fixedTarget ?? probes.connect.url }

    var hasPeriodicTarget: Bool {
        proxy.isFixed ? proxy.errors["fixedTarget"] == nil : probes.connect.error(for: .connect) == nil
    }
}

/// 由入口原有的状态采样驱动。按结束时刻计时，慢请求、休眠和漏采都不积攒待补的轮次。
@MainActor @Observable
final class PeriodicProbe {
    static let intervals = [15, 30, 60, 120, 300, 600]
    static let defaultSeconds = 60

    private(set) var result: ProbeController?
    private(set) var isLatest = false
    @ObservationIgnored private(set) var task: Task<Void, Never>?
    private let now: () -> ContinuousClock.Instant
    @ObservationIgnored private var lastCheck: ContinuousClock.Instant?
    @ObservationIgnored private var failures = 0

    init(now: @escaping () -> ContinuousClock.Instant = { .now }) {
        self.now = now
    }

    func reset() {
        task?.cancel()
        result = nil
        isLatest = false
        lastCheck = nil
        failures = 0
    }

    /// 手动检查优先，但仍可回看上一次定时检查和对应的日志。
    func postpone() {
        task?.cancel()
        isLatest = false
        lastCheck = now()
        failures = 0
    }

    func checkIfDue(every seconds: Int, config: Configuration, run: @escaping ProbeRunner) {
        guard task == nil else { return }
        if let lastCheck {
            let delays = ProbeController.retryDelays
            let delay = failures > 0 && failures <= delays.count ? delays[failures - 1] : seconds
            guard now() >= lastCheck + .seconds(delay) else { return }
        }
        let request: ProbeRequest
        if config.proxy.isFixed {
            guard config.hasPeriodicTarget else { return }
            request = .fixed
        } else {
            guard let quick = ProbeRequest(ProbeOptions(connect: config.probes.connect)) else { return }
            request = quick
        }
        task = Task { [weak self] in
            let check = await ProbeController.measure(request, run: run)
            guard let self else { return }
            task = nil
            guard !Task.isCancelled, !check.cancelled else { return }
            result = check
            isLatest = true
            lastCheck = now()
            failures = check.canRetry ? failures + 1 : 0
        }
    }
}
