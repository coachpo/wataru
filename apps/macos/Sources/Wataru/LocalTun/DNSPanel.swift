import SwiftUI

struct LocalTunDNSPanel: View {
    let settings: LocalTunSettings
    let collection: EntryCollection
    @State private var saved = LocalTunDNSSettings()
    @State private var issue: String?
    @State private var editing = false
    @State private var resetting = false

    private var runtime: LocalTunRuntime { collection.localTun }
    private var store: ConfigStore { collection.primary.store }
    private var scopeIssue: String? {
        do {
            try saved.validate(domains: settings.domains, networks: settings.networks)
            return nil
        } catch { return error.localizedDescription }
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 12) {
            HStack {
                FormCaption("DNS 与 Fake-IP")
                Spacer()
                if issue != nil {
                    Button("重新读取 DNS 设置", action: load)
                    Button("重置 DNS…") { resetting = true }.disabled(runtime.isRunning || runtime.busy)
                } else {
                    Button("编辑 DNS…") { editing = true }
                        .disabled(runtime.isRunning || runtime.busy)
                }
            }
            if let issue {
                FieldNote(issue, warning: true)
            } else {
                GroupCard {
                    SettingRow(title: "Fake-IP 分域 DNS") {
                        Text(settings.fakeIP ? "开启 · \(settings.domains.count) 个后缀" : "关闭")
                    }
                    Divider()
                    SettingRow(title: "地址池") {
                        VStack(alignment: .leading, spacing: 2) {
                            Text("198.18.0.0/15 · fd7a:7761:7461:7275::/64").font(.body.monospaced())
                            Text("每个地址族最多 \(saved.poolSize) 条有效映射 · \(saved.ttl) 秒")
                        }
                    }
                    Divider()
                    SettingRow(title: "默认 DNS 策略") {
                        Text(saved.mode.title + " · \(saved.rules.count) 条规则 · 排除 \(saved.exclude.count) 个后缀")
                    }
                }
                FieldNote("在「接管与入口」开关 Fake-IP 并设定分域范围。代理连接保留域名交给 SOCKS5h；应用自行使用 DoH、DoT 或固定 IP 时，可能不经过这里。")
                if let scopeIssue { FieldNote(scopeIssue, warning: true) }
                if !saved.rules.isEmpty || !saved.exclude.isEmpty || !saved.upstreams.isEmpty {
                    DisclosureGroup("查看已保存的 DNS 规则与上游") {
                        VStack(alignment: .leading, spacing: 6) {
                            if !saved.upstreams.isEmpty { Text("指定解析器：" + saved.upstreams.joined(separator: "、")) }
                            if !saved.exclude.isEmpty { Text("排除后缀：" + saved.exclude.joined(separator: "、")) }
                            ForEach(saved.rules.indices, id: \.self) { index in
                                let rule = saved.rules[index]
                                Text("\(index + 1). \(rule.suffix) → \(rule.mode.title)")
                            }
                        }.frame(maxWidth: .infinity, alignment: .leading)
                    }
                }
                if runtime.isRunning {
                    FieldNote("请先停止本地 TUN 再编辑 DNS。切换网络后需重新启动，以更新引导解析器。")
                }
            }
            LocalTunDNSCacheView(cache: runtime.dnsCache)
        }
        .onAppear(perform: load)
        .onChange(of: store.directory) { load() }
        .sheet(isPresented: $editing, onDismiss: load) {
            DNSEditor(scope: settings, store: store, original: saved) { saved = $0 }
        }
        .confirmationDialog("重置无法载入的 DNS 设置？", isPresented: $resetting, titleVisibility: .visible) {
            Button("重置 DNS 设置", role: .destructive) {
                do {
                    try LocalTunDNSSettings.resetInvalid(in: store)
                    load()
                } catch { issue = error.localizedDescription }
            }
            Button("取消", role: .cancel) {}
        } message: {
            Text("将用默认值替换损坏的 DNS 设置。接管范围、代理入口和分流规则保持不变。")
        }
    }

    private func load() {
        do {
            saved = try LocalTunDNSSettings.load(from: store)
            issue = nil
        } catch { issue = "无法载入本地 TUN 的 DNS 设置。\(error.localizedDescription)" }
    }
}

private struct DNSEditor: View {
    @Environment(\.dismiss) private var dismiss
    let scope: LocalTunSettings
    let store: ConfigStore
    let original: LocalTunDNSSettings
    let onSave: (LocalTunDNSSettings) -> Void
    @State private var draft: LocalTunDNSSettings
    @State private var ttl: String
    @State private var capacity: String
    @State private var upstreams: String
    @State private var exclusions: String
    @State private var issue: String?

    init(scope: LocalTunSettings, store: ConfigStore, original: LocalTunDNSSettings,
         onSave: @escaping (LocalTunDNSSettings) -> Void) {
        self.scope = scope
        self.store = store
        self.original = original
        self.onSave = onSave
        _draft = State(initialValue: original)
        _ttl = State(initialValue: String(original.ttl))
        _capacity = State(initialValue: String(original.poolSize))
        _upstreams = State(initialValue: original.upstreams.joined(separator: ", "))
        _exclusions = State(initialValue: original.exclude.joined(separator: ", "))
    }

    private var candidate: LocalTunDNSSettings {
        func list(_ value: String) -> [String] {
            value.split { $0 == "," || $0 == "，" || $0.isWhitespace }.map { $0.lowercased() }
        }
        var result = draft
        result.ttl = Int(ttl) ?? 0
        result.poolSize = Int(capacity) ?? 0
        result.upstreams = list(upstreams)
        result.exclude = list(exclusions)
        result.rules = draft.rules.map {
            .init(suffix: $0.suffix.trimmingCharacters(in: .whitespacesAndNewlines).lowercased(), mode: $0.mode)
        }
        return result
    }

    private var validation: String? {
        do {
            try candidate.validate(domains: scope.domains, networks: scope.networks)
            return nil
        } catch { return error.localizedDescription }
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 14) {
            Text("本地 TUN 的 DNS 设置").font(.title2.bold())
            ScrollView {
                VStack(alignment: .leading, spacing: 12) {
                    GroupCard {
                        SettingRow(title: "映射有效期（秒）") {
                            TextField("5–3600", text: $ttl).accessibilityLabel("映射有效期（秒）")
                        }
                        Divider()
                        SettingRow(title: "每族映射上限") {
                            TextField("256–65532", text: $capacity).accessibilityLabel("每族映射上限")
                        }
                        Divider()
                        SettingRow(title: "排除后缀") {
                            TextField("如 printer.example.org", text: $exclusions, axis: .vertical)
                                .lineLimit(1...4).accessibilityLabel("Fake-IP 排除后缀")
                        }
                    }
                    FieldNote("内网和特殊后缀（如 local、lan）不能纳入接管。排除接管范围内的子域时，须另有明确的本地直连规则，否则拒绝解析。")
                    FormCaption("解析位置")
                    Toggle("允许本地 IP、CIDR 和 GeoIP 规则查询域名地址", isOn: Binding(
                        get: { draft.matchAddresses == true }, set: { draft.matchAddresses = $0 ? true : nil }))
                    FieldNote("默认只用已有地址。开启后，匹配到地址类条件时会将域名交给该后缀选定的解析器；仅代理侧解析或查询失败时拒绝此次判定，不改走直连。代理仍转交原域名。")
                    GroupCard {
                        SettingRow(title: "未命中时") { picker("默认 DNS 策略", $draft.mode) }
                        Divider()
                        SettingRow(title: "指定解析器") {
                            TextField("IPv4 或 IPv6，多个用逗号分隔", text: $upstreams, axis: .vertical)
                                .lineLimit(1...4).accessibilityLabel("指定解析器地址")
                        }
                    }
                    FieldNote("本地或指定解析器只用于直连和允许的地址判断。仅代理侧解析时，依赖本机解析的请求会失败，不会改走直连。")
                    HStack {
                        FormCaption("按域名后缀 · 首条匹配")
                        Spacer()
                        Button("添加 DNS 规则", systemImage: "plus") {
                            draft.rules.append(.init())
                        }.disabled(draft.rules.count >= 128)
                    }
                    if !draft.rules.isEmpty {
                        GroupCard {
                            ForEach(draft.rules.indices, id: \.self) { index in
                                if index > 0 { Divider() }
                                rule(at: index)
                            }
                        }
                    }
                }.textFieldStyle(.roundedBorder)
            }
            if let error = validation ?? issue { FieldNote(error, warning: true) }
            HStack {
                Button("取消") { dismiss() }.keyboardShortcut(.cancelAction)
                Spacer()
                Text("与接管范围分开保存，下次启动生效。").font(.callout).foregroundStyle(Palette.secondary)
                Button("保存 DNS", action: save)
                    .disabled(validation != nil || candidate == original)
                    .keyboardShortcut(.defaultAction)
            }
        }
        .onChange(of: candidate) { issue = nil }
        .interactiveDismissDisabled(candidate != original)
        .padding(20)
        .frame(width: 620, height: 610)
        .background(Palette.canvas)
    }

    private func rule(at index: Int) -> some View {
        let title = "DNS 规则 \(index + 1)"
        let item = Binding<LocalTunDNSSettings.Rule>(
            get: { draft.rules.indices.contains(index) ? draft.rules[index] : .init() },
            set: { if draft.rules.indices.contains(index) { draft.rules[index] = $0 } }
        )
        return HStack {
            Text("\(index + 1)").monospacedDigit()
            TextField("example.org", text: item.suffix).accessibilityLabel("\(title) 后缀")
            picker("\(title) 解析位置", item.mode)
            LocalTunReorder(name: title, index: index, items: $draft.rules)
            Button("删除 \(title)", systemImage: "trash", role: .destructive) {
                guard draft.rules.indices.contains(index) else { return }
                draft.rules.remove(at: index)
            }.labelStyle(.iconOnly)
        }.padding(10)
    }

    private func picker(_ title: String, _ selection: Binding<LocalTunDNSSettings.Mode>) -> some View {
        Picker(title, selection: selection) {
            ForEach(LocalTunDNSSettings.Mode.allCases, id: \.self) { mode in
                Text(mode.title).tag(mode)
            }
        }.labelsHidden().fixedSize()
    }

    private func save() {
        do {
            let value = candidate
            try value.save(to: store, replacing: original, scope: scope)
            onSave(value)
            dismiss()
        } catch { issue = error.localizedDescription }
    }
}
