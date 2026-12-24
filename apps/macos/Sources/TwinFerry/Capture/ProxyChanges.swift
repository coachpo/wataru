import CryptoKit
import Foundation

/// 每个协议的 Enable、Proxy、Port 构成一个不可拆分的用户设置。只改端口也表示整组不再归本应用。
struct ProxyChanges: Codable, Sendable {
    private static let protocols = ["HTTP", "HTTPS", "SOCKS"]
    private static let automatic = ["ProxyAutoConfigEnable", "ProxyAutoDiscoveryEnable"]
    private static let fields = Set(automatic + protocols.flatMap { [$0 + "Enable", $0 + "Proxy", $0 + "Port"] })

    // 仅存改写范围内的原值，保留 CFBoolean / CFNumber 类型和键缺失；不保存 PAC 内容、URL 或登录信息。
    private let originals: [String: Data]
    private let fingerprints: [String: Data]
    private var ownedGroups: [String: Set<String>]
    private(set) var listener: ProxyListener
    private(set) var previous: ProxyListener?
    var serviceIDs: Set<String> { Set(originals.keys) }

    init(install listener: ProxyListener, in services: inout ProxyServices) throws {
        self.listener = listener
        ownedGroups = services.mapValues { _ in Set(Self.protocols) }
        fingerprints = try services.mapValues(Self.fingerprint)
        originals = try services.mapValues { settings in
            var values = settings.filter { Self.fields.contains($0.key) }
            if values["ProxyAutoConfigEnable"] as? Int == 1 {
                values["pacFingerprint"] = try Self.pacFingerprint(settings)
            }
            return try PropertyListSerialization.data(fromPropertyList: values, format: .binary, options: 0)
        }
        for id in services.keys {
            for name in Self.protocols {
                services[id]?[name + "Enable"] = 1
                services[id]?[name + "Proxy"] = listener.host
                services[id]?[name + "Port"] = listener.port
            }
            for key in Self.automatic where services[id]?[key] as? Int == 1 {
                services[id]?[key] = 0
            }
        }
    }

    // Access 在浏览器中登录时接管已撤销。重开前核对整个代理设置（含例外），不能覆盖期间的编辑。
    private static func fingerprint(_ settings: [String: Any]) throws -> Data {
        let data = try PropertyListSerialization.data(fromPropertyList: settings, format: .xml, options: 0)
        return Data(SHA256.hash(data: data))
    }

    func verifyResume(_ services: ProxyServices) throws {
        guard try services.mapValues(Self.fingerprint) == fingerprints else { throw CaptureFailure.changed }
    }

    // PAC 在停用期间被编辑，不能替用户启用新脚本。摘要只用于判等，不把 URL 或脚本抄入账本。
    private static func pacFingerprint(_ settings: [String: Any]) throws -> Data {
        let fields = ["ProxyAutoConfigURLString", "ProxyAutoConfigJavaScript"].map { settings[$0] as? String }
        return Data(SHA256.hash(data: try JSONEncoder().encode(fields)))
    }

    private func owns(_ settings: [String: Any], _ name: String, at address: ProxyListener) -> Bool {
        settings[name + "Enable"] as? Int == 1 &&
            settings[name + "Proxy"] as? String == address.host &&
            settings[name + "Port"] as? Int == address.port
    }

    func matches(_ services: ProxyServices) -> Bool {
        Set(services.keys) == serviceIDs && services.allSatisfy { id, settings in
            ownedGroups[id]?.count == Self.protocols.count &&
                Self.protocols.allSatisfy { owns(settings, $0, at: listener) } &&
                Self.automatic.allSatisfy { settings[$0] as? Int != 1 }
        }
    }

    /// 换代时动态监听端口可能改变。提交前的恢复记录同时承认两代，提交成功后仅承认新地址。
    mutating func rebind(_ listener: ProxyListener, in services: inout ProxyServices) {
        let candidates = [self.listener, previous].compactMap { $0 }
        var installed: ProxyListener?
        for id in serviceIDs {
            var retained: Set<String> = []
            for name in ownedGroups[id] ?? [] {
                // 其他程序只改一个协议时，不能让仍由本应用管理的代理继续指向已关闭的旧端口。
                // 即使后来外部值与新端点碰巧一致，已放弃的组也不能再接管或恢复。
                guard let settings = services[id],
                      let old = candidates.first(where: { owns(settings, name, at: $0) }) else { continue }
                installed = old
                retained.insert(name)
                services[id]?[name + "Proxy"] = listener.host
                services[id]?[name + "Port"] = listener.port
            }
            ownedGroups[id] = retained
        }
        previous = installed
        self.listener = listener
    }

    mutating func committed() { previous = nil }

    func restore(in services: inout ProxyServices) throws {
        for (id, data) in originals {
            guard var settings = services[id] else { continue }
            guard let stored = try PropertyListSerialization.propertyList(from: data, format: nil) as? [String: Any]
            else { throw CaptureFailure("无法识别系统代理恢复记录。") }
            let candidates = [listener, previous].compactMap { $0 }
            for name in ownedGroups[id] ?? [] where candidates.contains(where: { owns(settings, name, at: $0) }) {
                for key in [name + "Enable", name + "Proxy", name + "Port"] {
                    settings[key] = stored[key]
                }
            }
            for key in Self.automatic where stored[key] as? Int == 1 && settings[key] as? Int == 0 {
                if key == "ProxyAutoConfigEnable", stored["pacFingerprint"] as? Data != (try Self.pacFingerprint(settings)) {
                    continue
                }
                settings[key] = stored[key]
            }
            services[id] = settings
        }
    }
}
