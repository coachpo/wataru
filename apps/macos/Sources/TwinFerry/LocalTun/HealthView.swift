import SwiftUI

struct LocalTunHealthView: View {
    let collection: EntryCollection
    let settings: LocalTunSettings
    @State private var config = LocalTunHealthConfig()
    @State private var editing = false
    @State private var confirming = false
    @State private var issue: String?
    @State private var loaded = false

    private var health: LocalTunHealth { collection.localTun.health }
    private var editable: Bool { !collection.localTun.ownsCapture && !health.checking }
    private var effective: LocalTunSettings {
        (try? collection.recommended.plan(for: settings, in: collection)
            .healthSettings(additionalTargets: collection.subscriptions.activeTargets)) ?? settings
    }
    private var members: [ProxyEntry] {
        let ids = health.periodic ? Set(health.members.map(\.id)) : Set(effective.groups.filter(\.enabled).flatMap(\.members))
        return collection.entries.filter { ids.contains($0.localTunID) }
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 10) {
            HStack {
                FormCaption("成员健康检查 · URL-Test")
                Spacer()
                if health.checking { ProgressView().controlSize(.small) }
                Button("设置检查…") { editing = true }
                    .disabled(!editable || !loaded)
                Button("立即检查…") { confirming = true }
                    .disabled(!loaded || members.isEmpty || health.checking || config.target.url.isEmpty || collection.localTun.busy)
            }
            if config.enabled {
                FieldNote("本地 TUN 运行时通过组员的代理链路检查 \(config.target.targetComponents?.host ?? "")。首轮检查通过前不使用未知成员；没有可用成员时不改走直连。")
            } else {
                FieldNote("未启用周期检查。自动组只参考新连接的建链表现；手动检查仅展示结果，不参与选路。")
            }
            if !members.isEmpty {
                GroupCard {
                    ForEach(members) { member in
                        memberRow(member)
                    }
                }
            }
            if let message = issue ?? health.issue {
                FieldNote(message, warning: true)
                if !loaded { Button("重新读取检查设置", action: load) }
            }
        }
        .onAppear(perform: load)
        .sheet(isPresented: $editing) {
            HealthEditor(config: config) { candidate in
                guard editable else { throw CaptureFailure("请先停止本地 TUN。") }
                try candidate.save(to: collection.primary.store, replacing: config)
                health.stop()
                config = candidate
                issue = nil
            }
        }
        .alert("通过组内代理检查目标？", isPresented: $confirming) {
            Button("检查") {
                do {
                    try health.refresh(settings: effective, in: collection, using: config)
                    issue = nil
                } catch { issue = error.localizedDescription }
            }
            Button("取消", role: .cancel) {}
        } message: {
            Text("经符合条件的入口向 \(config.target.targetComponents?.host ?? "") 发送 HTTPS 请求，预期状态 \(config.target.expectedStatus)。不重放业务数据。")
        }
    }

    private func memberRow(_ member: ProxyEntry) -> some View {
        HStack {
            Text(member.name).lineLimit(1)
            Spacer()
            if health.workspace == collection.primary.store.directory, let sample = health.samples[member.localTunID],
               sample.belongs(to: member.model.snapshot.instance) {
                Text(sample.title)
                    .foregroundStyle(sample.ok ? Palette.positive : Palette.secondary)
                if let latency = sample.latencyMs {
                    Text("\(latency) ms").monospacedDigit()
                } else if let stage = sample.stage {
                    Text(stage.title)
                    if let status = sample.statusCode { Text("HTTP \(status)") }
                }
                Text(sample.ok ? "连续成功 \(sample.successes)" : "连续失败 \(sample.failures)")
                Text(Date(timeIntervalSince1970: Double(sample.checkedAtMs) / 1000), style: .time)
                    .monospacedDigit()
            } else {
                Text(member.model.snapshot.state == .listening ? "暂无有效结果" : "未监听")
                    .foregroundStyle(Palette.secondary)
            }
        }
        .font(.callout)
        .padding(10)
    }

    private func load() {
        do {
            config = try LocalTunHealthConfig.load(from: collection.primary.store)
            loaded = true
            issue = nil
        } catch {
            loaded = false
            issue = "无法读取健康检查设置，请核对本工作区的配置。"
        }
    }
}

private struct HealthEditor: View {
    @Environment(\.dismiss) private var dismiss
    @State private var draft: LocalTunHealthConfig
    @State private var issue: String?
    let save: (LocalTunHealthConfig) throws -> Void

    init(config: LocalTunHealthConfig, save: @escaping (LocalTunHealthConfig) throws -> Void) {
        _draft = State(initialValue: config)
        self.save = save
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 14) {
            Text("成员健康检查").font(.title2.bold())
            LabeledContent("HTTPS 目标") {
                TextField("https://…", text: $draft.target.url).labelsHidden()
            }
            FieldNote("使用无需登录的地址。完整网址会保存在此工作区，不随策略组导出。检查经过实际代理链路，不跟随重定向。")
            HStack {
                TextField("预期状态码", text: $draft.target.expectedStatus).frame(width: 142)
                Spacer()
                number("超时（秒）", $draft.thresholds.timeoutSeconds, range: 1...75)
            }
            Toggle("允许本地 TUN 运行时自动向该目标发送周期检查", isOn: $draft.enabled)
            Grid(alignment: .leading, horizontalSpacing: 16, verticalSpacing: 10) {
                GridRow {
                    number("间隔（秒）", $draft.thresholds.intervalSeconds, range: 5...86400)
                    number("切换容差（毫秒）", $draft.thresholds.toleranceMs, range: 0...10000)
                }
                GridRow {
                    number("连续失败次数", $draft.thresholds.failures, range: 1...20)
                    number("连续恢复次数", $draft.thresholds.recoveries, range: 1...20)
                }
                GridRow {
                    number("最短保持（秒）", $draft.thresholds.holdSeconds, range: 0...86400)
                    Toggle("恢复后优先主线路", isOn: $draft.thresholds.preferPrimary)
                }
            }.disabled(!draft.enabled)
            FieldNote("间隔从上轮结束起算。切换只影响新连接。取消「恢复后优先主线路」时，故障转移组继续使用当前可用成员。")
            if let message = draft.error ?? issue { FieldNote(message, warning: true) }
            HStack {
                Spacer()
                Button("取消") { dismiss() }.keyboardShortcut(.cancelAction)
                Button(draft.enabled ? "保存并允许周期检查" : "保存检查设置") {
                    do { try save(draft); dismiss() }
                    catch { issue = "保存失败：\(error.localizedDescription)" }
                }
                .disabled(draft.error != nil)
            }
        }
        .padding(22)
        .frame(width: 610)
        .textFieldStyle(.roundedBorder)
        .interactiveDismissDisabled()
    }

    private func number(_ title: String, _ value: Binding<Int>, range: ClosedRange<Int>) -> some View {
        HStack {
            Text(title)
            TextField(title, value: value, format: .number.grouping(.never))
                .labelsHidden().frame(width: 72)
            Stepper(title, value: value, in: range).labelsHidden()
        }
        .help("\(range.lowerBound)–\(range.upperBound)")
    }
}
