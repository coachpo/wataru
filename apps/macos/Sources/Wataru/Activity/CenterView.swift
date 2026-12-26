import SwiftUI

struct CenterScopePicker: View {
    @Binding var scope: CenterScope

    var body: some View {
        ViewThatFits(in: .horizontal) {
            picker.pickerStyle(.segmented).fixedSize()
            picker.pickerStyle(.menu).frame(width: 108)
        }
    }

    private var picker: some View {
        Picker("连接范围", selection: $scope) {
            ForEach(CenterScope.allCases, id: \.self) { Text($0.rawValue).tag($0) }
        }
        .labelsHidden()
    }
}

struct CenterView: View {
    let collection: EntryCollection
    @Binding var scope: CenterScope
    @State private var connectionFilter = CenterQuery()
    @State private var appFilter = CenterQuery()
    @State private var selectedID: String?
    private struct Snapshot {
        let rows: [CenterRow]
        let apps: [CenterApp]
        let summary: CenterSummary
        let rates: [RateSample]
        let time = Date()
    }

    @State private var frozen: Snapshot?
    @State private var seed: CenterOverrideSeed?

    private var rows: [CenterRow] { frozen?.rows ?? collection.center.rows }
    private var apps: [CenterApp] { frozen?.apps ?? collection.center.applications }
    private var query: Binding<CenterQuery> { scope == .apps ? $appFilter : $connectionFilter }

    var body: some View {
        ConsolePage("连接") {
            CenterScopePicker(scope: $scope)
            if scope == .traffic {
                let title = frozen == nil ? "暂停视图更新" : "恢复视图更新"
                Button(title, systemImage: frozen == nil ? "pause.fill" : "play.fill", action: pause)
                    .labelStyle(.iconOnly)
                    .help(title)
            } else {
                ActivityTools(placeholder: scope == .apps ? "应用、进程或标识" : "目标、应用、规则或线路",
                              search: query.search, paused: frozen != nil, togglePause: pause)
            }
        } content: {
            VStack(spacing: 12) {
                if scope == .traffic {
                    CenterSummaryView(summary: frozen?.summary ?? collection.center.summary,
                                      samples: frozen?.rates ?? collection.center.rates,
                                      pausedAt: frozen?.time) { key in
                        switch key {
                        case .entry(let id): connectionFilter = CenterQuery(entryID: id)
                        case .action(let action): connectionFilter = CenterQuery(action: action)
                        case .route(let route): connectionFilter = CenterQuery(route: route)
                        }
                        scope = .all
                    }
                } else if scope == .apps {
                    applications(appFilter.applications(apps, rows: rows))
                } else {
                    connections(connectionFilter.connections(rows))
                }
            }
        }
        .onChange(of: scope) { selectedID = nil }
        .onChange(of: query.wrappedValue) { selectedID = nil }
        .sheet(item: $seed) { item in
            CenterOverrideSheet(seed: item, collection: collection) { seed = nil }
        }
    }

    private func pause() {
        frozen = frozen == nil ? Snapshot(rows: rows, apps: apps, summary: collection.center.summary,
                                           rates: collection.center.rates) : nil
    }

    @ViewBuilder private func connections(_ matches: [CenterRow]) -> some View {
        toolbar(count: matches.count)
        if let appID = connectionFilter.appID {
            HStack {
                Text("仅查看：\(apps.first { $0.id == appID }?.name ?? "未知应用")").lineLimit(1)
                Button("移除应用筛选", systemImage: "xmark.circle") { connectionFilter.appID = nil }
                    .buttonStyle(.plain)
                    .labelStyle(.iconOnly)
                Spacer()
            }
        }
        VSplitView {
            Group {
                if matches.isEmpty { empty("暂无连接") }
                else { connectionTable(matches) }
            }
            .frame(minHeight: 88)
            if let row = matches.first(where: { $0.id == selectedID }) {
                CenterConnectionDetails(row: row, collection: collection) {
                    actions(CenterOverrideSeed(row: row))
                }
                .frame(minHeight: 94, idealHeight: 168, maxHeight: 270)
            }
        }
        ActivityFooter(pausedAt: frozen?.time, available: !rows.isEmpty,
                       detail: "活动 \(matches.count(where: \.isActive)) · 近期结束 \(matches.count(where: { !$0.isActive }))")
    }

    @ViewBuilder private func applications(_ matches: [CenterApp]) -> some View {
        toolbar(count: matches.count)
        VSplitView {
            Group {
                if matches.isEmpty { empty("暂无应用流量") }
                else { applicationTable(matches) }
            }
            .frame(minHeight: 88)
            if let app = matches.first(where: { $0.id == selectedID }) {
                CenterApplicationDetails(app: app) {
                    Button("查看连接") {
                        connectionFilter = CenterQuery(appID: app.id)
                        scope = .all
                    }
                    .disabled(!rows.contains(where: { $0.appID == app.id }))
                    actions(CenterOverrideSeed(app: app))
                }
                .frame(minHeight: 88, idealHeight: 128, maxHeight: 206)
            }
        }
        ActivityFooter(pausedAt: frozen?.time, available: !apps.isEmpty,
                       detail: appFilter.route == nil ? "按本次工作区采样累计，包含已结束连接"
                       : "仅显示正在使用所选线路的应用，流量含该应用的其他线路")
    }

    private func toolbar(count: Int) -> some View {
        HStack(spacing: 8) {
            Menu {
                if scope == .all {
                    Picker("入口", selection: $connectionFilter.entryID) {
                        Text("全部入口").tag(String?.none)
                        ForEach(collection.entries) { entry in
                            Text(entry.name).tag(Optional(entry.localTunID))
                        }
                    }
                    Picker("路径", selection: $connectionFilter.action) {
                        Text("全部路径").tag("")
                        ForEach(RuleAction.allCases, id: \.self) { Text($0.title).tag($0.rawValue) }
                        Text("拒绝").tag("reject")
                    }
                    Picker("协议", selection: $connectionFilter.method) {
                        Text("全部协议").tag("")
                        ForEach(Set(rows.map(\.method)).sorted(), id: \.self) { Text($0).tag($0) }
                    }
                    Toggle("仅本地 TUN", isOn: $connectionFilter.localTunOnly)
                }
                Picker("实际线路", selection: query.route) {
                    Text("全部线路").tag(CenterRouteKey?.none)
                    ForEach((frozen?.summary ?? collection.center.summary).groups) { item in
                        if case let .route(key) = item.id {
                            Text("\(item.subtitle) · \(item.title)").tag(Optional(key))
                        }
                    }
                }
                Picker("状态", selection: query.status) {
                    ForEach(CenterQuery.Status.allCases, id: \.self) { Text($0.rawValue).tag($0) }
                }
                .pickerStyle(.inline)
            } label: {
                Label("筛选", systemImage: query.wrappedValue.constrained
                      ? "line.3.horizontal.decrease.circle.fill" : "line.3.horizontal.decrease.circle")
            }
            .fixedSize()
            Text(scope == .apps ? "\(count) 个应用" : "\(count) 条连接")
                .monospacedDigit()
                .foregroundStyle(Palette.secondary)
            if query.wrappedValue.constrained {
                Button("清除筛选") { query.wrappedValue = CenterQuery(order: query.wrappedValue.order) }
            }
            Spacer(minLength: 0)
            Picker("排序", selection: query.order) {
                ForEach(CenterOrder.allCases.filter { scope == .apps || $0 != .connections }, id: \.self) { option in
                    Text(option.rawValue + (option == .standard ? "" : " ↓")).tag(option)
                }
            }
            .labelsHidden()
            .frame(width: 122)
        }
    }

    private func empty(_ title: String) -> some View {
        Label(query.wrappedValue.constrained ? "没有匹配项" : title, systemImage: "arrow.left.arrow.right")
            .foregroundStyle(Palette.secondary)
            .frame(maxWidth: .infinity, maxHeight: .infinity)
            .activityTable()
    }

    private func connectionTable(_ matches: [CenterRow]) -> some View {
        Table(matches, selection: $selectedID) {
            TableColumn("目标 · 应用") { row in
                HStack(spacing: 5) {
                    CenterIcon(pid: row.isActive ? row.pid : nil, path: row.path, bundle: row.bundle)
                    CenterCell(title: row.target, subtitle: row.appName)
                }
            }.width(min: 95, ideal: 105)
            TableColumn("入口") { row in
                CenterCell(title: row.entryName ?? row.accessLabel,
                           subtitle: row.isActive ? row.method : "已结束")
            }.width(min: 58, ideal: 60)
            TableColumn("线路 · 命中") { row in
                CenterCell(title: row.pathSummary, subtitle: row.hitSummary)
            }.width(min: 80, ideal: 82)
            TableColumn("下载") { row in
                CenterTrafficCell(rate: row.download, bytes: row.downBytes)
            }.width(min: 74, ideal: 74, max: 122)
            TableColumn("上传") { row in
                CenterTrafficCell(rate: row.upload, bytes: row.upBytes)
            }.width(min: 74, ideal: 74, max: 122)
        }
        .contextMenu(forSelectionType: String.self) { ids in
            if let item = matches.first(where: { ids.contains($0.id) }) {
                addRule(CenterOverrideSeed(row: item))
            }
        }
        .tableStyle(.inset(alternatesRowBackgrounds: true))
        .activityTable()
        .id(connectionFilter)
    }

    private func applicationTable(_ matches: [CenterApp]) -> some View {
        Table(matches, selection: $selectedID) {
            TableColumn("应用") { app in
                HStack(spacing: 5) {
                    CenterIcon(pid: app.activeCount > 0 ? app.pid : nil, path: app.path, bundle: app.bundle)
                    CenterCell(title: app.name, subtitle: app.bundle ?? app.signingID ?? app.process ?? "身份未知")
                }
            }.width(min: 100, ideal: 105)
            TableColumn("当前线路") { app in
                let names = app.routes.sorted().joined(separator: "、")
                Text(names.isEmpty ? (app.activeCount == 0 ? "—" : "未知") : names)
                    .lineLimit(1).truncationMode(.middle).help(names)
            }.width(min: 62, ideal: 64)
            TableColumn("活动 / 累计") { app in
                Text("\(app.activeCount) / \(app.count)").monospacedDigit()
            }.width(min: 80, ideal: 80)
            TableColumn("下载") { app in
                CenterTrafficCell(rate: app.download, bytes: app.downBytes)
            }.width(min: 74, ideal: 74, max: 122)
            TableColumn("上传") { app in
                CenterTrafficCell(rate: app.upload, bytes: app.upBytes)
            }.width(min: 74, ideal: 74, max: 122)
        }
        .contextMenu(forSelectionType: String.self) { ids in
            if let item = matches.first(where: { ids.contains($0.id) }) {
                addRule(CenterOverrideSeed(app: item))
            }
        }
        .tableStyle(.inset(alternatesRowBackgrounds: true))
        .activityTable()
        .id(appFilter)
    }

    private func addRule(_ item: CenterOverrideSeed?) -> some View {
        Button(item?.futureTunOnly == true ? "为本地 TUN 添加规则…" : "添加分流规则", systemImage: "plus") { seed = item }
            .disabled(item == nil)
            .help(item == nil ? "请在具体连接中核对入口和匹配信息" : "选择匹配方式和分流动作")
    }

    @ViewBuilder private func actions(_ item: CenterOverrideSeed?) -> some View {
        addRule(item)
        Button("收起详情", systemImage: "xmark.circle") { selectedID = nil }
            .labelStyle(.iconOnly)
            .buttonStyle(.plain)
    }
}
