import AppKit
import SwiftUI
import UniformTypeIdentifiers

struct BackupControls: View {
    @Environment(AppModel.self) private var model
    @State private var preview: Preview?
    @State private var failure: String?

    private struct Preview: Identifiable {
        let id = UUID()
        let backup: ConfigurationBackup
    }

    var body: some View {
        if let collection = model.entries {
            VStack(alignment: .leading, spacing: 8) {
                if !model.showWizard { FormCaption("备份与恢复") }
                HStack {
                    if !model.showWizard {
                        Button("导出配置…") { export(collection) }
                    }
                    Button("恢复配置…") { chooseBackup(collection) }
                        .disabled(collection.restoreBlocker != nil)
                    if collection.canUndoRestore {
                        Button("切回上次配置…") { undo(collection) }
                            .disabled(collection.restoreBlocker != nil)
                    }
                }
                if let blocker = collection.restoreBlocker { FieldNote(blocker) }
                if let failure { FieldNote(failure, warning: true) }
            }
            .sheet(item: $preview) { item in
                BackupPreview(collection: collection, backup: item.backup) { preview = nil }
            }
        }
    }

    private func export(_ collection: EntryCollection) {
        guard let window = NSApp.keyWindow else { return }
        failure = nil
        let panel = NSSavePanel()
        panel.title = "导出所有入口配置"
        panel.nameFieldStringValue = "Wataru.json"
        panel.allowedContentTypes = [.json]
        panel.message = "备份包含服务器名称、诊断网址和分流规则，请妥善保管。请另行保存 CA 和客户端凭据，账号授权不会导出。"
        panel.beginSheetModal(for: window) { response in
            guard response == .OK, let url = panel.url else { return }
            do {
                try collection.exportBackup().write(to: url, options: .atomic)
                model.notify("已导出所有入口配置")
            } catch {
                failure = "导出失败：\(error.localizedDescription)"
            }
        }
    }

    private func chooseBackup(_ collection: EntryCollection) {
        guard let window = NSApp.keyWindow else { return }
        failure = nil
        let panel = NSOpenPanel()
        panel.title = "选择 Wataru 配置备份"
        panel.prompt = "预览"
        panel.allowedContentTypes = [.json]
        panel.beginSheetModal(for: window) { response in
            guard response == .OK, let url = panel.url else { return }
            do {
                preview = Preview(backup: try ConfigurationBackup.read(Data(contentsOf: url)))
            } catch {
                failure = "无法打开备份：\(error.localizedDescription)"
            }
        }
    }

    private func undo(_ collection: EntryCollection) {
        failure = nil
        model.confirm(Confirmation(
            symbol: "arrow.uturn.backward", title: "切回上次配置？",
            detail: "本次恢复前的所有入口将重新显示。请先确认不需要当前未保存的编辑。",
            action: "切回上次配置"
        ) {
            do { try collection.undoRestore() }
            catch { failure = "无法切回：\(error.localizedDescription)" }
        })
    }
}

/// 只编辑本次预览的副本；每个入口独立选择路径，即使它们有相同的出口名称或标识。
struct BackupPreview: View {
    let collection: EntryCollection
    let close: () -> Void
    @State private var backup: ConfigurationBackup
    @State private var failure: String?

    init(collection: EntryCollection, backup: ConfigurationBackup, close: @escaping () -> Void) {
        self.collection = collection
        self.close = close
        _backup = State(initialValue: backup)
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 12) {
            Text("恢复 \(backup.items.count) 个入口").font(.title2.bold())
            Text("请核对入口和线路。恢复后可切回原配置，未保存的引导将被替换。不会启动入口或接管系统网络。")
                .fixedSize(horizontal: false, vertical: true)
            ViewThatFits(in: .vertical) {
                contents.fixedSize(horizontal: false, vertical: true)
                ScrollView { contents }
            }
            if let message = collection.restoreBlocker ?? failure { FieldNote(message, warning: true) }
            Divider()
            HStack {
                Spacer()
                Button("取消", action: close).keyboardShortcut(.cancelAction)
                Button("恢复全部入口", action: restore)
                    .buttonStyle(.borderedProminent)
                    .disabled(collection.restoreBlocker != nil)
            }
        }
        .padding(22)
        .frame(width: 580, height: min(610, (NSScreen.main?.visibleFrame.height ?? 720) - 100))
    }

    private var contents: some View {
        VStack(alignment: .leading, spacing: 16) {
            FieldNote("可以稍后在「出口与线路」补齐身份。此处仅引用文件；要移动原件，请先编辑出口并选择「导入到“渡”」。不要选择服务器私钥。")
            ForEach(backup.items.indices, id: \.self) { index in
                entry(at: index)
            }
            if backup.items.contains(where: { $0.config.routes.contains { $0.transport == .tcp } }) {
                FieldNote("通用 TCP 如使用端口映射，请先在原程序中恢复映射。")
            }
        }
        .padding(.trailing, 10)
    }

    private func entry(at index: Int) -> some View {
        let item = backup.items[index]
        let config = item.config
        let proxy = config.proxy
        let host = proxy.listenHost.contains(":") ? "[\(proxy.listenHost)]" : proxy.listenHost
        let port = proxy.listenPort == "0" ? "自动" : proxy.listenPort
        return GroupCard {
            VStack(alignment: .leading, spacing: 8) {
                HStack {
                    Text(item.name).font(.headline).accessibilityAddTraits(.isHeader)
                    if index == 0 { Text("主入口").foregroundStyle(Palette.accent) }
                    Spacer()
                    Text("\(host):\(port)").monospacedDigit()
                }
                if let target = proxy.fixedTarget {
                    Text("固定 TCP 映射 → \(target)")
                } else {
                    Text("\(config.policy.mode.title) · \(config.policy.rules.count) 条规则")
                }
                Text("默认出口：\(config.outbound.map(config.title) ?? "未选择") · 建链超时 \(config.limits.connectSeconds) 秒")
                    .foregroundStyle(Palette.secondary)
                if config.capture.mode != .manual || config.preferences.startOnOpen {
                    let capture = config.capture.mode.title
                    let startup = config.preferences.startOnOpen ? "自动启动" : "手动启动"
                    FieldNote("原设置：\(capture)、\(startup)。恢复后请按需重新启用。")
                }
                ForEach(config.endpoints.indices, id: \.self) { endpointIndex in
                    let endpoint = config.endpoints[endpointIndex]
                    Divider()
                    Text("出口：\(endpoint.name) · \(endpoint.serverName)").fontWeight(.medium)
                    ForEach(config.routes.filter { $0.endpointID == endpoint.id }) { route in
                        let label = route.id == config.remoteRoute?.id ? "所选线路" : "线路"
                        let address = route.transport == .uu
                            ? "请重新选择设备 · 远端 \(route.uu?.address ?? "待设置")" : route.address
                        Text("\(label)：\(route.name) · \(route.transport.title) · \(address)")
                            .font(.callout)
                    }
                    RestoreFiles(endpoint: $backup.items[index].config.endpoints[endpointIndex])
                }
            }
            .frame(maxWidth: .infinity, alignment: .leading)
            .padding(14)
        }
    }

    private func restore() {
        do {
            try collection.restore(backup)
            close()
        } catch {
            failure = "恢复失败：\(error.localizedDescription)"
        }
    }
}

struct RestoreChecklist: View {
    @Environment(AppModel.self) private var model
    let review: RestoreReview

    var body: some View {
        let config = model.config
        let missing = config.endpoints.filter { !$0.errors.isEmpty }
        let devices = config.routes.filter { $0.transport == .uu && $0.errors["device"] != nil }
        VStack(alignment: .leading, spacing: 8) {
            Text("恢复后核对").font(.headline)
            ForEach(missing) { endpoint in
                Button("补齐“\(endpoint.name)”的身份材料…") {
                    model.browsedEndpointID = endpoint.id
                    model.editor = .endpoint(endpoint)
                }
            }
            ForEach(devices) { route in
                Button("登录 UU 并为“\(route.name)”重选设备…") {
                    model.browsedEndpointID = route.endpointID
                    model.editor = .route(route)
                }
            }
            if config.routes.contains(where: { $0.transport == .cloudflare }) {
                FieldNote("如需 Access 授权，请在 Cloudflare 线路中重新登录。")
            }
            if review.capture.mode != .manual && config.capture.mode == .manual {
                Button("重新设置\(review.capture.mode.title)\(review.capture.dnsProxy ? "和 DNS 代理" : "")…") {
                    model.page = .settings
                    model.settingsTab = .capture
                    model.captureDraftMode = review.capture.mode
                }
                FieldNote("恢复时不接管系统网络，请核对网络服务和权限后再应用。")
            }
            if review.startOnOpen && !config.preferences.startOnOpen {
                Button("确认打开应用时启动此入口") {
                    var preferences = config.preferences
                    preferences.startOnOpen = true
                    model.updatePreferences(preferences)
                }
                .disabled(!config.errors.isEmpty)
            }
            Button("核对完成，使用当前设置") {
                var next = model.record
                next.restoreReview = nil
                model.persist(next)
            }
            .disabled(!missing.isEmpty || !devices.isEmpty)
        }
        .disabled(!model.canEdit)
        .padding(14)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(Palette.hint, in: .rect(cornerRadius: 12))
    }
}

private struct RestoreFiles: View {
    @Binding var endpoint: Endpoint

    var body: some View {
        file("信任证书", path: $endpoint.caFile,
             empty: endpoint.requiresPrivateCA == true ? "请补选私有 CA" : "默认信任")
        file("客户端凭据", path: $endpoint.tokenFile, empty: "待补齐")
    }

    private func file(_ title: String, path: Binding<String>, empty: String) -> some View {
        let value = path.wrappedValue
        return HStack {
            Text(title)
            Spacer()
            Text(value.isEmpty ? empty : URL(filePath: value).lastPathComponent)
                .foregroundStyle(Palette.secondary)
                .lineLimit(1).truncationMode(.middle)
                .help(value.isEmpty ? empty : value)
            if !value.isEmpty {
                Button("取消关联") { path.wrappedValue = "" }
                    .accessibilityLabel("取消关联\(endpoint.name)的\(title)")
            }
            Button("选择…") {
                guard let window = NSApp.keyWindow else { return }
                let panel = NSOpenPanel()
                panel.title = "为“\(endpoint.name)”选择\(title)"
                panel.showsHiddenFiles = true
                panel.beginSheetModal(for: window) { response in
                    if response == .OK, let url = panel.url { path.wrappedValue = url.path }
                }
            }
            .accessibilityLabel("选择\(endpoint.name)的\(title)")
        }
    }
}
