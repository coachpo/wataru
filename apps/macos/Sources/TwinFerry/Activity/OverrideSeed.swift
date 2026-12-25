import Foundation
import Network

/// 连接可以在编辑期间结束。只保留匹配和预览所需的线索，不复制整条活动记录。
struct CenterOverrideSeed: Identifiable {
    struct Choice: Hashable, Identifiable {
        enum Kind: Hashable {
            case local(LocalTunRuleKind), entry(RuleKind)
        }

        let id: Kind
        let value: String
        var title: String {
            switch id {
            case .local(let type): type.title
            case .entry(.app): "来源签名标识"
            case .entry(let type): type.title
            }
        }
    }

    let id = UUID()
    let isLocalTun: Bool
    let futureTunOnly: Bool
    let entryID: String?
    let initialTarget: String
    let choices: [Choice]
    let host: String?
    let port: Int?
    let sourcePort: Int?
    let process: String?
    let bundle: String?
    let signingID: String?

    init?(row: CenterRow) {
        guard row.method != "IP", row.capture != CaptureMode.tun.rawValue else { return nil }
        self.init(row: row, app: CenterApp(row))
    }

    init?(app: CenterApp) {
        guard app.id != "unknown" else { return nil }
        self.init(row: nil, app: app)
    }

    private init?(row: CenterRow?, app: CenterApp) {
        // 手动代理的来源识别只用于观察，普通分流器没有该进程信息。
        // 应用汇总允许为未来的 TUN 流量建规则，不把进程名冒充签名标识。
        let future = row == nil && !app.isLocalTun && !app.isTransparent
        let local = app.isLocalTun || future
        guard local || app.entryID != nil else { return nil }
        isLocalTun = local
        futureTunOnly = future
        entryID = app.entryID
        let identified = row?.originStatus != "unknown" && row?.originStatus != "forwarder"
        process = local && identified ? app.process : nil
        bundle = local && identified ? app.bundle : nil
        signingID = !local && app.isTransparent ? app.signingID : nil
        sourcePort = row?.sourcePort
        port = row.flatMap { (1...65535).contains($0.port) ? $0.port : nil }
        if row?.action == "direct" || (row?.action == "reject" && local) {
            initialTarget = row?.action ?? ""
        } else {
            initialTarget = local ? (row?.groupID ?? app.entryID ?? "") : "proxy"
        }

        var fields: [Choice] = []
        func add(_ kind: Choice.Kind, _ value: String?) {
            if let value, !value.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
                fields.append(Choice(id: kind, value: value))
            }
        }
        let name = row?.host
        let domain = name.flatMap { value -> String? in
            guard value != "未知", value != "—", value != "-",
                  LocalTunRule(type: .domain, value: value).validationError == nil else { return nil }
            return value
        }
        // 不能用 Fake-IP 生成永久覆盖，也不能依据某个共享 IP 猜出域名。
        let numeric = [row?.realIP, name, row?.isFakeIP == true ? nil : row?.ip]
            .compactMap { $0 }
            .first { value in
                !value.contains("%") && (IPv4Address(value) != nil || IPv6Address(value) != nil) &&
                    (!local || !CenterRow.isFakeAddress(value))
            }
        host = domain ?? numeric
        let network = numeric.map { $0 + (IPv4Address($0) != nil ? "/32" : "/128") }
        if local {
            add(.local(.domain), domain)
            add(.local(.suffix), domain)
            add(.local(.ip), numeric)
            add(.local(.cidr), network)
            add(.local(.port), port.map(String.init))
            add(.local(.bundle), bundle)
            add(.local(.process), process)
        } else {
            add(.entry(.domain), domain)
            add(.entry(.suffix), domain)
            add(.entry(.ip), numeric)
            add(.entry(.cidr), network)
            add(.entry(.app), signingID)
        }
        guard !fields.isEmpty else { return nil }
        choices = fields
    }
}
