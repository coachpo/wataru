import AppKit
import SwiftUI

/// 把这台 Mac 作为出口提供给其他设备。目标由这台 Mac 解析和连接，与本地代理分开启停。
struct SharingView: View {
    @Environment(AppModel.self) private var model

    var body: some View {
        ConsolePage("提供网络出口") {
            if let collection = model.entries {
                ExitPage(exit: collection.sharing, collection: collection).id(collection.sharing.record.version)
            } else {
                ContentUnavailableView("暂不可用", systemImage: "dot.radiowaves.left.and.right")
            }
        }
    }
}

private struct ExitPage: View {
    @Environment(AppModel.self) private var model
    let exit: ExitModel
    let collection: EntryCollection
    @State private var draft: ExitSettings
    @State private var failure: String?

    init(exit: ExitModel, collection: EntryCollection) {
        self.exit = exit
        self.collection = collection
        _draft = State(initialValue: exit.settings)
    }

    private var errors: [String: String] {
        draft.errors.merging(draft == exit.settings ? exit.fieldErrors : [:]) { _, reported in reported }
            .filter { key, _ in changed || exit.isConfigured || key != "exitName" || !draft.name.isEmpty }
    }
    private var changed: Bool { draft != exit.settings }

    var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 22) {
                header
                if let message = exit.issue ?? failure { FieldNote(message, warning: true) }
                if exit.isListening { traffic }
                form
                if exit.isConfigured {
                    material
                    connecting
                    diagnostics
                }
            }
            .frame(maxWidth: .infinity, alignment: .leading)
            .padding(2)
        }
        .scrollBounceBehavior(.basedOnSize)
        .onChange(of: draft) { model.dirty = changed }
        .onAppear { exit.refresh() }
    }

    // MARK: 状态

    private var header: some View {
        VStack(alignment: .leading, spacing: 8) {
            HStack(spacing: 10) {
                Circle().fill(exit.isListening ? Palette.positive : Palette.secondary).frame(width: 12, height: 12)
                    .accessibilityHidden(true)
                Text(exit.title).font(.system(size: 18, weight: .semibold)).accessibilityAddTraits(.isHeader)
                if exit.busy { ProgressView().controlSize(.small) }
                Spacer(minLength: 4)
                switch exit.snapshot.state {
                case .listening, .absent:
                    Toggle("提供网络出口", isOn: Binding(
                        get: { exit.isListening },
                        set: { $0 ? exit.start() : confirmStop() }
                    ))
                    .labelsHidden().toggleStyle(.switch).tint(.green)
                    .disabled(exit.busy || changed || (exit.snapshot.state == .absent && !exit.canStart))
                case .backoff, .starting:
                    Button("停止重试", action: exit.stop).disabled(exit.busy || !exit.isRunning)
                default:
                    Button("刷新状态", action: exit.refresh)
                }
            }
            if exit.isListening, let address = exit.snapshot.boundAddress, let port = exit.snapshot.boundPort {
                Text("监听 \(authority(address, port))").font(.system(.body, design: .monospaced))
                    .textSelection(.enabled)
            }
            if let connector = exit.snapshot.connector { OutboundStatusLabel(status: connector.status) }
            if exit.needsRestart {
                HStack {
                    FieldNote("设置或身份已更改，正在运行的出口重启后才会采用。", warning: true)
                    Button("重启出口…", action: confirmRestart).disabled(exit.busy || changed)
                }
            }
            Text("其他设备通过它使用这台 Mac 的网络。目标由这台 Mac 解析和连接，不经过其他出口。电脑睡眠时出口随之中断。")
                .foregroundStyle(Palette.secondary)
                .fixedSize(horizontal: false, vertical: true)
            if collection.localTun.ownsCapture {
                FieldNote("本地 TUN 正在接管这台 Mac 的部分流量。出口不能访问被接管的目标，客户端会收到连接失败。", warning: true)
            }
        }
    }

    private var traffic: some View {
        let metrics = exit.snapshot.metrics
        return VStack(alignment: .leading, spacing: 8) {
            FormCaption("客户端连接")
            GroupCard {
                HStack(spacing: 24) {
                    total("活动连接", metrics.map { String($0.active.count) })
                    total("累计连接", metrics.map { String($0.totals.connections) })
                    total("客户端上传", metrics.map { ActivityFormat.bytes($0.totals.upBytes) })
                    total("客户端下载", metrics.map { ActivityFormat.bytes($0.totals.downBytes) })
                }
                .padding(16)
                ForEach((metrics?.active ?? []).prefix(20)) { connection in
                    Divider().padding(.horizontal, 12)
                    HStack(spacing: 12) {
                        Text(connection.target ?? connection.kind.uppercased()).fontWeight(.medium)
                        Text("来自 \(connection.peer)").foregroundStyle(Palette.secondary)
                        Spacer(minLength: 4)
                        Text("\(ActivityFormat.bytes(connection.upBytes)) ↑ \(ActivityFormat.bytes(connection.downBytes)) ↓ · \(ActivityFormat.duration(connection.elapsedMs))")
                            .foregroundStyle(Palette.secondary)
                    }
                    .monospacedDigit().lineLimit(1).truncationMode(.middle)
                    .padding(.horizontal, 16).frame(minHeight: 36)
                    .accessibilityElement(children: .combine)
                }
                if let count = metrics?.active.count, count > 20 {
                    Text("另有 \(count - 20) 条连接").foregroundStyle(Palette.secondary)
                        .padding(.horizontal, 16).padding(.bottom, 10)
                }
            }
        }
    }

    private func total(_ label: String, _ value: String?) -> some View {
        VStack(alignment: .leading, spacing: 4) {
            Text(label).font(.callout).foregroundStyle(Palette.secondary)
            Text(value ?? "—").font(.title3.weight(.semibold)).monospacedDigit()
        }
        .frame(maxWidth: .infinity, alignment: .leading)
        .accessibilityElement(children: .combine)
    }

    // MARK: 设置

    private var form: some View {
        VStack(alignment: .leading, spacing: 8) {
            FormCaption("出口设置")
            GroupCard {
                TextSetting("出口名称", field: "exitName", value: $draft.name, placeholder: "例如：书房 Mac", errors: errors)
                Divider().padding(.horizontal, 12)
                TextSetting("证书名称", field: "exitServerName", value: $draft.serverName,
                            placeholder: "mac.example.com", errors: errors)
                    .disabled(exit.isConfigured)
                Divider().padding(.horizontal, 12)
                SettingRow(title: "监听范围", error: errors["exitAddress"]) {
                    HStack {
                        Picker("监听范围", selection: $draft.scope) {
                            ForEach(ExitScope.allCases, id: \.self) { Text($0.title).tag($0) }
                        }
                        .labelsHidden().pickerStyle(.segmented).fixedSize()
                        if draft.scope == .custom {
                            TextField("监听地址", text: $draft.address, prompt: Text("192.0.2.10"))
                                .labelsHidden().textFieldStyle(.roundedBorder)
                        }
                    }
                }
                Divider().padding(.horizontal, 12)
                TextSetting("监听端口", field: "exitPort", value: $draft.port, placeholder: ExitSettings.defaultPort,
                            errors: errors, inputWidth: 120)
                Divider().padding(.horizontal, 12)
                toggle("允许转发 UDP", $draft.udp)
                Divider().padding(.horizontal, 12)
                toggle("使用 Cloudflare Tunnel 转入", $draft.usesTunnel)
                if draft.usesTunnel {
                    Divider().padding(.horizontal, 12)
                    SettingRow(title: "连接器令牌", error: errors["tunnelToken"]) {
                        HStack {
                            Text(draft.tunnelTokenFile.isEmpty ? "未选择"
                                 : URL(filePath: draft.tunnelTokenFile).lastPathComponent)
                                .foregroundStyle(Palette.secondary).lineLimit(1).truncationMode(.middle)
                                .help(draft.tunnelTokenFile)
                            Spacer()
                            Button("选择文件…", action: chooseToken)
                        }
                    }
                }
                Divider().padding(.horizontal, 12)
                toggle("打开控制台时启动", $draft.startOnOpen)
            }
            .disabled(!exit.canEdit)
            if draft.scope != .local {
                FieldNote("同一网络中的设备可以连到这个端口。没有客户端凭据的连接在认证前就会被拒绝，不会访问任何目标。", warning: true)
            }
            if exit.isConfigured {
                FieldNote("证书名称写在证书里。需要更换时，请先更换身份。")
            }
            FieldNote("IP 隧道需要 Linux 出口，这台 Mac 只提供 TCP 和 UDP 转发。")
            HStack {
                if exit.isConfigured {
                    Button("保存设置") { save() }
                        .buttonStyle(.borderedProminent)
                        .disabled(!changed || !exit.canEdit || !draft.errors.isEmpty)
                    Button("还原") { draft = exit.settings }.disabled(!changed)
                } else {
                    Button("创建出口身份") { exit.issueIdentity(for: draft) }
                        .buttonStyle(.borderedProminent)
                        .disabled(!exit.canEdit || !draft.errors.isEmpty)
                }
            }
            .controlSize(.large)
        }
    }

    private func toggle(_ title: String, _ value: Binding<Bool>) -> some View {
        SettingRow(title: title) {
            HStack {
                Spacer()
                Toggle(title, isOn: value).labelsHidden().toggleStyle(.switch)
            }
        }
    }

    private func save() {
        if let message = exit.conflict(draft) {
            exit.fieldErrors = ["exitPort": message]
            exit.issue = message
            return
        }
        if exit.save(draft) { model.dirty = false }
    }

    private func chooseToken() {
        guard let window = NSApp.keyWindow else { return }
        let panel = NSOpenPanel()
        panel.title = "选择 Cloudflare Tunnel 连接器令牌"
        panel.message = "只记录文件位置，不读取内容。它与 Access 登录和隧道客户端凭据是不同的东西。"
        panel.showsHiddenFiles = true
        panel.beginSheetModal(for: window) { response in
            if response == .OK, let url = panel.url { draft.tunnelTokenFile = url.path }
        }
    }

    // MARK: 身份与接入

    private var material: some View {
        VStack(alignment: .leading, spacing: 8) {
            FormCaption("身份与客户端材料")
            GroupCard {
                SettingRow(title: "证书到期") {
                    let expiry = exit.identity?.expiry
                    Text(expiry?.formatted(date: .long, time: .omitted) ?? "未知")
                        .foregroundStyle(expiry.map { $0 < .now.addingTimeInterval(30 * 86_400) } == true ? Palette.warning : Palette.text)
                }
                Divider().padding(.horizontal, 12)
                SettingRow(title: "证书指纹") {
                    Text(exit.identity?.fingerprint ?? "未知")
                        .font(.system(.callout, design: .monospaced))
                        .lineLimit(1).truncationMode(.middle).help(exit.identity?.fingerprint ?? "")
                        .textSelection(.enabled)
                }
            }
            HStack {
                Button("导出客户端材料…", action: export).disabled(exit.identity == nil)
                Button("更换身份和凭据…", action: confirmRotation).disabled(!exit.canEdit || changed)
                if exit.canRestoreIdentity {
                    Button("退回上一套身份…", action: confirmRestore).disabled(changed)
                }
            }
            FieldNote("材料只含信任证书和客户端凭据。服务器私钥始终留在这台 Mac，不会随材料或配置备份导出。")
        }
    }

    private var connecting: some View {
        VStack(alignment: .leading, spacing: 8) {
            FormCaption("客户端怎样连接")
            GroupCard {
                guide("局域网或公网 TCP", "network",
                      draft.scope == .local ? "当前只监听本机。改为「局域网」后，客户端用这台 Mac 的地址和端口添加「通用 TCP」线路。"
                      : "客户端添加「通用 TCP」线路，拨号地址填这台 Mac 的地址，端口 \(exit.settings.port)。")
                Divider().padding(.horizontal, 12)
                guide("Cloudflare Tunnel", "cloud",
                      "在 Cloudflare 为隧道发布一个 TCP 主机名，服务填 tcp://127.0.0.1:\(exit.settings.port)，并在上面选择连接器令牌。客户端添加「Cloudflare」线路，填写该主机名。")
                Divider().padding(.horizontal, 12)
                guide("UU 远程", "display",
                      "在这台 Mac 运行官方 UU 远程被控端并保持登录。客户端添加「UU 远程」线路，选择这台设备，出口端点填 127.0.0.1:\(exit.settings.port)。")
            }
        }
    }

    private func guide(_ title: String, _ symbol: String, _ text: String) -> some View {
        HStack(alignment: .top, spacing: 12) {
            Image(systemName: symbol).foregroundStyle(Palette.accent).frame(width: 22)
            VStack(alignment: .leading, spacing: 4) {
                Text(title).fontWeight(.medium)
                Text(text).foregroundStyle(Palette.secondary).fixedSize(horizontal: false, vertical: true)
                    .textSelection(.enabled)
            }
        }
        .padding(16)
        .frame(maxWidth: .infinity, alignment: .leading)
        .accessibilityElement(children: .combine)
    }

    private var diagnostics: some View {
        VStack(alignment: .leading, spacing: 8) {
            FormCaption("核对与日志")
            HStack(spacing: 12) {
                Button("核对出口", action: exit.verify).disabled(!exit.isListening || exit.busy || exit.needsRestart)
                if let result = exit.verification {
                    Label("证书和凭据有效 · TCP\(result.capabilities.udp ? " 和 UDP" : "")", systemImage: "checkmark.circle.fill")
                        .foregroundStyle(Palette.positive)
                } else {
                    Text("以客户端身份连接自己的出口，不访问任何目标，也不能说明其他设备能连到这里。")
                        .foregroundStyle(Palette.secondary).fixedSize(horizontal: false, vertical: true)
                }
            }
            if !exit.recent.isEmpty {
                GroupCard {
                    ForEach(exit.recent.prefix(12)) { event in
                        if event.id != exit.recent.first?.id { Divider().padding(.horizontal, 12) }
                        HStack(spacing: 12) {
                            Text(event.localTime).foregroundStyle(Palette.secondary)
                            Text([event.displayMessage, event.target, event.code].compactMap { $0 }.joined(separator: " · "))
                                .foregroundStyle(event.level == "ERROR" ? Palette.failure : Palette.text)
                            Spacer(minLength: 0)
                        }
                        .monospacedDigit().lineLimit(1).truncationMode(.middle)
                        .help(event.displayMessage)
                        .padding(.horizontal, 16).frame(minHeight: 32)
                    }
                }
            }
        }
    }

    // MARK: 确认

    private func confirmStop() {
        let count = exit.snapshot.metrics.map { "当前有 \($0.active.count) 条客户端连接。" } ?? ""
        model.confirm(Confirmation(symbol: "stop.fill", title: "停止提供网络出口？",
                                   detail: "\(count)停止后，使用此出口的设备会断开。本地代理不受影响。",
                                   action: "停止出口", destructive: true, perform: exit.stop))
    }

    private func confirmRestart() {
        model.confirm(Confirmation(symbol: "arrow.clockwise", title: "重启网络出口？",
                                   detail: "使用此出口的设备会短暂断开。本地代理不受影响。",
                                   action: "重启出口", perform: exit.restart))
    }

    private func confirmRotation() {
        model.confirm(Confirmation(
            symbol: "key", title: "更换出口身份和凭据？",
            detail: "将签发新的证书和客户端凭据。重启出口后，所有客户端都要换用新导出的材料才能连接。当前身份会保留，可以退回。",
            action: "更换身份", destructive: true
        ) { exit.issueIdentity(for: exit.settings) })
    }

    private func confirmRestore() {
        model.confirm(Confirmation(
            symbol: "arrow.uturn.backward", title: "退回上一套身份？",
            detail: "重启出口后，只有使用上一套材料的客户端可以连接。",
            action: "退回", perform: exit.restoreIdentity))
    }

    private func export() {
        guard let window = NSApp.keyWindow else { return }
        failure = nil
        let panel = NSSavePanel()
        panel.title = "导出客户端材料"
        panel.prompt = "导出"
        panel.nameFieldStringValue = "\(exit.name) 客户端材料"
        panel.message = "将创建一个文件夹，包含信任证书、客户端凭据和连接说明。凭据等同密码，请妥善传送。"
        panel.beginSheetModal(for: window) { response in
            guard response == .OK, let url = panel.url else { return }
            do {
                try exit.exportMaterial(to: url)
                model.notify("已导出客户端材料")
            } catch CocoaError.fileWriteFileExists {
                failure = "同名文件夹已存在，请换一个名称。"
            } catch { failure = "导出失败：\(error.localizedDescription)" }
        }
    }
}
