import Foundation
import LocalTunIPC

/// Exercise the real XPC interfaces without bootstrapping a daemon or opening a system device.
private final class SimulatedDevice: NetworkResources {
    let pipe = Pipe()
    let released = DispatchSemaphore(value: 0)
    var fd: Int32 { pipe.fileHandleForReading.fileDescriptor }
    let name = "test"
    func check(_ plan: NetworkPlan, active: Bool) throws {}
    func configureInterface() throws {}
    func addRoute(_ arguments: [String]) throws {}
    func publishDNS(_ domains: [String]) throws {}
    func close() { released.signal() }
}

@main
enum TunPeer {
    private static func connect(
        to listener: NSXPCListener, expecting service: TunSignature
    ) -> TunChannel {
        TunChannel(NSXPCConnection(listenerEndpoint: listener.endpoint), expectedService: service)
    }

    private static func reject(_ peer: TunChannel) throws {
        defer { peer.invalidate() }
        do { _ = try peer.send(.status) }
        catch is TunServiceError { return }
        throw TunServiceError("错误的身份不应能连接。")
    }

    private static func checkInstallRecord(_ plan: ServiceInstallation, helper: TunSignature) throws {
        func encode(_ record: [String: Any]) throws -> Data {
            try PropertyListSerialization.data(fromPropertyList: record, format: .xml, options: 0)
        }
        let valid = try encode(plan.manifest)
        let wrong = try TunSignature(identifier: helper.identifier, hash: String(repeating: "0", count: 40))
        guard try plan.matches(receipt: valid, installed: helper),
              try !plan.matches(receipt: valid, installed: wrong),
              let arguments = plan.manifest["ProgramArguments"] as? [String] else { exit(EXIT_FAILURE) }
        for index in arguments.indices {
            var changed = plan.manifest
            var args = arguments
            args[index] += "1"
            changed["ProgramArguments"] = args
            guard try !plan.matches(receipt: encode(changed), installed: helper) else { exit(EXIT_FAILURE) }
        }
        var extra = plan.manifest
        extra["RunAtLoad"] = true
        guard try !plan.matches(receipt: encode(extra), installed: helper) else { exit(EXIT_FAILURE) }
    }

    private static func checkSyntax(_ command: String) throws {
        // Parse only. No installation, AppleScript, registration or administrative action.
        let parser = Process()
        parser.executableURL = URL(fileURLWithPath: "/bin/sh")
        parser.arguments = ["-n", "-c", command]
        try parser.run()
        parser.waitUntilExit()
        guard parser.terminationStatus == 0 else { exit(EXIT_FAILURE) }
    }

    static func main() throws {
        guard getuid() != 0 else { exit(EXIT_FAILURE) }
        let ident = "local.twinferry.loopback"
        let signature = try TunSignature(file: Bundle.main.bundleURL, identifier: ident)
        let plan = try ServiceInstallation.current()
        let helper = try ServiceInstallation.bundledHelper()
        guard let args = plan.manifest["ProgramArguments"] as? [String],
              Array(args.dropFirst()) == [String(getuid()), ident, signature.hash] else { exit(EXIT_FAILURE) }
        try checkInstallRecord(plan, helper: helper)
        for operation in [ServiceInstallation.Operation.install, .repair, .uninstall] {
            let script = try plan.command(for: operation)
            try checkSyntax(script)
            if operation != .install {
                let parts = script.components(separatedBy: "<<'MANAGE'\n")
                guard parts.count == 2, parts[1].hasSuffix("\nMANAGE") else { exit(EXIT_FAILURE) }
                try checkSyntax(String(parts[1].dropLast("\nMANAGE".count)))
            }
        }

        let listener = NSXPCListener.anonymous()
        let device = SimulatedDevice()
        let receipt = FileManager.default.temporaryDirectory.appending(path: UUID().uuidString)
        try Data().write(to: receipt, options: .withoutOverwriting)
        defer { try? FileManager.default.removeItem(at: receipt) }
        let delegate = TunListener(uid: getuid(), leases: LeaseRegistry(launchRecord: receipt.path) { fake, domains, networks, exclude in
            let scope = try NetworkPlan(fakeIP: fake, domains: domains, networks: networks, exclude: exclude)
            return try NetworkLease(plan: scope, resources: device)
        })
        listener.delegate = delegate
        listener.setConnectionCodeSigningRequirement(signature.requirement)
        listener.activate()
        defer { listener.invalidate(); withExtendedLifetime(delegate) {} }

        let peer = connect(to: listener, expecting: signature)
        defer { peer.invalidate() }
        guard try peer.send(.status).0 == .status(false) else { exit(EXIT_FAILURE) }
        let (reply, fd) = try peer.send(.prepare(fakeIP: true, domains: ["example.test"], networks: [], exclude: []))
        guard reply == .prepared("test"), let fd, fd.fileDescriptor != device.fd else { exit(EXIT_FAILURE) }
        try device.pipe.fileHandleForWriting.write(contentsOf: Data([31]))
        guard try fd.read(upToCount: 1) == Data([31]) else { exit(EXIT_FAILURE) }
        try fd.close()
        guard try peer.send(.activate).0 == .done, try peer.send(.heartbeat).0 == .done else { exit(EXIT_FAILURE) }
        peer.invalidate()
        guard device.released.wait(timeout: .now() + 3) == .success else { exit(EXIT_FAILURE) }

        // A valid helper is not the application. Also test a matching identifier with
        // an unrelated hash, and a valid signature with the wrong login UID.
        let other = try TunSignature(identifier: ident, hash: helper.hash)
        try reject(connect(to: listener, expecting: helper))
        try reject(connect(to: listener, expecting: other))
        for uid in [getuid(), getuid() + 1] {
            let otherListener = NSXPCListener.anonymous()
            let otherDelegate = TunListener(uid: uid, leases: delegate.leases)
            otherListener.delegate = otherDelegate
            otherListener.setConnectionCodeSigningRequirement(uid == getuid() ? other.requirement : signature.requirement)
            otherListener.activate()
            defer { otherListener.invalidate(); withExtendedLifetime(otherDelegate) {} }
            try reject(connect(to: otherListener, expecting: signature))
        }
        print("PASS install record validation, management syntax, ad-hoc anonymous XPC, UID and signature rejection, descriptor transfer and disconnect cleanup")
    }
}
