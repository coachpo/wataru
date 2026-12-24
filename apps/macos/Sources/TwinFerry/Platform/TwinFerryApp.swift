import SwiftUI
import Network
import UserNotifications

@main
struct TwinFerryApp: App {
    @NSApplicationDelegateAdaptor(ConsoleDelegate.self) private var delegate

    var body: some Scene {
        let model = delegate.model
        Window("TwinFerry", id: "console") {
            ConsoleHost(delegate: delegate)
                .environment(model)
        }
        .windowStyle(.hiddenTitleBar)
        .defaultSize(width: model.showWizard ? 900 : 960, height: model.showWizard ? 600 : 640)
        .commands {
            CommandGroup(replacing: .appSettings) {
                Button("设置…") { delegate.settings() }
                    .keyboardShortcut(",")
            }
            CommandGroup(replacing: .newItem) {
                Button("打开控制台") { model.openConsole() }
                    .keyboardShortcut("o")
            }
            CommandGroup(after: .textEditing) {
                Button("查找", action: model.findActivity)
                    .keyboardShortcut("f")
                    .disabled(!model.canFindActivity)
            }
        }

        MenuBarExtra(isInserted: Binding(
            get: { model.monitoringInBackground || model.config.preferences.showMenuBar },
            set: { value in
                guard !model.monitoringInBackground else { return }
                var preferences = model.config.preferences
                preferences.showMenuBar = value
                model.updatePreferences(preferences)
            }
        )) {
            TunnelMenu()
                .modifier(ConsoleOpener(delegate: delegate))
                .environment(model)
        } label: {
            MenuLabel().environment(model)
        }
        .menuBarExtraStyle(.window)
    }
}

private struct ConsoleOpener: ViewModifier {
    @Environment(\.openWindow) private var openWindow
    let delegate: ConsoleDelegate

    func body(content: Content) -> some View {
        content
            .onAppear {
                let action = openWindow
                delegate.model.openConsole = { [weak delegate] in
                    if delegate?.model.monitoringInBackground == true {
                        NSApp.setActivationPolicy(.regular)
                        delegate?.model.monitoringInBackground = false
                    }
                    NSApp.activate(ignoringOtherApps: true)
                    if let window = delegate?.window {
                        window.deminiaturize(nil)
                        window.makeKeyAndOrderFront(nil)
                    } else {
                        action(id: "console")
                    }
                }
            }
    }
}

private struct ConsoleHost: View {
    let delegate: ConsoleDelegate

    var body: some View {
        ConsoleRoot()
            .background(WindowLink(delegate: delegate))
            .modifier(ConsoleOpener(delegate: delegate))
    }
}

private struct WindowLink: NSViewRepresentable {
    let delegate: ConsoleDelegate

    final class Link: NSView {
        weak var owner: ConsoleDelegate?

        override func viewDidMoveToWindow() {
            super.viewDidMoveToWindow()
            guard let window, let owner else { return }
            owner.window = window
            window.isRestorable = false
            window.titlebarSeparatorStyle = .none
            let close = window.standardWindowButton(.closeButton)
            close?.target = owner
            close?.action = #selector(ConsoleDelegate.closeConsole)
        }
    }

    func makeNSView(context: Context) -> Link {
        let view = Link()
        view.owner = delegate
        return view
    }

    func updateNSView(_ nsView: Link, context: Context) {}
}

@MainActor
final class ConsoleDelegate: NSObject, NSApplicationDelegate, UNUserNotificationCenterDelegate {
    let model: AppModel
    weak var window: NSWindow?
    private var allowedToQuit = false
    private var monitorTask: Task<Void, Never>?
    private let network = NWPathMonitor()
    private var lastPath: NWPath?

    override init() {
        // 回环测试构建使用另一个目录名，不能读写正式应用的配置、后台实例和 UU 登录。
        let name = Bundle.main.object(forInfoDictionaryKey: "TwinFerryDataDirectory") as? String ?? "TwinFerry"
        let directory = URL.applicationSupportDirectory.appending(path: name, directoryHint: .isDirectory)
        model = AppModel(store: ConfigStore(directory: directory))
        super.init()
    }

    func applicationDidFinishLaunching(_ notification: Notification) {
        signal(SIGPIPE, SIG_IGN)
        model.quitApplication = { [weak self] in
            guard let self else { return }
            if self.model.snapshot.instance != nil {
                // 退出界面后仍需跟踪网络、休眠和监管进程，按归属恢复代理与扩展。
                self.model.monitoringInBackground = true
                self.window?.orderOut(nil)
                NSApp.setActivationPolicy(.accessory)
            } else {
                self.allowedToQuit = true
                NSApp.terminate(nil)
            }
        }
        if Bundle.main.bundleIdentifier != nil {
            UNUserNotificationCenter.current().delegate = self
            model.unexpectedExit = { [weak self] name in self?.postExit(name) }
        }
        model.syncPreferences()
        NSWorkspace.shared.notificationCenter.addObserver(
            self, selector: #selector(wake), name: NSWorkspace.didWakeNotification, object: nil
        )
        network.pathUpdateHandler = { [weak self] path in
            Task { @MainActor in
                guard let self else { return }
                if self.lastPath != path { self.model.networkEnvironmentChanged(NetworkCategory(path)) }
                self.lastPath = path
            }
        }
        network.start(queue: .main)
        monitorTask = Task { [model] in
            await model.bootstrap()
            while !Task.isCancelled {
                let interval = model.snapshot.state == .absent ? 5 : 1
                try? await Task.sleep(for: .seconds(interval))
                guard !Task.isCancelled else { return }
                await model.syncStatus()
            }
        }
    }

    @objc private func wake() {
        model.networkEnvironmentChanged(NetworkCategory(network.currentPath))
    }

    func applicationDidBecomeActive(_ notification: Notification) {
        model.syncPreferences()
    }

    func settings() {
        model.openConsole()
        if window?.attachedSheet == nil { model.navigate(.settings) }
    }

    @objc func closeConsole() {
        guard model.confirmation == nil, window?.attachedSheet == nil else { return }
        model.guardChanges {
            if self.model.showWizard && !self.model.busy && !self.model.persistWizard() { return }
            self.window?.orderOut(nil)
        }
    }

    func applicationShouldHandleReopen(_ sender: NSApplication, hasVisibleWindows flag: Bool) -> Bool {
        if window == nil { return true }
        model.openConsole()
        return false
    }

    func applicationShouldTerminateAfterLastWindowClosed(_ sender: NSApplication) -> Bool { false }

    func applicationShouldTerminate(_ sender: NSApplication) -> NSApplication.TerminateReply {
        if allowedToQuit { return .terminateNow }
        Task { @MainActor in
            if self.window?.attachedSheet != nil { self.model.openConsole() }
            else { self.model.requestQuit() }
        }
        return .terminateCancel
    }

    func applicationWillTerminate(_ notification: Notification) {
        network.cancel()
        monitorTask?.cancel()
        model.probe.cancel()
    }

    private func postExit(_ entryName: String) {
        guard !model.notificationsDenied else { return }
        let content = UNMutableNotificationContent()
        content.title = "本地\(entryName)异常退出"
        content.body = "打开控制台查看当前状态与最近事件。"
        let request = UNNotificationRequest(identifier: "proxy-exit", content: content, trigger: nil)
        UNUserNotificationCenter.current().add(request) { [weak self] error in
            if error != nil {
                Task { @MainActor in self?.model.issue = "无法发送通知，请核对系统通知设置。" }
            }
        }
    }

    nonisolated func userNotificationCenter(_ center: UNUserNotificationCenter,
                                            willPresent notification: UNNotification) async -> UNNotificationPresentationOptions {
        [.banner]
    }

    nonisolated func userNotificationCenter(_ center: UNUserNotificationCenter,
                                            didReceive response: UNNotificationResponse) async {
        await MainActor.run {
            model.openConsole()
            model.navigate(.overview)
        }
    }
}
