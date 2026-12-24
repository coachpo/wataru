import Foundation
import NetworkExtension
import os

enum ProviderDiagnostics {
    private static let log = Logger(subsystem: "local.twinferry.network", category: "provider")

    static func failure(_ stage: String, _ error: Error) {
        let native = error as NSError
        let reason = (error as? BridgeFailure)?.errorDescription ?? "\(native.domain):\(native.code)"
        log.error("\(stage, privacy: .public): \(reason, privacy: .public)")
    }
}

extension NETunnelProvider {
    func clearSettings() async {
        do { try await setTunnelNetworkSettings(nil) }
        catch { ProviderDiagnostics.failure("清除接管设置", error) }
    }
}

/// Stop must rendezvous with an in-flight start before clearing the network
/// settings. Otherwise a late completion can reinstall the old profile.
final class ProviderStartup: Sendable {
    private let pending = OSAllocatedUnfairLock<Task<Void, Never>?>(initialState: nil)

    // NE passes a one-shot Objective-C completion block. Never transfer its
    // untyped configuration dictionary to a task.
    private struct Reply: @unchecked Sendable {
        let complete: (Error?) -> Void
    }

    func run(_ parameters: [String: Any]?, reply: @escaping (Error?) -> Void,
             _ start: @escaping @Sendable (BridgeConfiguration) async throws -> Void) {
        do {
            let config = try BridgeConfiguration(parameters)
            let completion = Reply(complete: reply)
            pending.withLock { current in
                current = Task {
                    do {
                        try Task.checkCancellation()
                        try await start(config)
                        try Task.checkCancellation()
                        completion.complete(nil)
                    } catch { completion.complete(error) }
                }
            }
        } catch { reply(error) }
    }

    func stop() async {
        let task = pending.withLock { current in
            defer { current = nil }
            return current
        }
        task?.cancel()
        await task?.value
    }
}
