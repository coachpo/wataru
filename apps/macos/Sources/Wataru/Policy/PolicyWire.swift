import Foundation

struct RouteHealth: Codable, Equatable, Identifiable, Sendable {
    let id: String
    let endpointID: String
    let kind: String
    let state: String
    var generation: Int?
    var access: String?
    var code: String?
    var stage: String?
    var checkedAt: String?
    var latencyMs: Int?
    var healthy: Bool?
    var path: String?
    var udp: Bool?
    var ip: Bool?

    var component: String {
        switch state {
        case "starting": "正在启动"
        case "ready": "已就绪"
        case "backoff": "等待重启"
        case "failed": "启动失败"
        case "stopped": "已停止"
        default: "未知"
        }
    }

    var summary: String {
        let result = switch healthy {
        case true: "通过"
        case false: "未通过"
        case nil: "未检查"
        }
        let step = stage.flatMap(ProbeStage.init(rawValue:))?.title ?? stage
        let date = checkedAt.map(ActivityFormat.localTime)
        return [step, result, date, latencyMs.map { "\($0) ms" }].compactMap { $0 }.joined(separator: " · ")
    }

    var details: String {
        let carrier: String? = switch kind == "uu" ? path : nil {
        case "p2p": "P2P 直连"
        case "relay": "TURN 中继"
        default: nil
        }
        let datagram = udp.map { $0 ? "支持 UDP" : "不支持 UDP" }
        let packets = ip.map { $0 ? "支持 IP 隧道" : "不支持 IP 隧道" }
        let label = kind == "tcp" ? "TCP 拨号" : "本地组件：\(component)"
        let problem = switch kind {
        case "cloudflare": CloudflareIssue.message(for: code) ?? code
        case "uu": code.flatMap(UUProblem.init(rawValue:))?.title ?? code
        default: code
        }
        return [label, carrier, datagram, packets, problem]
            .compactMap { $0 }.joined(separator: " · ")
    }
}

struct LearnedPath: Codable, Equatable, Hashable, Sendable {
    let host: String
    let port: Int
    var app: String?
    var `protocol`: String?
    let action: String
    let networkID: String
    let expiresAt: String

    var rule: PolicyRule? {
        guard let action = RuleAction(rawValue: action) else { return nil }
        return .target(host, action: action)
    }
}

struct PolicyPreview: Decodable, Equatable, Sendable {
    struct Decision: Decodable, Equatable, Sendable {
        let action: PolicyAction
        let reason: String
        var ruleID: String?
        var endpointID: String?
        var routeID: String?
    }

    let version: String
    let conflicts: [String]
    var decision: Decision?
}

struct DatabaseUpdate: Decodable, Sendable {
    let version: String
}

extension AppModel {
    func preview(_ policy: PolicyProfile, host: String? = nil, app: String? = nil,
                 port: Int? = nil) async throws -> PolicyPreview {
        let request = ControlRequest(action: .policyPreview, policy: policy, host: host, app: app, port: port)
        return try await control.send(request, using: config.runtime)
    }

    func clearLearning() async throws {
        guard canEdit, let owner = snapshot.instance else { throw DesktopError.conflict }
        let _: EmptyResponse = try await control.send(
            ControlRequest(action: .clearLearning, expected: owner), using: config.runtime
        )
        if snapshot.instance == owner { refresh() }
    }

    func updateRuleDatabase() async throws -> String {
        let result: DatabaseUpdate = try await control.send(ControlRequest(action: .updateRules), using: config.runtime)
        refresh()
        return result.version
    }

    /// 菜单改的是整份已保存配置，不能替当前窗口隐式提交或丢掉其他草稿。
    func changeNetworkSettings(_ update: @escaping (inout Configuration) -> Void) {
        guard canEdit, !showWizard, !editingPolicyRule else { return }
        guardChanges {
            var next = self.config
            update(&next)
            if next != self.config { self.apply(next) }
        }
    }
}
