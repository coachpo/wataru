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

struct CenterSummaryView: View {
    private enum Dimension: String, CaseIterable {
        case actions = "按动作", entries = "按入口", routes = "按线路"
    }

    let summary: CenterSummary
    let samples: [RateSample]
    let pausedAt: Date?
    let drillDown: (CenterBucket.Key) -> Void
    @State private var dimension = Dimension.actions

    private var buckets: [CenterBucket] {
        summary.groups.filter { item in
            switch (dimension, item.id) {
            case (.actions, .action), (.entries, .entry), (.routes, .route): true
            default: false
            }
        }
    }

    var body: some View {
        VStack(spacing: 10) {
            HStack(spacing: 16) {
                traffic(upload: false)
                Divider()
                traffic(upload: true)
            }
            .fixedSize(horizontal: false, vertical: true)
            HStack {
                Picker("统计范围", selection: $dimension) {
                    ForEach(Dimension.allCases, id: \.self) { Text($0.rawValue).tag($0) }
                }
                .labelsHidden()
                .pickerStyle(.segmented)
                .fixedSize()
                Spacer()
                Text("共 \(summary.total.count) 条 · 活动 \(summary.total.activeCount)")
                    .foregroundStyle(Palette.secondary)
                    .monospacedDigit()
            }
            Table(buckets) {
                TableColumn("分组") { item in
                    CenterCell(title: item.title, subtitle: item.subtitle)
                }.width(min: 92, ideal: 125)
                TableColumn("活动 / 累计") { item in
                    Text("\(item.traffic.activeCount) / \(item.traffic.count)").monospacedDigit()
                }.width(min: 74, ideal: 80)
                TableColumn("下载") { item in
                    CenterTrafficCell(rate: item.traffic.download, bytes: item.traffic.downBytes)
                }.width(min: 74, ideal: 76, max: 122)
                TableColumn("上传") { item in
                    CenterTrafficCell(rate: item.traffic.upload, bytes: item.traffic.upBytes)
                }.width(min: 74, ideal: 76, max: 122)
                TableColumn("") { item in
                    Button("查看连接", systemImage: "chevron.right") { drillDown(item.id) }
                        .buttonStyle(.borderless)
                        .labelStyle(.iconOnly)
                        .help("查看「\(item.title)」的活动和近期连接")
                }.width(28)
            }
            .tableStyle(.inset(alternatesRowBackgrounds: true))
            .activityTable()
            .overlay {
                if buckets.isEmpty { Text("暂无分组数据").foregroundStyle(Palette.secondary) }
            }
            ActivityFooter(pausedAt: pausedAt, available: !samples.isEmpty,
                           detail: summary.total.partial ? "部分连接缺少可比较样本，速率仅汇总有效值" : "本次工作区采样累计 · 不含外层转发")
        }
    }

    private func traffic(upload: Bool) -> some View {
        VStack(alignment: .leading, spacing: 4) {
            RateGraph(samples: samples, upload: upload, compact: true)
            Text("累计 \(ActivityFormat.bytes(upload ? summary.total.upBytes : summary.total.downBytes))")
                .monospacedDigit()
                .foregroundStyle(Palette.secondary)
        }
    }
}
