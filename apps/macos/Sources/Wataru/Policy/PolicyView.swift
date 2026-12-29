import SwiftUI
import UniformTypeIdentifiers

struct PolicyView: View {
    @Environment(AppModel.self) private var model

    var body: some View {
        PolicyEditor(model.config)
    }
}

private enum PolicySection: String, CaseIterable {
    case rules = "分流与规则", preview = "规则预览", data = "规则库", learning = "临时路径"
}

private struct PolicyDocument: FileDocument {
    static let readableContentTypes = [UTType.json]
    let profile: PolicyProfile

    init(_ profile: PolicyProfile) { self.profile = profile }

    init(configuration: ReadConfiguration) throws {
        guard let data = configuration.file.regularFileContents else { throw CocoaError(.fileReadCorruptFile) }
        profile = try PolicyProfile.read(from: data)
    }

    func fileWrapper(configuration: WriteConfiguration) throws -> FileWrapper {
        FileWrapper(regularFileWithContents: try profile.data())
    }
}

private struct PolicyEditor: View {
    @Environment(AppModel.self) private var model
    @State private var draft: PolicyProfile
    @State private var section = PolicySection.rules
    @State private var importing = false
    @State private var exporting = false
    @State private var imported: PolicyProfile?
    @State private var fileIssue: String?
    @State private var checked: PolicyProfile?
    @State private var validation: PolicyPreview?
    @State private var validationIssue: String?
    @State private var reloadID = 0

    init(_ config: Configuration) {
        _draft = State(initialValue: config.policy)
    }

    private struct Check: Equatable {
        let policy: PolicyProfile
        let reloadID: Int
    }

    private var candidate: Configuration {
        var config = model.config
        config.policy = draft
        return config
    }
    private var changed: Bool { draft != model.config.policy }
    private var editable: Bool { model.canEditDraft }
    private var validationError: String? {
        validationIssue ?? draft.referenceError(in: model.config)
    }
    private var valid: Bool { draft == checked && validation != nil && validationError == nil }

    var body: some View {
        ConsolePage("分流规则") {
            Button("导入…", systemImage: "square.and.arrow.down") {
                fileIssue = nil
                importing = true
            }
            .disabled(!editable)
            .help("导入 JSON 格式的分流策略和规则，不改动接管方式或身份")
            Button("导出…", systemImage: "square.and.arrow.up") {
                fileIssue = nil
                exporting = true
            }
            .disabled(!valid)
            .help("导出当前草稿中的分流策略和规则")
        } content: {
            VStack(spacing: 14) {
                Picker("分流管理", selection: $section) {
                    ForEach(PolicySection.allCases, id: \.self) { Text($0.rawValue).tag($0) }
                }
                .labelsHidden()
                .pickerStyle(.segmented)
                .controlSize(.large)
                .frame(maxWidth: 490)
                PendingEditNote()
                if model.config.proxy.isFixed {
                    FieldNote("固定 TCP 映射由出口直接连接固定目标，不应用分流规则。")
                } else if model.config.capture.mode == .tun {
                    FieldNote("远端 IP 隧道按 IP 路由分流，进入虚拟接口的包都送往出口。需要按应用或域名选择代理入口时，请单独配置本地 TUN。")
                }
                sectionContent
                if let error = validationError { problem(error, retry: validationIssue != nil) }
                if let fileIssue { problem(fileIssue) }
                footer
            }
        }
        .task(id: Check(policy: draft, reloadID: reloadID)) {
            await validate(draft)
        }
        .onChange(of: draft) {
            model.draftChanged(to: candidate)
            model.dirty = changed
        }
        .onChange(of: model.config.policy) { _, saved in
            if !model.dirty { draft = saved }
        }
        .onChange(of: model.policySeed, initial: true) { _, seed in
            guard let seed else { return }
            model.policySeed = nil
            addRule(seed)
        }
        .fileImporter(isPresented: $importing, allowedContentTypes: [.json]) { result in
            do {
                let url = try result.get()
                let scoped = url.startAccessingSecurityScopedResource()
                defer { if scoped { url.stopAccessingSecurityScopedResource() } }
                imported = try PolicyProfile.read(from: Data(contentsOf: url))
            } catch is DecodingError {
                fileIssue = "无法导入。请选择由 Wataru 导出的 JSON 分流配置。"
            } catch {
                fileIssue = error.localizedDescription
            }
        }
        .confirmationDialog("替换当前分流草稿？", isPresented: Binding(
            get: { imported != nil }, set: { if !$0 { imported = nil } }
        ), titleVisibility: .visible, presenting: imported) { profile in
            Button("替换草稿", role: .destructive) {
                draft = profile
                section = .rules
            }
            Button("取消", role: .cancel) {}
        } message: { profile in
            Text("将载入「\(profile.mode.title)」和 \(profile.rules.count) 条规则。请核对指定出口、线路和优先级，保存后才会生效。")
        }
        .fileExporter(isPresented: $exporting, document: PolicyDocument(draft),
                      contentType: .json, defaultFilename: "Wataru-Policy") { result in
            if case let .failure(error) = result { fileIssue = "无法导出：\(error.localizedDescription)" }
        }
    }

    @ViewBuilder private var sectionContent: some View {
        switch section {
        case .rules:
            RuleList(profile: $draft, conflicts: validation?.conflicts ?? [])
                .disabled(!editable)
        case .preview:
            RulePreview(profile: draft, version: validation?.version)
        case .data:
            PolicyDataView(version: validation?.version, updated: { reloadID += 1 })
                .disabled(!editable)
        case .learning:
            LearnedPathsView(addRule: addRule)
        }
    }

    private var footer: some View {
        FormFooter(saveTitle: "保存更改",
                   canSave: changed && valid && model.canEdit && editable, action: save) {
            if checked == nil && validationIssue == nil {
                ProgressView().controlSize(.small).accessibilityLabel("正在校验规则")
            } else if let conflicts = validation?.conflicts, !conflicts.isEmpty {
                Button("\(conflicts.count) 项规则冲突", systemImage: "exclamationmark.triangle") { section = .rules }
                    .buttonStyle(.plain)
                    .foregroundStyle(Palette.warning)
            } else if changed {
                Text("草稿尚未应用").font(.callout).foregroundStyle(Palette.secondary)
            }
            Spacer(minLength: 4)
            Button("还原") {
                draft = model.config.policy
                fileIssue = nil
            }
            .disabled(!changed || !editable)
        }
    }

    private func problem(_ text: String, retry: Bool = false) -> some View {
        HStack {
            FieldNote(text, warning: true)
            Spacer()
            if retry { Button("重新校验") { reloadID += 1 } }
            else if text == fileIssue {
                Button("关闭", systemImage: "xmark.circle") { fileIssue = nil }
                    .labelStyle(.iconOnly)
            }
        }
    }

    private func validate(_ policy: PolicyProfile) async {
        checked = nil
        validation = nil
        validationIssue = nil
        do {
            let result = try await model.preview(policy)
            guard !Task.isCancelled, policy == draft else { return }
            checked = policy
            validation = result
        } catch {
            guard !Task.isCancelled, policy == draft else { return }
            validationIssue = "规则校验失败：\(error.localizedDescription)"
        }
    }

    private func addRule(_ rule: PolicyRule) {
        draft.insertOrReplace(rule)
        section = .rules
        model.notify("已添加到规则草稿首行，保存后生效")
    }

    private func save() {
        guard changed, valid, editable else { return }
        model.apply(candidate) { draft = model.config.policy }
    }
}
