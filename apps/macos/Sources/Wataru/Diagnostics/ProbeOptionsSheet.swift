import SwiftUI

struct ProbeOptionsSheet: View {
    @Environment(AppModel.self) private var model

    var body: some View {
        ProbeEditor(options: model.config.probes)
    }
}

private struct ProbeEditor: View {
    @Environment(AppModel.self) private var model
    @Environment(\.dismiss) private var dismiss
    @State private var draft: ProbeOptions
    @State private var confirmDiscard = false
    @State private var saveFailed = false
    @State private var original: ProbeOptions

    init(options: ProbeOptions) {
        _draft = State(initialValue: options)
        _original = State(initialValue: options)
    }

    private var candidate: ProbeOptions {
        // 切回快速模式不能把未通过校验的完整检查字段写入配置。
        var options = original
        options.mode = draft.mode
        for method in draft.methods { options[keyPath: method.target] = draft[keyPath: method.target] }
        return options
    }

    private var changed: Bool { candidate != original }

    // 恢复监听时可能只更换入口模式，未改动的代理检查选项也不能用于固定目标。
    private var conflict: String? {
        if model.needsReload {
            return "磁盘配置已变化，请取消检查选项并重新载入本机配置。"
        }
        if model.config.proxy.isFixed {
            return "入口已切换为固定 TCP 映射。请取消，在「诊断」中检查固定目标。"
        }
        return model.config.probes != original ? "检查配置已变化，请关闭后重新打开。" : nil
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 16) {
            HStack {
                Text("检查选项").font(.title2.bold())
                Spacer()
                Picker("模式", selection: $draft.mode) {
                    Text("快速").tag(ProbeMode.quick)
                    Text("完整").tag(ProbeMode.full)
                }
                .labelsHidden()
                .pickerStyle(.segmented)
                .frame(width: 156)
            }
            FieldNote(draft.mode == .quick
                      ? "通过 CONNECT 请求指定的 HTTPS 网址。每次限时 75 秒。"
                      : "按顺序分别发送一次 GET，每项限时 75 秒。HTTP 正文不会加密。")
            if model.record.periodicProbeSeconds != nil, !draft.connect.url.utf8.elementsEqual(original.connect.url.utf8) {
                FieldNote("更改 CONNECT 网址后，需在「诊断」中重新开启定时检查。")
            }
            ScrollView {
                VStack(alignment: .leading, spacing: 16) {
                    ForEach(draft.methods) { method in
                        ProbeTargetFields(method: method.id, target: $draft[dynamicMember: method.target])
                    }
                    if model.probe.canReview && !changed {
                        Divider()
                        FieldNote("上次手动检查遇到临时故障。可在 2、5、10 秒后依次复检，最多 3 次。不会重放业务请求。")
                        Button("开始自动复检") {
                            guard model.canProbe, conflict == nil else { return }
                            dismiss()
                            model.reviewCheck()
                        }
                        .disabled(!model.canProbe || conflict != nil)
                    }
                }
                .padding(3)
            }
            .scrollBounceBehavior(.basedOnSize)
            if let message = conflict ?? (saveFailed ? "保存失败，请检查配置并重试。" : nil) {
                Text(message)
                    .foregroundStyle(Palette.failure)
            }
            Divider()
            HStack {
                Button("取消") {
                    if draft != original { confirmDiscard = true } else { dismiss() }
                }
                .keyboardShortcut(.cancelAction)
                Spacer()
                Button("保存") { submit(start: false) }
                    .disabled(!model.canEdit || !changed || conflict != nil || draft.error != nil)
                Button("开始检查") { submit(start: true) }
                    .buttonStyle(.borderedProminent)
                    .disabled(!model.canProbe || conflict != nil || draft.error != nil || model.probe.isRunning)
            }
            .controlSize(.large)
        }
        .padding(20)
        .frame(width: 480, height: 520)
        .background(Palette.canvas)
        .interactiveDismissDisabled(draft != original)
        .confirmationDialog("放弃对检查选项的更改？", isPresented: $confirmDiscard, titleVisibility: .visible) {
            Button("继续编辑", role: .cancel) {}
            Button("放弃更改", role: .destructive) { dismiss() }
        }
        .onChange(of: draft) {
            saveFailed = false
            if !changed { model.discardSaveFailure(for: .probes) }
        }
        .onDisappear { model.discardSaveFailure(for: .probes) }
    }

    private func submit(start: Bool) {
        guard conflict == nil, draft.error == nil else { return }
        if changed && !model.saveProbes(candidate) {
            saveFailed = true
            return
        }
        dismiss()
        if start { model.runCheck() }
    }
}

private struct ProbeTargetFields: View {
    let method: ProbeProtocol
    @Binding var target: ProbeTarget

    var body: some View {
        let urlKey = "\(method.rawValue).url"
        let statusKey = "\(method.rawValue).status"
        VStack(alignment: .leading, spacing: 8) {
            FormCaption(method.title)
            GroupCard {
                VStack(spacing: 0) {
                    TextSetting("检查目标", field: urlKey, value: $target.url,
                                placeholder: method == .http ? "http://…" : "https://…", literalUTF8: true,
                                errors: target.urlError(for: method).map { [urlKey: $0] } ?? [:])
                    Divider().padding(.horizontal, 12)
                    TextSetting("预期状态码", field: statusKey, value: $target.expectedStatus,
                                placeholder: "200", errors: target.statusError.map { [statusKey: $0] } ?? [:])
                    Divider().padding(.horizontal, 12)
                    TextSetting("预期正文片段", field: "\(method.rawValue).content", value: $target.expectedText,
                                placeholder: "可选，按 UTF-8 匹配", literalUTF8: true, errors: [:])
                }
            }
        }
    }
}
