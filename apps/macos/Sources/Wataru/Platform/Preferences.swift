import AppKit
import ServiceManagement
import UserNotifications

extension Appearance {
    var native: NSAppearance? {
        switch self {
        case .system: nil
        case .light: NSAppearance(named: .aqua)
        case .dark: NSAppearance(named: .darkAqua)
        }
    }
}

private extension ConfigRecord {
    // 通用偏好不属于运行版本。候选待确认时，无论最后接回哪一代，都应保留最新偏好。
    var preferences: Preferences {
        get { current.preferences }
        set {
            current.preferences = newValue
            pending?.config.preferences = newValue
        }
    }
}

extension AppModel {
    // 本机配置重载和取消标记的并发合并也可能更新外观，不涉及登录项和通知权限。
    func syncAppearance() {
        guard !store.isAdditional else { return }
        NSApp?.appearance = record.current.preferences.appearance.native
    }

    func syncPreferences() {
        syncAppearance()
        guard Bundle.main.bundleIdentifier != nil else { return }
        let status = SMAppService.mainApp.status
        loginNeedsApproval = status == .requiresApproval
        record.preferences.launchAtLogin = status == .enabled
        if config.preferences.notifyOnUnexpectedExit || notificationsDenied {
            Task {
                let permissions = await UNUserNotificationCenter.current().notificationSettings()
                notificationsDenied = permissions.authorizationStatus == .denied
            }
        }
    }

    func updatePreferences(_ value: Preferences) {
        guard !busy, !loadFailed, recovery == nil else { return }
        let old = record.preferences
        // MenuBarExtra 会在刷新时把当前可见值反馈给绑定，不能把它当作一次用户修改。
        guard old != value else { return }
        var preferences = value
        if old.launchAtLogin != value.launchAtLogin {
            do {
                if value.launchAtLogin {
                    try SMAppService.mainApp.register()
                } else {
                    try SMAppService.mainApp.unregister()
                }
            } catch {
                issue = "无法更新登录项：\(error.localizedDescription)"
            }
            let status = SMAppService.mainApp.status
            loginNeedsApproval = status == .requiresApproval
            preferences.launchAtLogin = status == .enabled
        }
        var next = record
        next.preferences = preferences
        guard persist(next) else { return }
        if !old.notifyOnUnexpectedExit && value.notifyOnUnexpectedExit {
            guard Bundle.main.bundleIdentifier != nil else {
                notificationsDenied = true
                return
            }
            Task {
                do {
                    let allowed = try await UNUserNotificationCenter.current().requestAuthorization(options: [.alert])
                    notificationsDenied = !allowed
                } catch {
                    issue = "无法请求通知权限：\(error.localizedDescription)"
                }
            }
        }
    }

    func openLoginSettings() {
        SMAppService.openSystemSettingsLoginItems()
    }

    func openNotificationSettings() {
        if let page = URL(string: "x-apple.systempreferences:com.apple.Notifications-Settings.extension") {
            NSWorkspace.shared.open(page)
        }
    }
}
