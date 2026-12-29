import SwiftUI

struct SettingsView: View {
    @Environment(AppModel.self) private var model

    var body: some View {
        ConsolePage("设置") {
            GeometryReader { window in
                VStack(spacing: 18) {
                    groups(narrow: window.size.width < 720)
                    if ![.general, .backup, .about].contains(model.settingsTab) { PendingEditNote() }
                    content
                }
            }
        }
    }

    private var selection: Binding<SettingsTab> {
        Binding(get: { model.settingsTab }, set: { tab in
            guard tab != model.settingsTab else { return }
            model.guardChanges { model.settingsTab = tab }
        })
    }

    private func groups(narrow: Bool) -> some View {
        Group {
            if narrow {
                Picker("设置分类", selection: selection) { options }.pickerStyle(.menu).fixedSize()
            } else {
                Picker("设置分类", selection: selection) { options }.pickerStyle(.segmented)
            }
        }
        .labelsHidden()
        .controlSize(.large)
        .disabled(model.busy)
        .accessibilityLabel("设置分类")
    }

    private var options: some View {
        ForEach(SettingsTab.allCases, id: \.self) { Text($0.rawValue).tag($0) }
    }

    @ViewBuilder private var content: some View {
        switch model.settingsTab {
        case .general: GeneralSettings()
        case .proxy: ProxySettings(model.config).disabled(!model.canEditDraft)
        case .capture: CaptureSettings(model.config).disabled(!model.canEditDraft)
        case .dns: DNSSettings(model.config).disabled(!model.canEditDraft)
        case .routing: RoutingSettings(model.config).disabled(!model.canEditDraft)
        case .advanced: AdvancedSettings(model.config).disabled(!model.canEditDraft)
        case .backup:
            ScrollView { BackupControls().frame(maxWidth: .infinity, alignment: .leading) }
        case .about: AboutSettings()
        }
    }
}

private struct GeneralSettings: View {
    @Environment(AppModel.self) private var model

    var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 22) {
                VStack(alignment: .leading, spacing: 8) {
                    FormCaption("启动与退出")
                    GroupCard {
                        if !model.store.isAdditional {
                            option("登录时打开控制台", icon: "person", key: \.launchAtLogin)
                            Divider().padding(.horizontal, 12)
                        }
                        option("打开控制台时启动此入口", icon: "play.circle", key: \.startOnOpen)
                        if !model.store.isAdditional {
                            Divider().padding(.horizontal, 12)
                            option("退出控制台后保持本地服务运行", icon: "power", key: \.keepRunningOnQuit)
                                .help("设置退出确认的首选项，仍会在退出前询问。")
                        }
                    }
                    if model.loginNeedsApproval {
                        approval("请在系统设置中允许登录时启动。", action: model.openLoginSettings)
                    }
                }
                if model.store.isAdditional {
                    FieldNote("登录、外观、菜单栏和退出偏好由主入口统一设置。")
                } else {
                    FormCaption("外观")
                    GroupCard {
                        HStack(spacing: 10) {
                            icon("display")
                            Text("显示模式")
                            Spacer()
                            Picker("显示模式", selection: binding(\.appearance)) {
                                ForEach(Appearance.allCases, id: \.self) { Text($0.title).tag($0) }
                            }
                            .labelsHidden()
                            .controlSize(.large)
                            .fixedSize()
                        }
                        .padding(.horizontal, 16)
                        .frame(minHeight: 48)
                        Divider().padding(.horizontal, 12)
                        option("在菜单栏显示图标", icon: "menubar.rectangle", key: \.showMenuBar)
                    }
                }
                VStack(alignment: .leading, spacing: 8) {
                    FormCaption("通知")
                    GroupCard {
                        option("本地服务异常停止时通知我", icon: "bell", key: \.notifyOnUnexpectedExit)
                    }
                    if model.notificationsDenied {
                        approval("通知未获授权，异常仍会在应用内显示。", action: model.openNotificationSettings)
                    }
                }
            }
            .font(.body)
            .disabled(model.busy)
        }
    }

    private func binding<Value>(_ key: WritableKeyPath<Preferences, Value>) -> Binding<Value> {
        Binding {
            model.config.preferences[keyPath: key]
        } set: { value in
            var preferences = model.config.preferences
            preferences[keyPath: key] = value
            model.updatePreferences(preferences)
        }
    }

    private func icon(_ symbol: String) -> some View {
        Image(systemName: symbol)
            .foregroundStyle(Palette.accent)
            .font(.title3)
            .frame(width: 20)
            .accessibilityHidden(true)
    }

    private func option(_ title: String, icon symbol: String,
                        key: WritableKeyPath<Preferences, Bool>) -> some View {
        HStack(spacing: 10) {
            icon(symbol)
            Text(title)
            Spacer()
            Toggle(title, isOn: binding(key))
                .labelsHidden()
                .toggleStyle(.switch)
                .tint(.green)
                .accessibilityLabel(title)
        }
        .padding(.horizontal, 16)
        .padding(.vertical, 6)
        .frame(minHeight: 48)
    }

    private func approval(_ message: String, action: @escaping () -> Void) -> some View {
        HStack {
            FieldNote(message, warning: true)
            Spacer(minLength: 4)
            Button("打开系统设置", action: action).buttonStyle(.link)
        }
    }
}

private struct AboutSettings: View {
    @Environment(AppModel.self) private var model

    private func info(_ key: String) -> String? { Bundle.main.object(forInfoDictionaryKey: key) as? String }

    var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 18) {
                HStack(spacing: 14) {
                    BrandIcon(size: 56)
                    VStack(alignment: .leading, spacing: 4) {
                        Text("Wataru · 渡").font(.title2.bold())
                        Text(info("CFBundleShortVersionString").map { "版本 \($0)" } ?? "开发版本")
                            .foregroundStyle(Palette.secondary).textSelection(.enabled)
                    }
                }
                .accessibilityElement(children: .combine)
                GroupCard {
                    SettingRow(title: "应用数据", icon: "folder") {
                        HStack {
                            Spacer()
                            Button("在访达中显示") {
                                NSWorkspace.shared.selectFile(nil, inFileViewerRootedAtPath: model.store.storageRoot.path)
                            }
                        }
                    }
                    Divider().padding(.horizontal, 12)
                    SettingRow(title: "许可与来源", icon: "doc.text") {
                        HStack {
                            Spacer()
                            Button("打开许可文件") {
                                if let file = Bundle.main.url(forResource: "THIRD-PARTY-LICENSES", withExtension: "txt") {
                                    NSWorkspace.shared.open(file)
                                }
                            }
                        }
                    }
                }
                FieldNote("内核、传输组件和应用一起更新。更新后请重新启动正在运行的代理，新版本的切换能力才会生效。")
            }
            .frame(maxWidth: .infinity, alignment: .leading)
        }
    }
}
