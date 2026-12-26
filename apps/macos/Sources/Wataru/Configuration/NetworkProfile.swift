import Foundation
import Network

/// 不读取 SSID，也不把“高成本网络”武断地标为手机热点。
enum NetworkCategory: String, Sendable, CaseIterable {
    case wifi, wired, metered, other

    init(_ path: NWPath) {
        if path.isExpensive { self = .metered }
        else if path.usesInterfaceType(.wifi) { self = .wifi }
        else if path.usesInterfaceType(.wiredEthernet) { self = .wired }
        else { self = .other }
    }

    var title: String {
        switch self {
        case .wifi: "Wi-Fi"
        case .wired: "以太网"
        case .metered: "高成本网络"
        case .other: "其他网络"
        }
    }

    /// 类别只选择偏好；同类网络间切换仍必须隔离学习结果。
    func newID() -> String { "\(rawValue)/\(UUID().uuidString)" }
}
