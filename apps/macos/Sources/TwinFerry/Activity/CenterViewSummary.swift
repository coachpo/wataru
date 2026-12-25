import SwiftUI

struct CenterRouteKey: Hashable {
    let entry: String
    let route: String

    init?(_ row: CenterRow) {
        guard row.action == "proxy", let entry = row.entryID, let route = row.routeID else { return nil }
        self.entry = entry
        self.route = route
    }
}

struct CenterCounter: Equatable {
    var count = 0
    var activeCount = 0
    var upBytes = 0
    var downBytes = 0
    var upload: Double?
    var download: Double?
    var partial = false

    mutating func include(_ row: CenterRow) {
        count += 1
        upBytes += row.upBytes
        downBytes += row.downBytes
        guard row.isActive else { return }
        activeCount += 1
        if let rate = row.upload { upload = (upload ?? 0) + rate }
        if let rate = row.download { download = (download ?? 0) + rate }
        partial = partial || row.upload == nil || row.download == nil
    }
}

struct CenterBucket: Identifiable, Equatable {
    enum Key: Hashable {
        case entry(String), route(CenterRouteKey), action(String)
    }

    let id: Key
    var title: String
    var subtitle: String
    var traffic = CenterCounter()
}

// 已经由连接中心去重的业务连接，每个维度各计一次；不能将这些分组再相加。
struct CenterSummary: Equatable {
    private(set) var total = CenterCounter()
    private var buckets: [CenterBucket.Key: CenterBucket] = [:]
    var upload: Double? { total.upload }
    var download: Double? { total.download }

    func traffic(for action: String) -> CenterCounter {
        buckets[.action(action)]?.traffic ?? CenterCounter()
    }

    var groups: [CenterBucket] {
        buckets.values.sorted { a, b in
            if a.traffic.activeCount != b.traffic.activeCount { return a.traffic.activeCount > b.traffic.activeCount }
            if a.title != b.title { return a.title < b.title }
            return a.subtitle < b.subtitle
        }
    }

    mutating func include(_ row: CenterRow) {
        total.include(row)
        let action = CenterBucket.Key.action(row.action)
        let title = RuleAction(rawValue: row.action)?.title ?? (row.action == "reject" ? "拒绝" : "未知")
        buckets[action, default: CenterBucket(id: action, title: title, subtitle: "动作")].traffic.include(row)
        if let id = row.entryID {
            let key = CenterBucket.Key.entry(id)
            let bucket = CenterBucket(id: key, title: row.entryName ?? "未知", subtitle: "入口")
            buckets[key, default: bucket].traffic.include(row)
        }
        if let id = CenterRouteKey(row) {
            let key = CenterBucket.Key.route(id)
            let bucket = CenterBucket(id: key, title: row.pathSummary, subtitle: row.entryName ?? "入口未知")
            buckets[key, default: bucket].traffic.include(row)
        }
    }
}
