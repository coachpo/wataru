import Network
import SwiftUI
import UniformTypeIdentifiers

extension LocalTunRuleKind {
    var title: String {
        switch self {
        case .keyword: "域名关键词"
        case .port: "目标端口"
        case .process: "进程名"
        case .bundle: "应用 Bundle ID"
        default: RuleKind(rawValue: rawValue)?.title ?? rawValue
        }
    }

    var example: String {
        switch self {
        case .keyword: "example"
        case .port: "443 或 8000-8090"
        case .process: "Example Helper"
        case .bundle: "com.example.client"
        default: RuleKind(rawValue: rawValue)?.example ?? ""
        }
    }

    var isGroup: Bool { self == .geoip || self == .geosite }
    var isApplication: Bool { self == .process || self == .bundle }
}

extension LocalTunRule {
    /// 仅检查输入格式，匹配、顺序及实际选路由同一策略引擎判定。
    var validationError: String? {
        guard !value.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty,
              value.rangeOfCharacter(from: .controlCharacters) == nil else { return "请填写匹配值。" }
        switch type {
        case .domain, .suffix:
            let host = type == .suffix && value.hasPrefix(".") ? String(value.dropFirst()) : value
            let name = host.hasSuffix(".") ? String(host.dropLast()) : host
            guard !name.contains(where: { $0.isWhitespace || "/?#@\\%:[]*".contains($0) }),
                  let ascii = URL(string: "https://\(name)")?.host, IPv4Address(ascii) == nil,
                  ascii.utf8.count <= 253,
                  ascii.split(separator: ".", omittingEmptySubsequences: false).allSatisfy({
                      (1...63).contains($0.utf8.count) && $0.allSatisfy { $0.isLetter || $0.isNumber || "-_".contains($0) }
                  }) else { return "请填写域名，不含协议、端口、路径或通配符。" }
        case .ip, .cidr:
            let parts = value.split(separator: "/", omittingEmptySubsequences: false)
            let address = String(parts[0])
            let v6 = IPv6Address(address)
            guard !value.contains("%"), parts.count == (type == .ip ? 1 : 2),
                  IPv4Address(address) != nil || v6 != nil else { return "请检查地址格式，例如 \(type.example)。" }
            if type == .cidr {
                let lengths = v6 == nil ? 0...32 : (v6?.isIPv4Mapped == true ? 96...128 : 0...128)
                guard let length = Int(parts[1]), String(length) == parts[1], lengths.contains(length) else {
                    return "请检查 CIDR 前缀长度。"
                }
            }
        case .geoip, .geosite:
            if !["cn", "foreign"].contains(value.lowercased()) { return "请选择有效的数据分组。" }
        case .port:
            let parts = value.split(separator: "-", omittingEmptySubsequences: false)
            let ports = parts.compactMap { Int($0) }
            guard parts.count <= 2, parts.count == ports.count,
                  parts.allSatisfy({ $0.utf8.count <= 5 && $0.utf8.allSatisfy { (48...57).contains($0) } }),
                  let first = ports.first, let last = ports.last, 1 <= first, first <= last, last <= 65535 else {
                return "请填写 1–65535 内的端口或从小到大的范围，如 8000-8090。"
            }
        case .process, .bundle, .keyword: break
        }
        return nil
    }
}

struct LocalTunRuleEditor: View {
    @State private var rule: LocalTunRule
    @State private var choosingApplication = false
    @State private var appIssue: String?
    @State private var confirmDiscard = false

    let original: LocalTunRule
    let settings: LocalTunSettings
    let collection: EntryCollection
    let close: (LocalTunRule?) -> Void

    init(rule: LocalTunRule, settings: LocalTunSettings, collection: EntryCollection,
         close: @escaping (LocalTunRule?) -> Void) {
        _rule = State(initialValue: rule)
        original = rule
        self.settings = settings
        self.collection = collection
        self.close = close
    }

    private var existing: Bool { settings.rules.contains { $0.id == original.id } }
    private var validTarget: Bool {
        settings.validTarget(rule.entry, in: collection, enabled: rule.enabled)
    }
    private var canSave: Bool {
        rule.validationError == nil && validTarget && (!existing || rule != original)
            && !collection.localTun.busy
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 16) {
            HStack {
                Text(existing ? "编辑规则" : "新建规则").font(.title2.bold())
                Spacer()
                Toggle("启用", isOn: $rule.enabled).toggleStyle(.switch)
            }
            ScrollView {
                VStack(alignment: .leading, spacing: 12) {
                    GroupCard {
                        SettingRow(title: "匹配方式") {
                            Picker("匹配方式", selection: $rule.type) {
                                ForEach(LocalTunRuleKind.allCases, id: \.self) { Text($0.title).tag($0) }
                            }
                            .labelsHidden()
                            .onChange(of: rule.type) { old, new in
                                appIssue = nil
                                if old.isGroup != new.isGroup { rule.value = new.isGroup ? "cn" : "" }
                            }
                        }
                        Divider()
                        SettingRow(title: "匹配值", error: appIssue ?? (rule.value.isEmpty ? nil : rule.validationError)) {
                            valueField
                        }
                        Divider()
                        SettingRow(title: "执行动作", error: validTarget ? nil : "请选择有效的执行动作。") {
                            LocalTunTargetPicker(title: "执行动作", selection: $rule.entry,
                                                 collection: collection, groups: settings.groups)
                                .labelsHidden()
                        }
                    }
                    if rule.type.isApplication {
                        FieldNote("区分大小写。实际联网的可能是辅助进程，而非主应用。")
                    }
                    if rule.entry == "direct" {
                        FieldNote("仅匹配此规则的连接直连，失败后不会转用代理。")
                    } else if rule.entry == "reject" {
                        FieldNote("匹配时拒绝新连接，不尝试其他路径。")
                    }
                }
                .controlSize(.large)
                .padding(3)
            }
            FormFooter(saveTitle: existing ? "更新草稿" : "加入草稿", canSave: canSave, action: {
                guard canSave else { return }
                close(rule)
            }) {
                Button("取消") {
                    if rule != original { confirmDiscard = true } else { close(nil) }
                }
                .keyboardShortcut(.cancelAction)
                Spacer()
            }
        }
        .padding(20)
        .frame(width: 590, height: 390)
        .background(Palette.canvas)
        .interactiveDismissDisabled(rule != original)
        .confirmationDialog("放弃本次规则编辑？", isPresented: $confirmDiscard, titleVisibility: .visible) {
            Button("继续编辑", role: .cancel) {}
            Button("放弃更改", role: .destructive) { close(nil) }
        }
    }

    @ViewBuilder private var valueField: some View {
        if rule.type.isGroup {
            Picker("数据分组", selection: Binding(get: { rule.value.lowercased() }, set: { rule.value = $0 })) {
                Text("中国大陆 · cn").tag("cn")
                Text("境外 · foreign").tag("foreign")
            }
            .labelsHidden()
        } else {
            HStack {
                TextField("匹配值", text: $rule.value, prompt: Text(rule.type.example))
                    .labelsHidden()
                    .textFieldStyle(.roundedBorder)
                    .onChange(of: rule.value) { appIssue = nil }
                if rule.type.isApplication {
                    Button("选择应用…") { choosingApplication = true }
                        .fileImporter(isPresented: $choosingApplication, allowedContentTypes: [.applicationBundle]) { result in
                            do {
                                let url = try result.get()
                                let scoped = url.startAccessingSecurityScopedResource()
                                defer { if scoped { url.stopAccessingSecurityScopedResource() } }
                                let app = Bundle(url: url)
                                let value = rule.type == .process ? app?.executableURL?.lastPathComponent : app?.bundleIdentifier
                                guard let value else {
                                    appIssue = "无法取得\(rule.type.title)，请手动填写。"
                                    return
                                }
                                rule.value = value
                                appIssue = nil
                            } catch {
                                appIssue = "无法读取应用，请手动填写。"
                            }
                        }
                }
            }
        }
    }
}
