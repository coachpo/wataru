import SwiftUI
import Network
import UserNotifications

#if !arch(arm64)
#error("Wataru 仅支持搭载 Apple 芯片的 Mac（arm64）。")
#endif

@main
struct WataruApp: App {
    @NSApplicationDelegateAdaptor(ConsoleDelegate.self) private var delegate

    var body: some Scene {
        let model = delegate.model
        let primary = delegate.collection.primary
        Window("Wataru", id: "console") {
            ConsoleHost(delegate: delegate)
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
            get: { primary.monitoringInBackground || primary.config.preferences.showMenuBar },
            set: { value in
                guard !primary.monitoringInBackground else { return }
                var preferences = primary.config.preferences
                preferences.showMenuBar = value
                primary.updatePreferences(preferences)
            }
        )) {
            TunnelMenu()
                .id(delegate.collection.selected.id)
                .disabled(delegate.collection.stoppingAll)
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
                delegate.collection.openConsole = { [weak delegate] in
                    if delegate?.collection.primary.monitoringInBackground == true {
                        NSApp.setActivationPolicy(.regular)
                        delegate?.collection.primary.monitoringInBackground = false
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
            .environment(delegate.model)
            .id(delegate.collection.selected.id)
            .disabled(delegate.collection.stoppingAll)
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
    let collection: EntryCollection
    var model: AppModel { collection.selected.model }
    weak var window: NSWindow?
    private var allowedToQuit = false
    private let network = NWPathMonitor()
    private var lastPath: NWPath?

    override init() {
        // 回环测试构建使用另一个目录名，不能读写正式应用的配置、后台实例和 UU 登录。
        let name = Bundle.main.object(forInfoDictionaryKey: "WataruDataDirectory") as? String ?? "Wataru"
        let directory = URL.applicationSupportDirectory.appending(path: name, directoryHint: .isDirectory)
        collection = EntryCollection(store: ConfigStore(directory: directory))
        super.init()
    }

    func applicationDidFinishLaunching(_ notification: Notification) {
        signal(SIGPIPE, SIG_IGN)
        collection.onQuit = { [weak self] in
            guard let self else { return }
            if self.collection.hasBackground {
                // 退出界面后仍需跟踪网络、休眠和监管进程，按归属恢复代理与扩展。
                self.collection.primary.monitoringInBackground = true
                self.window?.orderOut(nil)
                NSApp.setActivationPolicy(.accessory)
            } else {
                self.allowedToQuit = true
                NSApp.terminate(nil)
            }
        }
        if Bundle.main.bundleIdentifier != nil {
            UNUserNotificationCenter.current().delegate = self
            collection.onExit = { [weak self] id, name in self?.postExit(id, name) }
        }
        collection.primary.syncPreferences()
        NSWorkspace.shared.notificationCenter.addObserver(
            self, selector: #selector(wake), name: NSWorkspace.didWakeNotification, object: nil
        )
        NSWorkspace.shared.notificationCenter.addObserver(
            self, selector: #selector(suspend), name: NSWorkspace.willSleepNotification, object: nil
        )
        network.pathUpdateHandler = { [weak self] path in
            Task { @MainActor in
                guard let self else { return }
                if self.lastPath != path { self.collection.networkChanged(NetworkCategory(path)) }
                self.lastPath = path
            }
        }
        network.start(queue: .main)
        collection.startMonitoring()
    }

    @objc private func wake() {
        collection.networkChanged(NetworkCategory(network.currentPath))
    }

    @objc private func suspend() { collection.localTun.suspend() }

    func applicationDidBecomeActive(_ notification: Notification) {
        collection.primary.syncPreferences()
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
        collection.endMonitoring()
    }

    private func postExit(_ id: UUID, _ entryName: String) {
        guard !collection.primary.notificationsDenied else { return }
        let content = UNMutableNotificationContent()
        content.title = "本地\(entryName)异常退出"
        content.body = "打开控制台查看当前状态与最近事件。"
        let request = UNNotificationRequest(identifier: id.uuidString, content: content, trigger: nil)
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
        let id = response.notification.request.identifier
        await MainActor.run {
            model.openConsole()
            collection.showExit(id)
        }
    }
}
