import Foundation

struct ProbeRequest: Encodable, Sendable {
    enum Mode: String, Encodable, Sendable { case quick, full, fixed }

    struct Item: Encodable, Identifiable, Sendable {
        let caseID: String
        let `protocol`: ProbeProtocol
        var url: String?
        var expectedStatus: Int?
        var expectedText: String?

        var id: String { caseID }
    }

    let probeID = UUID().uuidString
    let mode: Mode
    let cases: [Item]
    var deadlineMs = 75_000

    init?(_ options: ProbeOptions) {
        guard options.error == nil else { return nil }
        mode = options.mode == .quick ? .quick : .full
        var items: [Item] = []
        for method in options.methods {
            let target = options[keyPath: method.target]
            guard let status = Int(target.expectedStatus) else { return nil }
            items.append(Item(
                caseID: method.id.rawValue.lowercased(), protocol: method.id, url: target.url,
                expectedStatus: status,
                expectedText: target.expectedText.isEmpty ? nil : target.expectedText
            ))
        }
        cases = items
    }

    static var fixed: Self { Self() }

    private init() {
        mode = .fixed
        cases = [Item(caseID: "fixed", protocol: .tcp)]
    }
}

enum ProbeStage: String, CaseIterable, Codable, Sendable {
    case local = "LOCAL"
    /// 默认出口是本机时，由这台 Mac 直接连接目标。
    case direct = "DIRECT"
    /// 仅内置 UU 线路有这一步：外层会话和它在出口设备上的连接。
    case uu = "UU"
    case transport = "TCP/TLS"
    case authentication = "AUTH"
    case target = "OPEN/RESULT"
    case response = "RESPONSE"

    static func steps(fixed: Bool, usesUU: Bool = false, direct: Bool = false) -> [ProbeStage] {
        if direct { return [.local, .direct, .response] }
        return allCases.filter { $0 != .direct && ($0 != .uu || usesUU) && ($0 != .response || !fixed) }
    }

    var title: String {
        switch self {
        case .local: "本地入口"
        case .direct: "本机直连"
        case .uu: "UU 会话"
        case .transport: "TCP / TLS"
        case .authentication: "客户端认证"
        case .target: "目标连接"
        case .response: "应用响应"
        }
    }
}

enum ProbeOutcome: String, Codable, Sendable {
    case succeeded, failed, cancelled
}

struct ProbeProgress: Codable, Equatable, Sendable {
    let probeID: String
    let caseID: String
    let `protocol`: ProbeProtocol
    let stage: ProbeStage
    var outcome: ProbeOutcome?
    var code: String?
    var resultByte: Int?
    var httpStatus: Int?
    var elapsedMs: Int?
    var finishedAt: String?
    var retryable: Bool?
    var routeID: String?
    var componentGeneration: Int?
}

struct ProbeResponse: Codable, Sendable {
    let probeID: String
    let results: [ProbeProgress]
}
