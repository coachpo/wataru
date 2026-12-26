import SwiftUI

struct SubscriptionInput: Equatable {
    enum Location: String, CaseIterable {
        case file = "本地文件", url = "HTTPS 地址"
    }

    var draft: SubscriptionDraft
    var location: Location
    var automatic: Bool
    var minutes: String

    init(_ draft: SubscriptionDraft) {
        self.draft = draft
        location = draft.file == nil && !draft.url.isEmpty ? .url : .file
        automatic = draft.intervalMinutes > 0
        minutes = automatic ? String(draft.intervalMinutes) : "1440"
    }

    var behaviors: [SubscriptionBehavior] {
        switch draft.format {
        case .yaml: [.config, .domain, .ipcidr, .classical]
        case .text: [.domain, .ipcidr, .classical]
        case .mrs: [.domain, .ipcidr]
        }
    }

    mutating func format(_ value: SubscriptionFormat) {
        draft.format = value
        if !behaviors.contains(draft.behavior) { draft.behavior = .domain }
    }

    mutating func select(_ url: URL) {
        draft.file = url
        switch url.pathExtension.lowercased() {
        case "mrs": format(.mrs)
        case "yaml", "yml": format(.yaml)
        case "txt", "list": format(.text)
        default: break
        }
    }

    static func host(_ value: String) -> String? {
        guard (try? SubscriptionDraft.validateAddress(value)) != nil else { return nil }
        return URL(string: value, encodingInvalidCharacters: false)?.host
    }

    var supportsNoResolve: Bool { draft.behavior == .ipcidr || draft.behavior == .classical }

    var supportsResolution: Bool {
        draft.behavior == .config || (supportsNoResolve && !draft.noResolve)
    }

    var supportsDownload: Bool { location == .url || draft.behavior == .config }

    mutating func selectDownloadEntry(_ id: String?) {
        if draft.downloadEntry != id { draft.approvedResolver = nil }
        draft.downloadEntry = id
    }

    @MainActor
    func downloadIssue(in collection: EntryCollection) -> String? {
        if location == .url, draft.downloadEntry == nil, collection.localTun.ownsCapture {
            return "接管期间不直接下载，请选择已启动的代理入口。"
        }
        guard supportsDownload, let id = draft.downloadEntry else { return nil }
        guard let entry = collection.entries.first(where: { $0.localTunID == id }) else {
            return "下载入口已移除，请重新选择。"
        }
        do {
            _ = try LocalTunSettings.eligibleEntry(entry)
            return nil
        } catch { return error.localizedDescription }
    }

    var intervalError: String? {
        guard automatic else { return nil }
        guard let value = Int(minutes), (15...43200).contains(value) else {
            return "请输入 15 到 43200 之间的整数。"
        }
        return nil
    }

    var nameError: String? {
        let value = draft.name.trimmingCharacters(in: .whitespacesAndNewlines)
        if draft.name.isEmpty { return nil }
        return (1...80).contains(value.count) && value.rangeOfCharacter(from: .controlCharacters) == nil
            ? nil : "名称应为 1 到 80 个字符，不含控制符。"
    }

    /// 已切走的输入可以在编辑中切回来，但不能作为另一种来源一并提交。
    var candidate: SubscriptionDraft? {
        var next = draft
        next.name = draft.name.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !next.name.isEmpty, nameError == nil, behaviors.contains(draft.behavior), intervalError == nil else { return nil }
        switch location {
        case .url:
            next.url = draft.url.trimmingCharacters(in: .whitespacesAndNewlines)
            guard Self.host(next.url) != nil else { return nil }
            next.file = nil
        case .file:
            guard next.file?.isFileURL == true else { return nil }
            next.url = ""
        }
        next.intervalMinutes = automatic ? (Int(minutes) ?? 0) : 0
        next.noResolve = supportsNoResolve && draft.noResolve
        next.allowResolve = supportsResolution && draft.allowResolve
        if !supportsDownload { next.downloadEntry = nil }
        if next.downloadEntry == nil { next.approvedResolver = nil }
        else if next.approvedResolver != "cloudflare" { return nil }
        return next
    }
}

struct SubscriptionInputFields: View {
    @Binding var input: SubscriptionInput
    let collection: EntryCollection
    let choose: () -> Void

    private var draft: SubscriptionDraft { input.draft }

    var body: some View {
        VStack(alignment: .leading, spacing: 12) {
            GroupCard {
                SettingRow(title: "名称", error: input.nameError) {
                    TextField("规则源名称", text: $input.draft.name).labelsHidden()
                }
                Divider()
                SettingRow(title: "读取方式") {
                    Picker("读取方式", selection: $input.location) {
                        ForEach(SubscriptionInput.Location.allCases, id: \.self) { Text($0.rawValue).tag($0) }
                    }
                    .labelsHidden()
                    .pickerStyle(.segmented)
                }
                Divider()
                location
                Divider()
                SettingRow(title: "格式") {
                    Picker("格式", selection: Binding(get: { draft.format }, set: { input.format($0) })) {
                        ForEach(SubscriptionFormat.allCases, id: \.self) { Text($0.label).tag($0) }
                    }
                    .pickerStyle(.segmented)
                    .labelsHidden()
                }
                Divider()
                SettingRow(title: "规则类型") {
                    Picker("规则类型", selection: $input.draft.behavior) {
                        ForEach(input.behaviors, id: \.self) { behavior in
                            Text("\(behavior.label) · \(behavior.rawValue)").tag(behavior)
                        }
                    }
                    .labelsHidden()
                }
            }
            if draft.format == .yaml {
                FieldNote("含 rules 的 YAML 选「完整配置」；仅含 payload 的规则集按内容选择域名、IP 网段或混合规则。")
            }
            if input.supportsDownload { downloader }
            GroupCard {
                SettingRow(title: "更新") {
                    Toggle("自动更新", isOn: $input.automatic)
                }
                if input.automatic {
                    Divider()
                    SettingRow(title: "检查间隔", error: input.intervalError) {
                        HStack {
                            TextField("分钟数", text: $input.minutes).labelsHidden().frame(width: 92)
                            Text("分钟")
                            if input.minutes != "1440" {
                                Button("重置为 24 小时") { input.minutes = "1440" }
                                    .buttonStyle(.link)
                            }
                        }
                    }
                }
                if input.supportsNoResolve {
                    Divider()
                    SettingRow(title: "IP 匹配") {
                        Toggle("不额外解析域名（no-resolve）", isOn: $input.draft.noResolve)
                    }
                }
                if input.supportsResolution {
                    Divider()
                    SettingRow(title: "解析授权") {
                        Toggle("允许 IP 规则使用本机网络的 DNS", isOn: $input.draft.allowResolve)
                    }
                }
            }
            if input.supportsResolution {
                FieldNote("不带 no-resolve 的 IP 规则可能把域名发给当前网络的 DNS。未获授权时，需解析的规则将无法启用。")
            }
            if input.automatic {
                FieldNote("仅在Wataru运行期间定期检查。新地址或未绑定的策略需重新确认。")
            }
        }
        .textFieldStyle(.roundedBorder)
    }

    private var downloader: some View {
        let entries = collection.entries.filter { !$0.model.config.proxy.isFixed }
        return GroupCard {
            SettingRow(title: input.location == .file ? "关联规则集下载" : "HTTPS 下载路径",
                       error: input.downloadIssue(in: collection)) {
                Picker("HTTPS 下载路径", selection: Binding(
                    get: { draft.downloadEntry },
                    set: { input.selectDownloadEntry($0) }
                )) {
                    Text("直接下载").tag(nil as String?)
                    if let id = draft.downloadEntry, !entries.contains(where: { $0.localTunID == id }) {
                        Text("原入口不可用").tag(Optional(id)).disabled(true)
                    }
                    ForEach(entries) { entry in
                        Text("通过 \(entry.name)").tag(Optional(entry.localTunID))
                    }
                }
                .labelsHidden()
            }
            if draft.downloadEntry != nil {
                Divider()
                VStack(alignment: .leading, spacing: 6) {
                    Toggle("同意经此入口使用 Cloudflare 1.1.1.1 加密 DNS 核对订阅主机名", isOn: Binding(
                        get: { draft.approvedResolver == "cloudflare" },
                        set: { input.draft.approvedResolver = $0 ? "cloudflare" : nil }
                    ))
                    FieldNote("适用于本来源及已批准的关联下载。解析或代理失败时不会改为直连。")
                }
                .padding(12)
            } else if input.location == .file && collection.localTun.ownsCapture {
                FieldNote("接管期间不直接下载。如果文件引用网络规则集，请选择已启动的代理入口。")
                    .padding(12)
            }
        }
    }

    @ViewBuilder private var location: some View {
        if input.location == .file {
            SettingRow(title: "规则文件") {
                HStack {
                    Text(draft.file?.lastPathComponent ?? "未选择")
                        .foregroundStyle(Palette.secondary)
                        .lineLimit(1).truncationMode(.middle)
                    Spacer()
                    Button("选择文件…", action: choose)
                }
            }
        } else {
            let value = draft.url.trimmingCharacters(in: .whitespacesAndNewlines)
            let host = SubscriptionInput.host(value)
            SettingRow(title: "订阅地址",
                       error: !value.isEmpty && host == nil ? "请使用标准 HTTPS 地址（端口 443），不含账号、密码或片段。" : nil) {
                SecureField("粘贴 HTTPS 地址", text: $input.draft.url)
                    .labelsHidden()
                    .privacySensitive()
                if let host { Text(host).font(.caption).foregroundStyle(Palette.secondary).textSelection(.enabled) }
            }
        }
    }
}
