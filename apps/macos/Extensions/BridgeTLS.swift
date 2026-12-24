import Foundation
import Network
import Security

enum BridgeTLS {
    private static let alpn = "twinferry/local-2"

    static func socket(_ config: BridgeConfiguration) -> NWConnection {
        let tls = NWProtocolTLS.Options()
        let options = tls.securityProtocolOptions
        sec_protocol_options_set_min_tls_protocol_version(options, .TLSv13)
        sec_protocol_options_set_max_tls_protocol_version(options, .TLSv13)
        sec_protocol_options_append_tls_ciphersuite(options, .CHACHA20_POLY1305_SHA256)
        sec_protocol_options_set_tls_tickets_enabled(options, false)
        sec_protocol_options_set_tls_resumption_enabled(options, false)
        sec_protocol_options_add_tls_application_protocol(options, alpn)
        sec_protocol_options_set_peer_authentication_required(options, true)
        let expected = config.certificate
        sec_protocol_options_set_verify_block(options, { _, trust, accept in
            let reference = sec_trust_copy_ref(trust).takeRetainedValue()
            accept(verify(reference, certificate: expected))
        }, .global(qos: .userInitiated))
        let parameters = NWParameters(tls: tls)
        parameters.preferNoProxies = true
        parameters.requiredInterfaceType = .loopback
        return NWConnection(host: .ipv4(.loopback), port: NWEndpoint.Port(rawValue: config.port)!, using: parameters)
    }

    // This trust object is local to one handshake. Never install a root or
    // let another leaf signed by the same key stand in for this generation.
    private static func verify(_ trust: SecTrust, certificate: Data) -> Bool {
        guard SecTrustSetNetworkFetchAllowed(trust, false) == errSecSuccess,
              let pinned = SecCertificateCreateWithData(nil, certificate as CFData),
              SecTrustSetAnchorCertificates(trust, [pinned] as CFArray) == errSecSuccess,
              SecTrustSetAnchorCertificatesOnly(trust, true) == errSecSuccess,
              SecTrustSetPolicies(trust, SecPolicyCreateSSL(true, "127.0.0.1" as CFString)) == errSecSuccess,
              let chain = SecTrustCopyCertificateChain(trust) as? [SecCertificate],
              let leaf = chain.first, SecCertificateCopyData(leaf) as Data == certificate else { return false }
        return SecTrustEvaluateWithError(trust, nil)
    }

    static func authenticate(_ connection: NWConnection) async throws {
        let (states, events) = AsyncStream<NWConnection.State>.makeStream()
        connection.stateUpdateHandler = { events.yield($0) }
        connection.start(queue: .global(qos: .userInitiated))
        defer { events.finish() }
        for await state in states {
            switch state {
            case .ready:
                guard let tls = connection.metadata(definition: NWProtocolTLS.definition) as? NWProtocolTLS.Metadata else {
                    throw BridgeFailure.identity
                }
                let info = tls.securityProtocolMetadata
                guard sec_protocol_metadata_get_negotiated_tls_protocol_version(info) == .TLSv13,
                      sec_protocol_metadata_get_negotiated_tls_ciphersuite(info) == .CHACHA20_POLY1305_SHA256,
                      let selected = sec_protocol_metadata_get_negotiated_protocol(info),
                      String(cString: selected) == alpn else { throw BridgeFailure.identity }
                return
            case .failed(let reason), .waiting(let reason):
                if case .tls = reason { throw BridgeFailure.identity }
                throw reason
            case .cancelled: throw CancellationError()
            case .setup, .preparing: continue
            @unknown default: throw BridgeFailure.identity
            }
        }
        throw CancellationError()
    }
}
