import Accessibility
import SwiftUI

enum SetupStep: Int, CaseIterable {
    case environment = 1, identity, route, verification

    var title: String {
        switch self {
        case .environment: "准备环境"
        case .identity: "配置出口"
        case .route: "添加线路"
        case .verification: "验证入口"
        }
    }
}

struct SetupView: View {
    @Environment(AppModel.self) private var model
    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    @State private var check = FileCheck()
    @State private var revision = 0
    @State private var editProxy = false
    @State private var editExpectation = false

    private var step: SetupStep { SetupStep(rawValue: model.wizard.step) ?? .environment }
    private var locked: Bool { !model.canEditDraft || model.probe.isRunning }
    private var hasTarget: Bool { model.wizard.hasCheckTarget }
    private var verified: Bool {
        model.probe.passed == true && model.wizardCheckIsCurrent
    }

    private var canContinue: Bool {
        let draft = model.wizard
        switch step {
        case .environment:
            return check.ready(runtime: draft.runtime, revision: revision)
        case .identity:
            return draft.endpoint.errors.isEmpty &&
                check.ready(runtime: draft.runtime, endpoint: draft.endpoint, revision: revision)
        case .route:
            return model.canEdit && draft.canSubmit(check: false) && model.formErrors.isEmpty
        case .verification:
            return model.canEdit && draft.canSubmit(check: true)
        }
    }

    var body: some View {
        GeometryReader { window in
            let narrow = window.size.width < 820
            HStack(spacing: 0) {
                if !narrow {
                    SetupSidebar(current: step, back: move)
                        .disabled(locked)
                    Divider()
                }
                VStack(spacing: 0) {
                    if narrow {
                        Text("第 \(step.rawValue) / 4 步 · \(step.title)")
                            .font(.headline)
                            .padding(.top, 16)
                    }
                    PendingEditNote()
                        .padding(.horizontal, 20)
                    page(compact: window.size.height < 580)
                    footer
                }
                .background(Palette.canvas)
            }
        }
        .foregroundStyle(Palette.text)
        .onChange(of: step) {
            AccessibilityNotification.Announcement("第 \(step.rawValue) 步，\(step.title)").post()
        }
        .onChange(of: model.wizard) { old, new in
            if old.step == new.step { model.draftChanged(to: model.wizardCandidate) }
        }
        .onChange(of: model.formErrors, initial: true) {
            if model.formErrors["listenPort"] != nil || model.formErrors["listenHost"] != nil {
                editProxy = true
            }
        }
    }

    private func page(compact: Bool) -> some View {
        GeometryReader { bounds in
            ScrollViewReader { reader in
                ScrollView {
                    VStack(spacing: compact ? 10 : 16) {
                        switch step {
                        case .environment: environment(compact: compact)
                        case .identity: identity(compact: compact)
                        case .route:
                            @Bindable var model = model
                            SetupRouteFields(
                                draft: $model.wizard, editProxy: $editProxy, editExpectation: $editExpectation,
                                errors: model.wizard.routeErrors.merging(model.formErrors) { _, reported in reported }
                            )
                        case .verification:
                            SetupVerification(compact: compact, repair: repair)
                        }
                    }
                    .disabled(locked)
                    .frame(maxWidth: step == .environment || step == .verification ? 600 : 680)
                    .padding(.horizontal, 20)
                    .padding(.vertical, compact ? 8 : 20)
                    .frame(maxWidth: .infinity, minHeight: bounds.size.height)
                }
                .id(step)
                .animation(reduceMotion ? nil : .easeInOut(duration: 0.18), value: step)
                .onChange(of: model.formErrors, initial: true) {
                    if let field = model.formErrors.keys.sorted().first {
                        reader.scrollTo(field, anchor: .center)
                    }
                }
                .onChange(of: editExpectation) {
                    if editExpectation { reader.scrollTo("expectedStatus", anchor: .center) }
                }
                .onChange(of: editProxy) {
                    if editProxy { reader.scrollTo("listenHost", anchor: .center) }
                }
                .onChange(of: model.uu.isSigningIn) {
                    if model.uu.isSigningIn { reader.scrollTo("login", anchor: .center) }
                }
            }
        }
    }

    @ViewBuilder private func environment(compact: Bool) -> some View {
        @Bindable var model = model
        SetupPathArt(compact: compact)
            .padding(.bottom, compact ? 4 : 20)
        SetupHeading(title: "欢迎使用 Simple Tunnel", subtitle: "先检查这台 Mac 的运行环境。")
            .padding(.bottom, compact ? 4 : 12)
        RuntimeFields(runtime: $model.wizard.runtime, version: check.version, checking: check.checking,
                      errors: fileErrors(model.wizard.runtime.errors), onReselect: reselect)
            .checkFiles(runtime: model.wizard.runtime, revision: revision, state: $check)
        FieldNote("请提前准备好出口证书名称和客户端凭据文件。")
    }

    @ViewBuilder private func identity(compact: Bool) -> some View {
        @Bindable var model = model
        TunnelArt(.mini, width: 156, height: 61)
            .accessibilityHidden(true)
            .frame(height: compact ? 64 : 80)
        SetupHeading(title: "配置出口身份", subtitle: "多条线路可以共用同一个出口。")
        EndpointFields(endpoint: $model.wizard.endpoint, errors: fileErrors(model.wizard.endpoint.errors),
                       onReselect: reselect)
            .checkFiles(runtime: model.wizard.runtime, endpoint: model.wizard.endpoint,
                        revision: revision, state: $check)
        if let message = check.errors["nodePath"] ?? check.errors["projectPath"] {
            FieldNote(message, warning: true)
            Button("返回准备环境") { move(.environment) }
        }
        if model.snapshot.state == .listening {
            Toggle("重新加载身份文件（同路径替换文件后需重启）", isOn: $model.reloadWizardIdentity)
        }
    }

    private func fileErrors(_ errors: [String: String]) -> [String: String] {
        errors.merging(model.formErrors) { _, reported in reported }
            .merging(check.errors) { _, reported in reported }
    }

    private func reselect() {
        if step == .environment { model.reselectRuntime() }
        revision += 1
    }

    private func repair(_ destination: ProbeRepair) {
        editProxy = destination == .proxy
        editExpectation = destination == .target
        move(destination == .identity ? .identity : .route)
    }

    private func move(_ destination: SetupStep) {
        guard !locked else { return }
        let previous = step
        model.wizard.step = destination.rawValue
        guard model.persistWizard() else {
            model.wizard.step = previous.rawValue
            return
        }
        model.formErrors = [:]
        check = FileCheck()
    }

    private func submit() {
        guard canContinue, !locked else { return }
        model.launchWizard(check: hasTarget)
    }

    private var footer: some View {
        VStack(spacing: 0) {
            Divider()
            HStack(spacing: 12) {
                if let previous = SetupStep(rawValue: step.rawValue - 1) {
                    Button("上一步") { move(previous) }
                        .disabled(locked)
                }
                if step != .verification || !verified {
                    Button(step == .verification ? "稍后处理" : "稍后配置") { model.deferWizard() }
                        .disabled(locked)
                }
                Spacer()
                if model.canCancelStart {
                    Button("取消启动") { model.cancelStart() }
                } else if model.probe.isRunning {
                    Button("取消检查") { model.probe.cancel() }
                } else if model.busy || ((step == .environment || step == .identity) && check.checking) {
                    ProgressView().controlSize(.small)
                    Text(model.busy ? model.operationTitle : "正在检查…")
                } else {
                    next
                }
            }
            .controlSize(.large)
            .frame(minHeight: 64)
        }
        .padding(.horizontal, 20)
    }

    @ViewBuilder private var next: some View {
        switch step {
        case .environment, .identity:
            Button {
                move(step == .environment ? .identity : .route)
            } label: {
                Text("继续").frame(minWidth: 76)
            }
            .buttonStyle(.borderedProminent)
            .keyboardShortcut(.defaultAction)
            .disabled(!canContinue)
        case .route:
            if model.wizard.proxy.isFixed && model.snapshot.state == .absent {
                Button("仅保存") { model.launchWizard(check: false) }
                    .disabled(!canContinue)
            }
            Button(hasTarget ? "启动并检查" : "保存，稍后检查", action: submit)
                .buttonStyle(.borderedProminent)
                .disabled(!canContinue)
        case .verification:
            if verified {
                Button("打开控制台") { model.finishWizard() }
                    .buttonStyle(.borderedProminent)
                    .keyboardShortcut(.defaultAction)
            } else {
                Button("重新验证", action: submit)
                    .buttonStyle(.borderedProminent)
                    .disabled(!canContinue)
            }
        }
    }
}
