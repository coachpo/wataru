import SwiftUI

struct PolicyDataView: View {
    @Environment(AppModel.self) private var model
    @Binding var draft: PolicyDraft
    @State private var updating = false
    @State private var updatedVersion: String?
    @State private var issue: String?
    let version: String?
    let updated: () -> Void

    var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 14) {
                FormCaption("DNS 分流")
                GroupCard {
                    TextSetting("出口 DNS", field: "dnsServers", value: $draft.resolvers,
                                placeholder: "1.1.1.1, 2606:4700:4700::1111",
                                errors: draft.resolverError.map { ["dnsServers": $0] } ?? [:], icon: "network")
                }
                FieldNote("独立 DNS 代理按分流规则选择本地或出口解析。出口 DNS 留空时使用 1.1.1.1 和 2606:4700:4700::1111。")
                FieldNote("远端 IP 隧道使用 UU、Cloudflare 或按域名拨号的通用 TCP 时，需在「设置 → 入口」启用独立 DNS 代理，防止断线后无法解析线路地址。仅使用 IP 拨号时可不选，系统 DNS 将通过隧道到出口。")
                FieldNote("没有需要接管的 IP 路由时无法建立远端 IP 隧道，请更改策略或切换接管方式。")
                FieldNote("手动与系统代理收到域名后，代理目标交给出口系统解析。透明代理本身不接管 DNS。可在「设置 → 入口」单独配置。")
                FormCaption("GeoSite 与 GeoIP")
                GroupCard {
                    SettingRow(title: "数据库版本", icon: "externaldrive") {
                        Text(updatedVersion ?? version ?? model.snapshot.metrics?.databaseVersion ?? "未知")
                            .textSelection(.enabled)
                    }
                    if let active = model.snapshot.metrics?.databaseVersion {
                        Divider()
                        SettingRow(title: "运行中版本") { Text(active).textSelection(.enabled) }
                    }
                    Divider()
                    HStack {
                        if updating {
                            ProgressView().controlSize(.small)
                            Text("正在更新…")
                        } else if let updatedVersion {
                            Text("已更新到 \(updatedVersion)").foregroundStyle(Palette.positive)
                        }
                        Spacer()
                        Button("在线更新", systemImage: "arrow.triangle.2.circlepath", action: update)
                            .disabled(updating || !model.canEdit)
                            .controlSize(.large)
                    }
                    .padding(12)
                }
                if let issue { FieldNote(issue, warning: true) }
                FieldNote("数据更新与分流草稿分开保存。更新成功后运行中的客户端会重新加载；更新失败时保留上次有效数据。")
            }
            .padding(3)
        }
        .scrollBounceBehavior(.basedOnSize)
    }

    private func update() {
        updating = true
        issue = nil
        Task {
            defer { updating = false }
            do {
                updatedVersion = try await model.updateRuleDatabase()
                updated()
            } catch {
                updatedVersion = nil
                issue = "未确认更新：\(error.localizedDescription)"
            }
        }
    }
}

struct LearnedPathsView: View {
    @Environment(AppModel.self) private var model
    @State private var clearing = false
    @State private var issue: String?
    let addRule: (PolicyRule) -> Void

    private var learned: [LearnedPath]? { model.snapshot.metrics?.learned }

    var body: some View {
        VStack(alignment: .leading, spacing: 12) {
            HStack {
                FormCaption("已学习的路径")
                Spacer()
                Button("清除临时结果", systemImage: "trash", action: clear)
                    .controlSize(.large)
                    .disabled(clearing || !model.canEdit || learned?.isEmpty != false)
            }
            if let network = model.snapshot.metrics?.routingTitle {
                Text("当前网络：\(network)").foregroundStyle(Palette.secondary).textSelection(.enabled)
            }
            FieldNote("临时结果按目标、端口和网络等上下文失效。固定为规则会在草稿首行创建适用于所有网络、端口与应用的精确目标规则。")
            if let issue { FieldNote(issue, warning: true) }
            if let learned, !learned.isEmpty {
                ScrollView {
                    LazyVStack(alignment: .leading, spacing: 0) {
                        ForEach(learned, id: \.self) { entry in
                            row(entry)
                            Divider()
                        }
                    }
                }
            } else {
                ContentUnavailableView(learned == nil ? "暂无可用样本" : "此网络尚无临时结果",
                                       systemImage: "clock.arrow.circlepath")
            }
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)
    }

    private func row(_ entry: LearnedPath) -> some View {
        let action = RuleAction(rawValue: entry.action)?.title ?? "未知"
        return HStack {
            VStack(alignment: .leading, spacing: 4) {
                Text("\(authority(entry.host, entry.port)) → \(action)")
                    .font(.headline)
                Text("\(entry.protocol ?? "未知协议") · 应用：\(entry.app ?? "未知") · 到期：\(ActivityFormat.localTime(entry.expiresAt))")
                    .font(.callout)
                    .foregroundStyle(Palette.secondary)
            }
            .lineLimit(1).truncationMode(.middle)
            .help(entry.host)
            Spacer()
            Button("固定为规则") {
                guard let rule = entry.rule,
                      let expiry = ActivityFormat.timestamp(entry.expiresAt), expiry > .now,
                      model.snapshot.metrics?.networkID == entry.networkID,
                      learned?.contains(entry) == true else {
                    model.refresh()
                    issue = "临时路径已失效，请刷新后重试。"
                    return
                }
                addRule(rule)
            }
            .disabled(!model.canEditDraft || RuleAction(rawValue: entry.action) == nil || clearing)
        }
        .padding(.vertical, 10)
    }

    private func clear() {
        clearing = true
        issue = nil
        Task {
            defer { clearing = false }
            do { try await model.clearLearning() }
            catch { issue = "未确认清除：\(error.localizedDescription)" }
        }
    }
}
