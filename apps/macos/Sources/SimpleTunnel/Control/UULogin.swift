import Foundation

/// 扫码登录的一次挑战。谁扫描它就能完成登录，因此只留在内存里，不记录也不保存。
struct UULoginCode: Decodable, Equatable, Sendable {
    let width: Int
    let modules: [Bool]

    private enum CodingKeys: CodingKey { case width, modules }

    init(width: Int, modules: [Bool]) {
        self.width = width
        self.modules = modules
    }

    init(from decoder: Decoder) throws {
        let container = try decoder.container(keyedBy: CodingKeys.self)
        width = try container.decode(Int.self, forKey: .width)
        modules = try container.decode(String.self, forKey: .modules).map { $0 == "1" }
        guard width > 0, modules.count == width * width else {
            throw DecodingError.dataCorruptedError(forKey: .modules, in: container, debugDescription: "二维码不完整")
        }
    }
}

enum UULoginEvent: Decodable, Equatable, Sendable {
    case code(UULoginCode)
    case progress(Progress)

    enum Progress: String, LenientValue {
        case waiting, scanned, expired, interrupted, confirmed, unknown
    }

    private enum CodingKeys: CodingKey { case event, state }

    init(from decoder: Decoder) throws {
        let container = try decoder.container(keyedBy: CodingKeys.self)
        if try container.decode(String.self, forKey: .event) == "qr" {
            self = .code(try UULoginCode(from: decoder))
        } else {
            self = .progress(try container.decode(Progress.self, forKey: .state))
        }
    }
}

struct UUDevice: Decodable, Equatable, Identifiable, Sendable {
    let id: String
    var name: String?
    let online: Bool

    var label: String { Self.label(id: id, name: name ?? "") }

    /// 名称由账号中的设备自行登记，可能缺失。此时用 ID 尾段区分，不显示完整 ID。
    static func label(id: String, name: String) -> String {
        name.isEmpty ? id.isEmpty ? "未选择设备" : "未命名设备 · \(id.suffix(4))" : name
    }
}

struct UUDeviceList: Decodable, Sendable { let devices: [UUDevice] }
struct UULoginStatus: Decodable, Sendable { let state: UUStatus.Identity }
struct UUClientStatus: Decodable, Sendable { let identity: UUStatus.Identity }
