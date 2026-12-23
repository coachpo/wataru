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
    let deadlineMs = 75_000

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
    case transport = "TCP/TLS"
    case authentication = "AUTH"
    case target = "OPEN/RESULT"
    case response = "RESPONSE"

    static func steps(fixed: Bool) -> [ProbeStage] {
        fixed ? [.local, .transport, .authentication, .target] : allCases
    }

    var title: String {
        switch self {
        case .local: "本地入口"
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
}

struct ProbeResponse: Codable, Sendable {
    let probeID: String
    let results: [ProbeProgress]
}
