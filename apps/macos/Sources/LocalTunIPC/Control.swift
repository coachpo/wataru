import Foundation
import Security

/// The helper owns network settings, never traffic, account state or proxy credentials.
/// The one transferred descriptor is a duplicate of the lease's utun socket.
@objc(TwinFerryTunControl)
public protocol TunControl {
    func exchange(_ request: Data, reply: @escaping (Data, FileHandle?) -> Void)
}

public enum TunRequest: Codable, Equatable, Sendable {
    case status
    case prepare(fakeIP: Bool, domains: [String], networks: [String], exclude: [String])
    case activate, heartbeat, stop

    public static let byteLimit = 65536
}

public enum TunResponse: Codable, Equatable, Sendable {
    case status(Bool), prepared(String), done, failure(String)
}

public struct TunServiceError: LocalizedError, Sendable {
    public let errorDescription: String?
    public init(_ description: String) { errorDescription = description }
}

/// Pin each side to the exact approved build. Identifiers alone are not unique for ad-hoc signatures.
public struct TunSignature: Sendable {
    public static let label = "local.twinferry.localtun"
    public static let launchRecord = "/Library/LaunchDaemons/" + label + ".plist"
    public static let applicationIDs = ["local.twinferry.app", "local.twinferry.loopback"]
    public let identifier: String
    public let hash: String
    public var requirement: String { "identifier \"\(identifier)\" and cdhash H\"\(hash)\"" }

    public init(identifier: String, hash: String) throws {
        guard Self.applicationIDs.contains(where: { identifier == $0 || identifier == $0 + ".localtun" }),
              hash.utf8.count == 40, hash.utf8.allSatisfy({ (48...57).contains($0) || (97...102).contains($0) })
        else { throw Self.invalid }
        self.identifier = identifier
        self.hash = hash
        var parsed: SecRequirement?
        guard SecRequirementCreateWithString(requirement as CFString, [], &parsed) == errSecSuccess else {
            throw Self.invalid
        }
    }

    private static let invalid = TunServiceError("无法核验双渡或本地 TUN 服务的签名，请重新安装匹配的应用。")

    public init(file: URL, identifier: String, nested: Bool = false) throws {
        var code: SecStaticCode?
        var metadata: CFDictionary?
        let flags = SecCSFlags(rawValue: kSecCSStrictValidate | (nested ? kSecCSCheckNestedCode : 0))
        guard SecStaticCodeCreateWithPath(file as CFURL, [], &code) == errSecSuccess, let code,
              SecStaticCodeCheckValidity(code, flags, nil) == errSecSuccess,
              SecCodeCopySigningInformation(code, SecCSFlags(rawValue: kSecCSSigningInformation), &metadata) == errSecSuccess,
              let info = metadata as? [String: Any],
              info[kSecCodeInfoIdentifier as String] as? String == identifier,
              let options = info[kSecCodeInfoFlags as String] as? UInt32,
              SecCodeSignatureFlags(rawValue: options).contains(.runtime),
              let hash = info[kSecCodeInfoUnique as String] as? Data
        else { throw Self.invalid }
        try self.init(identifier: identifier, hash: hash.map { String(format: "%02x", $0) }.joined())
    }
}
