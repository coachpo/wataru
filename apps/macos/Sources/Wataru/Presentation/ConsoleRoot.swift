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
                                navigation
                                    .frame(width: min(248, max(180, sidebarWidth + drag)))
                                Divider().overlay { resizer }
                            }
                            page
                                .disabled(model.recovery != nil && (model.editor != nil || model.page == .settings || model.page == .policy))
                        }
                    }
                    if let entries = model.entries { EntryAttention(collection: entries) }
                    ConsoleFeedback()
                }
                .disabled(model.confirmation != nil)
                .accessibilityHidden(model.confirmation != nil)

                if let prompt = model.confirmation {
                    ConfirmationView(prompt: prompt)
                        .id(prompt.id)
                } else if let toast = model.toast {
                    Label(toast, systemImage: model.showingQuitWait ? "hourglass" : "checkmark.circle.fill")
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

    @ViewBuilder private var navigation: some View {
        if model.entries == nil {
            sidebar
        } else {
            GeometryReader { bounds in
                ScrollView {
                    sidebar.frame(minHeight: bounds.size.height)
                }
                .scrollBounceBehavior(.basedOnSize)
            }
        }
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
                VStack(alignment: .leading, spacing: 1) {
                    Text("Wataru")
                        .font(.system(size: 16, weight: .semibold))
                        .lineLimit(1).minimumScaleFactor(0.85)
                    Text("渡").font(.callout).foregroundStyle(Palette.secondary)
                }
                .accessibilityElement(children: .combine)
            }
            .frame(maxWidth: .infinity, minHeight: 72, alignment: .leading)
            .padding(.horizontal, 8)
            .padding(.bottom, 8)
            if let entries = model.entries, entries.entries.count > 1 {
                EntrySwitcher(collection: entries).padding(.horizontal, 10).padding(.bottom, 6)
            }
            ForEach(Page.allCases, id: \.self) { item in
                if item == .sharing { Spacer(minLength: 4) }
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
        .disabled(!model.canNavigate)
    }

    @ViewBuilder private var page: some View {
        switch model.page {
        case .overview: OverviewView()
        case .routes: RoutesView().id(model.formResetID)
        case .policy: PolicyView().id(model.formResetID)
        case .connections: ConnectionsView()
        case .diagnostics: DiagnosticsView()
        case .logs: LogsView()
        case .sharing: SharingView().id(model.formResetID)
        case .settings: SettingsView().id(model.formResetID)
        }
    }
}

extension AppModel {
    var feedbackMessage: String {
        func cancellationFeedback(_ status: String) -> String {
            guard let cancellationIssue, cancellationIssue != status else { return status }
            return "\(status)\n\(cancellationIssue)"
        }
        if loadFailed { return cancellationFeedback(issue ?? "请重新载入本机配置。") }
        if cancellationNeedsSave {
            return cancellationFeedback("取消启动的请求尚未保存。请检查配置目录并重试保存，再退出控制台。")
        }
        if needsReload {
            return recovery == .writeBack ? "本地服务已运行，磁盘配置已变化。请重新载入，无需再次启动。"
                : cancellationFeedback(ConfigStoreError.conflict.localizedDescription)
        }
        switch recovery {
        case .cancelledStart:
            if snapshot.state == .absent {
                return cancellationFeedback(saveFailed ? "监听已停止，取消请求未能写回配置。请重试保存。"
                    : "监听已停止，取消请求已保存。")
            }
            return cancellationFeedback("已请求取消启动，后台服务尚未停止。候选参数未写回当前配置。")
        case .writeBack: return "本地服务已运行，未能写回配置。请重试保存，无需再次启动。"
        case .previousRunning:
            let status = "原服务仍在运行，新配置尚未应用。"
            return (cancellationIssue ?? issue).map { "\(status)\n\($0)" } ?? status
        case .candidate: return issue ?? "上次启动未完成，已保留候选配置。"
        case nil:
            if let failedOutbound, let issue {
                return "未能切换到 \(config.title(of: failedOutbound))，仍使用 \(routeLabel)。\n\(issue)"
            }
            if let notice { return cancellationFeedback(notice) }
            return cancellationIssue ?? issue ?? "请重新载入本机配置。"
        }
    }
}

private struct ConsoleFeedback: View {
    @Environment(AppModel.self) private var model

    var body: some View {
        if let phase = model.accessPhase {
            HStack(spacing: 10) {
                ProgressView().controlSize(.small)
                Text(phase.title)
                Spacer()
                if phase == .browser { Button("取消登录", action: model.cancelAccessLogin) }
            }
            .padding(.horizontal, 20)
            .frame(minHeight: 44)
            .background(Palette.hint)
        } else if model.busy && !model.showWizard && model.page != .overview {
            HStack(spacing: 10) {
                ProgressView().controlSize(.small)
                Text(model.operationTitle)
                Spacer()
                if model.canCancelStart { Button("取消启动", action: model.cancelStart) }
                if model.switchTarget != nil { Button("取消切换", action: model.cancelSwitch) }
            }
            .padding(.horizontal, 20)
            .frame(minHeight: 44)
            .background(Palette.hint)
        } else if !model.busy &&
                    (model.recovery != nil || model.issue != nil || model.notice != nil || model.needsReload || model.loadFailed) {
            VStack(alignment: .leading, spacing: 8) {
                Divider()
                HStack(spacing: 10) {
                    Image(systemName: "exclamationmark.triangle")
                        .foregroundStyle(Palette.warning)
                    Text(model.feedbackMessage)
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

    @ViewBuilder private var actions: some View {
        if model.cancellationNeedsSave {
            Button("重试保存") { model.refresh() }
            if model.snapshot.state == .listening || model.snapshot.restarting {
                Button(model.snapshot.restarting ? "停止重试" : "停止服务…") { model.requestStop() }
            }
        } else if model.needsReload || model.loadFailed {
            if model.loadFailed && model.recoveryLease != nil {
                Button("仅恢复网络设置…", action: model.requestNetworkRecovery)
            } else if model.loadFailed, model.entries != nil {
                Button("前往备份恢复") { model.navigate(.settings) { model.settingsTab = .backup } }
            }
            Button("重新载入") { model.reload() }
        } else if let recovery = model.recovery {
            switch recovery {
            case .cancelledStart:
                if model.snapshot.state == .absent && model.saveFailed {
                    Button("重试保存") { model.abandonChange() }
                } else if model.snapshot.state == .listening || model.snapshot.restarting {
                    Button(model.snapshot.restarting ? "停止重试" : "停止服务…") { model.requestStop() }
                }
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
            if model.offersConfigurationRepair {
                Button("检查配置") { model.repairConfiguration() }
            }
            Button("关闭", systemImage: "xmark") {
                model.issue = nil
                if !model.showWizard && model.editor == nil && !model.dirty { model.formErrors = [:] }
            }
                .labelStyle(.iconOnly).buttonStyle(.borderless)
        }
    }
}
