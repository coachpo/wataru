import Foundation

enum CenterScope: String, CaseIterable {
    case all = "全部入口", apps = "按应用", traffic = "流量统计", current = "当前入口"
}

private protocol CenterTraffic {
    var upload: Double? { get }
    var download: Double? { get }
    var upBytes: Int { get }
    var downBytes: Int { get }
}

extension CenterRow: CenterTraffic {}
extension CenterApp: CenterTraffic {}

enum CenterOrder: String, CaseIterable {
    case standard = "默认排序", download = "下载速度", upload = "上传速度", downBytes = "累计下载", upBytes = "累计上传"
    case total = "总流量", connections = "连接数量"

    // 缺少速度样本的行排在零速率之后。相同值保留原始顺序，避免刷新时无意义的跳动。
    fileprivate func sorted<T: CenterTraffic>(_ rows: [T]) -> [T] {
        switch self {
        case .standard, .connections: rows
        case .total: rows.sorted { $0.downBytes + $0.upBytes > $1.downBytes + $1.upBytes }
        case .download: rows.sorted { ($0.download ?? -1) > ($1.download ?? -1) }
        case .upload: rows.sorted { ($0.upload ?? -1) > ($1.upload ?? -1) }
        case .downBytes: rows.sorted { $0.downBytes > $1.downBytes }
        case .upBytes: rows.sorted { $0.upBytes > $1.upBytes }
        }
    }
}

extension CenterRow {
    var accessLabel: String {
        isLocalTun ? "本地 TUN" : CaptureMode(rawValue: capture)?.title ?? "未知"
    }

    var pathSummary: String {
        switch action {
        case "proxy": route ?? "代理 · 线路未知"
        case "direct": "直连"
        case "reject": "拒绝"
        default: "路径未知"
        }
    }

    var hitSummary: String {
        rule ?? ruleID ?? "命中未知"
    }
}

struct CenterQuery: Hashable {
    enum Status: String, CaseIterable {
        case all = "全部状态", active = "活动中", closed = "已结束"
    }

    var search = ""
    var status = Status.all
    var entryID: String?
    var appID: String?
    var route: CenterRouteKey?
    var localTunOnly = false
    var method = ""
    var action = ""
    var order = CenterOrder.standard

    var constrained: Bool {
        !search.isEmpty || status != .all || entryID != nil || appID != nil || route != nil ||
            localTunOnly || !method.isEmpty || !action.isEmpty
    }

    func connections(_ rows: [CenterRow]) -> [CenterRow] {
        let term = search.trimmingCharacters(in: .whitespacesAndNewlines)
        return order.sorted(rows.filter { row in
            guard status == .all || (status == .active) == row.isActive,
                  entryID == nil || entryID == row.entryID,
                  appID == nil || appID == row.appID,
                  route == nil || route == CenterRouteKey(row),
                  !localTunOnly || row.isLocalTun,
                  method.isEmpty || method == row.method,
                  action.isEmpty || action == row.action else { return false }
            if term.isEmpty { return true }
            let labels: [String?] = [
                row.target, row.appName, row.bundle, row.process, row.signingID, row.entryName,
                row.ip, row.realIP, row.rule, row.ruleID, row.sourceID, row.group, row.groupID,
                row.pathSummary, row.carrier, row.accessLabel, row.method, row.endpoint, row.origin,
                row.sourceIP, row.reason, row.path, row.parentBundle, row.pid.map(String.init),
            ]
            return labels.contains { $0?.localizedCaseInsensitiveContains(term) == true }
        })
    }

    func applications(_ apps: [CenterApp], rows: [CenterRow] = []) -> [CenterApp] {
        let term = search.trimmingCharacters(in: .whitespacesAndNewlines)
        let usingRoute = route.map { selected in
            Set(rows.lazy.filter { $0.isActive && CenterRouteKey($0) == selected }.map(\.appID))
        }
        let result = apps.filter { app in
            if let usingRoute, !usingRoute.contains(app.id) { return false }
            guard status == .all || (status == .active) == (app.activeCount > 0) else { return false }
            if term.isEmpty { return true }
            let labels: [String?] = [app.name, app.bundle, app.process, app.signingID, app.path]
            return labels.contains { $0?.localizedCaseInsensitiveContains(term) == true }
        }
        return order == .connections ? result.sorted { $0.count > $1.count } : order.sorted(result)
    }
}
