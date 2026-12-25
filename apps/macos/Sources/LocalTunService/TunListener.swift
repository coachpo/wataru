import Foundation
import LocalTunIPC

final class TunListener: NSObject, NSXPCListenerDelegate {
    private let uid: uid_t
    let leases: LeaseRegistry

    init(uid: uid_t, leases: LeaseRegistry = LeaseRegistry()) {
        self.uid = uid
        self.leases = leases
    }

    func listener(_ listener: NSXPCListener, shouldAcceptNewConnection peer: NSXPCConnection) -> Bool {
        guard peer.effectiveUserIdentifier == uid else { return false }
        let endpoint = LeaseEndpoint(registry: leases)
        peer.exportedInterface = NSXPCInterface(with: TunControl.self)
        peer.exportedObject = endpoint
        peer.invalidationHandler = { endpoint.close() }
        peer.interruptionHandler = { endpoint.close() }
        peer.resume()
        return true
    }
}
