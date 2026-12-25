import Foundation
import LocalTunIPC

@main
enum Daemon {
    static func main() throws {
        let args = CommandLine.arguments
        guard geteuid() == 0, args.count == 4, let uid = uid_t(args[1]), uid != 0,
              TunSignature.applicationIDs.contains(args[2]) else { exit(EX_CONFIG) }
        let app = try TunSignature(identifier: args[2], hash: args[3])
        let listener = NSXPCListener(machServiceName: TunSignature.label)
        let delegate = TunListener(uid: uid)
        listener.delegate = delegate
        // XPC enforces the requirement before decoding each incoming call; do not identify a peer by PID.
        listener.setConnectionCodeSigningRequirement(app.requirement)
        let timer = DispatchSource.makeTimerSource()
        timer.schedule(deadline: .now() + 1, repeating: 1)
        timer.setEventHandler { delegate.leases.expire() }
        timer.resume()
        listener.resume()
        withExtendedLifetime((listener, timer, delegate)) { dispatchMain() }
    }
}
