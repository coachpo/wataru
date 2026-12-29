import Foundation
import Security

enum CaptureMode: String, Codable, CaseIterable, Identifiable, Sendable {
    case manual, system, transparent, tun

    var id: String { rawValue }
    var usesNetworkExtension: Bool { self == .transparent || self == .tun }
    var title: String {
        switch self {
        case .manual: "手动代理"
        case .system: "系统代理"
        case .transparent: "透明代理"
        case .tun: "远端 IP 隧道"
        }
    }
}

struct CaptureProfile: Codable, Equatable, Sendable {
    var mode: CaptureMode = .manual
    var serviceIDs: [String] = []
    var dnsProxy = false
    var mtu = 1280

    var isManual: Bool { mode == .manual && !dnsProxy }

    var validationError: String? {
        if mode == .system && serviceIDs.isEmpty { return "请至少选择一项网络服务。" }
        if dnsProxy && !mode.usesNetworkExtension { return "独立 DNS 代理需配合透明代理或远端 IP 隧道。" }
        if mode == .tun && !(1280...9000).contains(mtu) { return "MTU 应为 1280–9000 字节。" }
        return nil
    }
}

/// 只在同代私有控制快照与 Provider 配置之间传递，不写入用户配置或恢复记录。
struct CaptureBridge: Decodable, Equatable, Sendable, CustomStringConvertible, CustomDebugStringConvertible, CustomReflectable {
    let bridgePort: Int
    let token: String
    let certificate: String

    var description: String { "CaptureBridge(port: \(bridgePort))" }
    var debugDescription: String { description }
    var customMirror: Mirror { Mirror(self, children: ["bridgePort": bridgePort]) }

    /// 后台只下发本代标准 Base64。此处核对格式；实际 TLS 对端由 Provider 按整张叶证书钉扎。
    var isValid: Bool {
        guard (1...65535).contains(bridgePort),
              let secret = Data(base64Encoded: token), secret.count == 32, secret.base64EncodedString() == token,
              let der = Data(base64Encoded: certificate), der.base64EncodedString() == certificate,
              let leaf = SecCertificateCreateWithData(nil, der as CFData) else { return false }
        return (SecCertificateCopyData(leaf) as Data) == der
    }

    func configuration(owner: String) -> [String: Any] {
        ["bridgePort": bridgePort, "token": token, "certificate": certificate, "owner": owner]
    }

    func matches(_ configuration: [String: Any]?) -> Bool {
        configuration?["bridgePort"] as? Int == bridgePort &&
            configuration?["token"] as? String == token &&
            configuration?["certificate"] as? String == certificate
    }
}

struct CaptureFailure: LocalizedError, Equatable {
    let message: String
    var errorDescription: String? { message }
    init(_ message: String) { self.message = message }

    static let offline = CaptureFailure("未能确认本地代理正在监听，网络设置未启用。")
    static let conflict = CaptureFailure("接管记录与当前服务不一致，请刷新状态。")
    static let changed = CaptureFailure("网络设置已被修改，未重新覆盖。请核对后重试。")
}
