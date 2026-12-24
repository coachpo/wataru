import SwiftUI

struct ConsoleRoot: View {
    @Environment(AppModel.self) private var model
    @Environment(\.colorScheme) private var scheme
    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    @State private var sidebarWidth: CGFloat = 204
    @GestureState private var drag: CGFloat = 0

    var body: some View {
        @Bindable var model = model
        GeometryReader { window in
            ZStack {
                VStack(spacing: 0) {
                    if model.showWizard {
                        SetupView()
                            .disabled(model.recovery != nil && !model.busy)
                    } else {
                        HStack(spacing: 0) {
                            if model.sidebarVisible {
                                sidebar
                                    .frame(width: min(248, max(180, sidebarWidth + drag)))
                                Divider().overlay { resizer }
                            }
                            page
                                .disabled(model.recovery != nil && (model.editor != nil || model.page == .settings))
                        }
                    }
                    ConsoleFeedback()
                }
                .disabled(model.confirmation != nil)
                .accessibilityHidden(model.confirmation != nil)

                if let prompt = model.confirmation {
                    ConfirmationView(prompt: prompt)
                        .id(prompt.id)
                } else if let toast = model.toast {
                    Label(toast, systemImage: "checkmark.circle.fill")
                        .padding(.horizontal, 16)
                        .padding(.vertical, 10)
                        .background(.regularMaterial, in: Capsule())
                        .shadow(color: .black.opacity(0.1), radius: 8)
                        .padding(.bottom, 24)
                        .frame(maxHeight: .infinity, alignment: .bottom)
                        .allowsHitTesting(false)
                }
            }
            .background(Palette.canvas)
            .foregroundStyle(Palette.text)
            .animation(reduceMotion ? nil : .easeOut(duration: 0.12), value: model.toast)
            .onChange(of: window.size.width, initial: true) { previous, width in
                let threshold = 620 + sidebarWidth
                if width < threshold && (previous >= threshold || previous == width) { model.sidebarVisible = false }
                if previous < threshold && width >= threshold { model.sidebarVisible = true }
            }
        }
        .frame(minWidth: 760, minHeight: 520)
        .ignoresSafeArea()
        .sheet(isPresented: $model.showProbeOptions) {
            ProbeOptionsSheet()
        }
        .onChange(of: model.probe.summary) { _, value in
            guard !model.showWizard else { return }
            NSAccessibility.post(element: NSApp as Any, notification: .announcementRequested,
                                 userInfo: [.announcement: value, .priority: NSAccessibilityPriorityLevel.medium.rawValue])
        }
    }

    private var resizer: some View {
        Rectangle().fill(.clear).frame(width: 8)
            .contentShape(Rectangle())
            .gesture(DragGesture(coordinateSpace: .global)
                .updating($drag) { value, state, _ in state = value.translation.width }
                .onEnded { value in sidebarWidth = max(180, min(248, sidebarWidth + value.translation.width)) })
            .accessibilityHidden(true)
    }

    private var sidebar: some View {
        VStack(spacing: 4) {
            HStack {
                Spacer()
                Button("收起侧边栏", systemImage: "sidebar.left") { model.sidebarVisible = false }
                    .buttonStyle(.plain)
                    .labelStyle(.iconOnly)
                    .font(.system(size: 16))
                    .frame(width: 32, height: 32)
                    .help("收起侧边栏")
            }
            .frame(height: 48)
            HStack(spacing: 9) {
                BrandIcon(size: 46)
                Text("Simple Tunnel")
                    .font(.system(size: 16, weight: .semibold))
                    .lineLimit(1).minimumScaleFactor(0.85)
            }
            .frame(maxWidth: .infinity, minHeight: 72, alignment: .leading)
            .padding(.horizontal, 8)
            .padding(.bottom, 8)
            ForEach(Page.allCases, id: \.self) { item in
                if item == .settings { Spacer(minLength: 4) }
                navigationRow(item)
            }
        }
        .padding(.horizontal, 8)
        .padding(.bottom, 12)
        .background { SidebarSurface() }
    }

    private func navigationRow(_ item: Page) -> some View {
        let active = item == model.page
        return Button {
            if !active || model.editor != nil { model.navigate(item) }
        } label: {
            HStack(spacing: 12) {
                Image(systemName: item.symbol)
                    .font(.system(size: 16))
                    .frame(width: 24)
                    .foregroundStyle(active ? Palette.text : Palette.accent)
                Text(item.rawValue)
                    .font(.system(size: 14, weight: active ? .semibold : .regular))
            }
            .padding(.horizontal, 12)
            .frame(maxWidth: .infinity, minHeight: 40, alignment: .leading)
            .background(active ? (scheme == .dark ? Palette.select : Palette.accent.opacity(0.16)) : Color.clear,
                        in: .rect(cornerRadius: 8))
            .overlay(alignment: .leading) {
                if active { Capsule().fill(Palette.accent).frame(width: 3, height: 20) }
            }
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .accessibilityAddTraits(active ? .isSelected : [])
    }

    @ViewBuilder private var page: some View {
        switch model.page {
        case .overview: OverviewView()
        case .routes: RoutesView().id(model.formResetID)
        case .connections: ConnectionsView()
        case .diagnostics: DiagnosticsView()
        case .logs: LogsView()
        case .settings: SettingsView().id(model.formResetID)
        }
    }
}

private struct ConsoleFeedback: View {
    @Environment(AppModel.self) private var model

    var body: some View {
        if model.busy && !model.showWizard && model.page != .overview {
            HStack(spacing: 10) {
                ProgressView().controlSize(.small)
                Text(model.phase == .validating ? "正在校验配置…" : model.serviceTitle)
                Spacer()
                if model.canCancelStart { Button("取消启动", action: model.cancelStart) }
            }
            .padding(.horizontal, 20)
            .frame(minHeight: 44)
            .background(Palette.hint)
        } else if model.recovery != nil || model.issue != nil || model.notice != nil || model.needsReload || model.loadFailed {
            VStack(alignment: .leading, spacing: 8) {
                Divider()
                HStack(spacing: 10) {
                    Image(systemName: "exclamationmark.triangle")
                        .foregroundStyle(Palette.warning)
                    Text(message)
                        .fixedSize(horizontal: false, vertical: true)
                        .textSelection(.enabled)
                    Spacer(minLength: 4)
                    actions
                }
                .disabled(model.busy)
                .padding(.horizontal, 16)
                .padding(.bottom, 10)
            }
            .background(Palette.caution)
        }
    }

    private var message: String {
        switch model.recovery {
        case .writeBack: return "本地服务已运行，未能写回配置。请重试保存，无需再次启动。"
        case .previousRunning: return "原服务仍在运行，新配置尚未应用。"
        case .candidate: return model.issue ?? "上次启动未完成，已保留候选配置。"
        case nil: return model.notice ?? model.issue ?? "请重新载入本机配置。"
        }
    }

    @ViewBuilder private var actions: some View {
        if model.needsReload || model.loadFailed {
            Button("重新载入") { model.reload() }
        } else if let recovery = model.recovery {
            switch recovery {
            case .writeBack: Button("重试保存") { model.commitCandidate() }
            case .previousRunning: Button("放弃候选") { model.abandonChange() }
            case .candidate:
                Button(model.showWizard || model.dirty ? "修正配置…" : "保存候选并修正…") { model.editCandidate() }
                Button(model.record.pending?.wizardCheck == true ? "重试并检查" : "重试") {
                    model.retryCandidate(restore: false)
                }
                Menu("其他操作") {
                    if model.record.previous != nil {
                        Button("恢复上次配置并启动…") { model.retryCandidate(restore: true) }
                    }
                    Button("放弃候选") { model.abandonChange() }
                }
                .fixedSize()
            }
        } else if model.notice != nil {
            Button("重试") { model.refresh() }
            Button("查看日志") { model.navigate(.logs) }
        } else {
            if !model.showWizard && model.page == .overview {
                Button("检查配置") {
                    if model.formErrors["listenPort"] != nil { model.repairProxy() }
                    else if model.formErrors["tokenFile"] != nil || model.formErrors["caFile"] != nil { model.repairIdentity() }
                    else if ["dialHost", "dialPort", "device", "exitHost", "exitPort"].contains(where: { model.formErrors[$0] != nil }) {
                        model.repairRoute()
                    }
                    else {
                        model.navigate(.settings)
                        model.settingsTab = .advanced
                    }
                }
            }
            Button("关闭", systemImage: "xmark") { model.issue = nil }
                .labelStyle(.iconOnly).buttonStyle(.borderless)
        }
    }
}
