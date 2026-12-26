import SwiftUI

struct RouteEditor: View {
    @Environment(AppModel.self) private var model
    @State private var draft: Route
    private let original: Route

    init(_ route: Route) {
        original = route
        _draft = State(initialValue: route)
    }

    private var creating: Bool { !model.config.routes.contains { $0.id == original.id } }
    private var live: Bool {
        model.snapshot.state == .listening && model.snapshot.routeID == original.id
            && model.config.selectedRouteID == original.id
    }

    private var candidate: Configuration {
        var config = model.config
        config.upsert(draft)
        return config
    }

    private var restart: Bool { model.snapshot.state == .listening && candidate.launchConfig != model.config.launchConfig }
    private var errors: [String: String] {
        var result = model.config.errors(for: draft)
        result["capture"] = candidate.tunnelDNSRequirement
        if draft.endpointID != original.endpointID && model.config.policy.references(route: original) {
            result["endpointID"] = "此线路正被分流规则引用，请先修改相关规则。"
        }
        return result.merging(model.formErrors) { _, reported in reported }
    }

    private var canSave: Bool {
        model.canEdit && draft != original && errors.isEmpty
    }

    var body: some View {
        ConsolePage(creating ? "添加线路" : "编辑线路", back: cancel) {
            if live {
                Label("已选", systemImage: "checkmark.circle")
                    .foregroundStyle(Palette.accent)
                    .padding(.horizontal, 10)
                    .padding(.vertical, 4)
                    .background(Palette.hint, in: Capsule())
            }
        } content: {
            VStack(spacing: 12) {
                PendingEditNote()
                FormScroll(field: model.formErrors.keys.sorted().first ??
                           (draft.dialPort.isEmpty || errors["dialPort"] == nil ? nil : "dialPort") ??
                           (model.uu.isSigningIn ? "login" : nil)) {
                    VStack(alignment: .leading, spacing: 20) {
                        basicInfo
                        VStack(alignment: .leading, spacing: 12) {
                            FormCaption("线路类型")
                            TransportPicker(selection: $draft.transport)
                            ForwardFields(route: $draft, runtime: model.config.runtime, errors: errors)
                            if let message = errors["capture"] {
                                FieldNote(message + " 请先前往「设置 → 入口」调整。", warning: true)
                            }
                            if restart {
                                FieldNote("应用更改将重启本地服务，并中断当前连接。", warning: true)
                            }
                        }
                    }
                    .disabled(!model.canEditDraft)
                    .onSubmit { if canSave && !restart { save() } }
                }
                FormFooter(saveTitle: creating ? "添加线路" : restart ? "保存并重启" : "保存更改",
                           canSave: canSave, action: save) {
                    Spacer()
                    Button("取消", action: cancel)
                        .keyboardShortcut(.cancelAction)
                        .disabled(model.busy)
                }
            }
            .onChange(of: draft) {
                model.draftChanged(to: candidate)
                model.dirty = draft != original
            }
        }
    }

    private var basicInfo: some View {
        VStack(alignment: .leading, spacing: 8) {
            FormCaption("基本信息")
            GroupCard {
                TextSetting("线路名称", field: "name", value: $draft.name,
                            placeholder: "输入线路名称", errors: errors)
                Divider().padding(.horizontal, 12)
                SettingRow(title: "所属出口", error: errors["endpointID"]) {
                    Picker("所属出口", selection: $draft.endpointID) {
                        ForEach(model.config.endpoints) { endpoint in
                            Text("\(endpoint.name) · \(endpoint.serverName)").tag(endpoint.id)
                        }
                    }
                    .labelsHidden()
                    .controlSize(.large)
                }
            }
        }
    }

    private func cancel() {
        guard !model.busy else { return }
        model.guardChanges { model.editor = nil }
    }

    private func save() {
        model.apply(candidate) {
            model.browsedEndpointID = draft.endpointID
            model.editor = nil
        }
    }
}

struct EndpointEditor: View {
    @Environment(AppModel.self) private var model
    @State private var draft: Endpoint
    @State private var check = FileCheck()
    @State private var revision = 0
    private let original: Endpoint

    init(_ endpoint: Endpoint) {
        original = endpoint
        _draft = State(initialValue: endpoint)
    }

    private var creating: Bool { !model.config.endpoints.contains { $0.id == original.id } }
    private var count: Int { model.config.routes.filter { $0.endpointID == original.id }.count }
    private var live: Bool {
        model.snapshot.state == .listening && model.config.selectedEndpoint?.id == original.id
            && model.snapshot.routeID == model.config.selectedRouteID
    }

    private var candidate: Configuration {
        var config = model.config
        config.upsert(draft)
        return config
    }

    private var errors: [String: String] {
        draft.errors
            .merging(check.errors) { _, checked in checked }
            .merging(model.formErrors) { _, reported in reported }
    }

    private var canSave: Bool {
        model.canEdit && draft != original && errors.isEmpty
            && check.ready(runtime: model.config.runtime, endpoint: draft, revision: revision)
    }

    var body: some View {
        let restart = model.snapshot.state == .listening && candidate.launchConfig != model.config.launchConfig
        ConsolePage(creating ? "新建出口" : "出口身份", back: cancel) {
            if live {
                Button("重新加载身份文件", systemImage: "arrow.clockwise") {
                    model.apply(model.config, reloadIdentity: true) { model.editor = nil }
                }
                .disabled(!model.canEdit || draft != original)
                .help("在原路径更换证书或凭据后，重新读取文件并重启本地服务")
            }
        } content: {
            VStack(spacing: 12) {
                PendingEditNote()
                FormScroll(field: model.formErrors.keys.sorted().first ?? check.errors.keys.sorted().first) {
                    VStack(alignment: .leading, spacing: 18) {
                        header
                        Divider()
                        EndpointFields(endpoint: $draft, errors: errors, showTitles: true) {
                            revision += 1
                        }
                        if let issue = errors["nodePath"] ?? errors["projectPath"] ??
                            model.config.runtime.errors.values.first {
                            FieldNote(issue + " 请在「设置 → 高级」中检查内置组件。", warning: true)
                        } else if count > 0 {
                            FieldNote("更改身份会影响使用此出口的所有线路。", warning: true)
                        }
                    }
                    .disabled(!model.canEditDraft)
                    .onSubmit { if canSave && !restart { save() } }
                }
                FormFooter(saveTitle: creating ? "新建出口" : restart ? "保存并重启" : "保存更改",
                           canSave: canSave, action: save) {
                    Spacer()
                    if check.checking {
                        ProgressView().controlSize(.small).accessibilityLabel("正在校验身份文件")
                    }
                    Button("取消", action: cancel)
                        .keyboardShortcut(.cancelAction)
                        .disabled(model.busy)
                }
            }
            .checkFiles(runtime: model.config.runtime, endpoint: draft, revision: revision, state: $check)
            .onChange(of: draft) {
                model.draftChanged(to: candidate)
                model.dirty = draft != original
            }
        }
    }

    private var header: some View {
        HStack(spacing: 16) {
            TunnelArt(.mini, width: 116, height: 56)
            Divider().frame(height: 48)
            VStack(alignment: .leading, spacing: 4) {
                Text(draft.name.isEmpty ? "新建出口" : draft.name)
                    .font(.title2.bold())
                    .lineLimit(1)
                    .truncationMode(.middle)
                Text(count > 0 ? "\(count) 条线路共用此身份" : "多条线路可以共用同一个出口")
                    .foregroundStyle(Palette.secondary)
            }
        }
        .padding(.horizontal, 8)
    }

    private func cancel() {
        guard !model.busy else { return }
        model.guardChanges { model.editor = nil }
    }

    private func save() {
        model.apply(candidate) {
            model.browsedEndpointID = draft.id
            model.editor = nil
        }
    }
}
