import Security
import SwiftUI
import UniformTypeIdentifiers

struct RuleEditor: View {
    @Environment(AppModel.self) private var model
    @Environment(\.dismiss) private var dismiss
    @State private var rule: PolicyRule
    @State private var verified: PolicyRule?
    @State private var issue: String?
    @State private var choosingApplication = false
    @State private var signingIssue: String?
    @State private var confirmDiscard = false

    let original: PolicyRule
    let profile: PolicyProfile
    let save: (PolicyRule) -> Void

    init(rule: PolicyRule, profile: PolicyProfile, save: @escaping (PolicyRule) -> Void) {
        _rule = State(initialValue: rule)
        original = rule
        self.profile = profile
        self.save = save
    }

    private var existing: Bool { profile.rules.contains { $0.id == original.id } }
    private var routes: [Route] {
        model.config.routes.filter { rule.endpointID == nil || rule.endpointID == $0.endpointID }
    }

    private var canSave: Bool {
        rule == verified && issue == nil && rule.referenceError(in: model.config) == nil &&
            model.canEditDraft && (!existing || rule != original)
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 16) {
            HStack {
                Text(existing ? "编辑规则" : "新建规则").font(.title2.bold())
                Spacer()
                Toggle("启用", isOn: $rule.enabled).toggleStyle(.switch)
            }
            ScrollView {
                VStack(alignment: .leading, spacing: 14) {
                    GroupCard {
                        SettingRow(title: "匹配方式") {
                            Picker("匹配方式", selection: $rule.type) {
                                ForEach(RuleKind.allCases, id: \.self) { Text($0.title).tag($0) }
                            }
                            .labelsHidden()
                            .onChange(of: rule.type) { _, type in
                                signingIssue = nil
                                if type == .geosite || type == .geoip { rule.value = "cn" }
                            }
                        }
                        Divider()
                        SettingRow(title: "匹配值", error: signingIssue) { valueField }
                    }
                    if rule.type == .app {
                        FieldNote("匹配透明代理取得的来源签名标识。实际联网的辅助进程可能与主应用不同，请在「连接」中核对。")
                    }
                    GroupCard {
                        SettingRow(title: "执行动作") {
                            Picker("执行动作", selection: $rule.action) {
                                ForEach(RuleAction.allCases, id: \.self) { Text($0.title).tag($0) }
                            }
                            .labelsHidden()
                            .pickerStyle(.segmented)
                            .onChange(of: rule.action) {
                                if rule.action == .direct {
                                    rule.endpointID = nil
                                    rule.routeID = nil
                                }
                            }
                        }
                        if rule.action == .proxy { destination }
                    }
                    FieldNote(rule.action == .proxy
                              ? "指定线路不可用时不会改为直连。留空时使用当前出口和线路策略。"
                              : "明确指定直连后，即使连接失败也不会转用代理。")
                    if let issue = rule.referenceError(in: model.config) ?? issue { FieldNote(issue, warning: true) }
                }
                .controlSize(.large)
                .padding(3)
            }
            FormFooter(saveTitle: existing ? "更新草稿" : "加入草稿", canSave: canSave, action: submit) {
                Button("取消") {
                    if rule != original { confirmDiscard = true } else { dismiss() }
                }
                .keyboardShortcut(.cancelAction)
                Spacer()
            }
        }
        .padding(20)
        .frame(width: 620, height: 480)
        .background(Palette.canvas)
        .interactiveDismissDisabled(rule != original)
        .confirmationDialog("放弃本次规则编辑？", isPresented: $confirmDiscard, titleVisibility: .visible) {
            Button("继续编辑", role: .cancel) {}
            Button("放弃更改", role: .destructive) { dismiss() }
        }
        .task(id: rule) { await validate(rule) }
        .fileImporter(isPresented: $choosingApplication, allowedContentTypes: [.applicationBundle]) { result in
            do {
                let url = try result.get()
                let scoped = url.startAccessingSecurityScopedResource()
                defer { if scoped { url.stopAccessingSecurityScopedResource() } }
                guard let identifier = Self.signingIdentifier(of: url) else {
                    signingIssue = "无法读取应用签名标识，请使用「连接」中显示的来源。"
                    return
                }
                rule.value = identifier
                signingIssue = nil
            } catch {
                signingIssue = error.localizedDescription
            }
        }
    }

    @ViewBuilder private var valueField: some View {
        if rule.type == .geosite || rule.type == .geoip {
            Picker("数据分组", selection: $rule.value) {
                Text("中国大陆 · cn").tag("cn")
                Text("境外 · foreign").tag("foreign")
                if !["cn", "foreign"].contains(rule.value) { Text(rule.value).tag(rule.value) }
            }
            .labelsHidden()
        } else {
            HStack {
                TextField("匹配值", text: $rule.value, prompt: Text(rule.type.example))
                    .labelsHidden()
                    .textFieldStyle(.roundedBorder)
                    .onChange(of: rule.value) { signingIssue = nil }
                if rule.type == .app {
                    Button("选择应用…") { choosingApplication = true }
                }
            }
        }
    }

    @ViewBuilder private var destination: some View {
        Divider()
        SettingRow(title: "指定出口") {
            Picker("指定出口", selection: Binding(
                get: { rule.endpointID },
                set: { id in
                    rule.endpointID = id
                    rule.routeID = nil
                }
            )) {
                Text("当前出口").tag(String?.none)
                ForEach(model.config.endpoints) { endpoint in
                    Text("\(endpoint.name) · \(endpoint.serverName)").tag(Optional(endpoint.id))
                }
                if let id = rule.endpointID, !model.config.endpoints.contains(where: { $0.id == id }) {
                    Text("未知出口").tag(Optional(id))
                }
            }
            .labelsHidden()
        }
        Divider()
        SettingRow(title: "指定线路") {
            Picker("指定线路", selection: Binding(
                get: { rule.routeID },
                set: { id in
                    rule.routeID = id
                    if let id, let route = routes.first(where: { $0.id == id }) { rule.endpointID = route.endpointID }
                }
            )) {
                Text("按线路策略选择").tag(String?.none)
                ForEach(routes) { route in
                    Text(model.config.routeSummary(route)).tag(Optional(route.id))
                }
                if let id = rule.routeID, !routes.contains(where: { $0.id == id }) {
                    Text("未知线路").tag(Optional(id))
                }
            }
            .labelsHidden()
        }
    }

    private func validate(_ candidate: PolicyRule) async {
        verified = nil
        issue = nil
        guard !candidate.value.isEmpty else { return }
        // 只验证本行，其余导入行可能仍需修正；列表统一检查整组冲突。
        do {
            try await Task.sleep(for: .milliseconds(200))
            _ = try await model.preview(PolicyProfile(rules: [candidate]))
            guard !Task.isCancelled, candidate == rule else { return }
            verified = candidate
        } catch {
            guard !Task.isCancelled, candidate == rule else { return }
            issue = error.localizedDescription
        }
    }

    private func submit() {
        guard canSave else { return }
        save(rule)
        dismiss()
    }

    // 这里只填入供用户核对的匹配值，不将 Bundle 名称或签名标识当作授权依据。
    static func signingIdentifier(of url: URL) -> String? {
        var code: SecStaticCode?
        var info: CFDictionary?
        guard SecStaticCodeCreateWithPath(url as CFURL, [], &code) == errSecSuccess, let code,
              SecCodeCopySigningInformation(code, [], &info) == errSecSuccess,
              let data = info as? [String: Any] else { return nil }
        return data[kSecCodeInfoIdentifier as String] as? String
    }
}
