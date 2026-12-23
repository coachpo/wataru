import Foundation

struct ProbeRequest: Encodable, Sendable {
    struct Item: Encodable, Identifiable, Sendable {
        let caseID: String
        let `protocol`: ProbeProtocol
        let url: String
        let expectedStatus: Int
        let expectedText: String?

        var id: String { caseID }
    }

    let probeID = UUID().uuidString
    let mode: ProbeMode
    let cases: [Item]
    let deadlineMs = 75_000

    init?(_ options: ProbeOptions) {
        guard options.error == nil else { return nil }
        mode = options.mode
        var items: [Item] = []
        for method in options.methods {
            let target = options[method]
            guard let status = Int(target.expectedStatus) else { return nil }
            items.append(Item(
                caseID: method.rawValue.lowercased(), protocol: method, url: target.url,
                expectedStatus: status,
                expectedText: target.expectedText.isEmpty ? nil : target.expectedText
            ))
        }
        cases = items
    }
}

enum ProbeStage: String, CaseIterable, Codable, Sendable {
    case local = "LOCAL"
    case transport = "TCP/TLS"
    case authentication = "AUTH"
    case target = "OPEN/RESULT"
    case response = "RESPONSE"

    var title: String {
        switch self {
        case .local: "本地代理"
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
