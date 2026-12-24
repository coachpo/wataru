import SwiftUI

/// 线路表单中的内置 UU 部分：登录、设备和出口端点。引导与线路编辑共用。
struct UURouteFields: View {
    @Environment(AppModel.self) private var model
    @Binding var destination: UUDestination?
    let runtime: RuntimeConfig
    let errors: [String: String]
    @State private var showEndpoint = false

    private var uu: Binding<UUDestination> {
        Binding { destination ?? UUDestination() } set: { destination = $0 }
    }

    private var endpointIssue: Bool { errors["exitHost"] != nil || errors["exitPort"] != nil }

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            GroupCard {
                UUSignInRow(runtime: runtime)
                if model.uu.isSigningIn {
                    Divider().padding(.horizontal, 12)
                    UULoginPanel(runtime: runtime).id("login")
                } else if model.uu.identity == .authorized || !uu.wrappedValue.deviceID.isEmpty {
                    Divider().padding(.horizontal, 12)
                    UUDeviceRows(destination: uu, runtime: runtime)
                }
                Divider().padding(.horizontal, 12)
                endpoint
            }
            .id("device")
            if let message = errors["device"], model.formErrors["device"] != nil {
                FieldNote(message, warning: true)
            }
            FieldNote("无需安装 UU 官方客户端或建立端口映射。Linux 设备上保持 uu-host 和 twinferry-server 运行即可。")
        }
        // 因错误展开后保持展开，不在输入第一个有效字符时收起。
        .onChange(of: endpointIssue, initial: true) { if endpointIssue { showEndpoint = true } }
        .task(id: runtime) { await model.uu.load(using: runtime) }
        .onDisappear { model.uu.cancelSignIn() }
    }

    @ViewBuilder private var endpoint: some View {
        SettingRow(title: "出口端点") {
            HStack(spacing: 8) {
                Text(uu.wrappedValue.address)
                    .monospacedDigit()
                    .lineLimit(1)
                    .truncationMode(.middle)
                    .foregroundStyle(endpointIssue ? Palette.failure : Palette.secondary)
                    .help("从 UU 设备上访问的隧道服务地址")
                Spacer(minLength: 0)
                Button(showEndpoint ? "收起" : "修改…") { showEndpoint.toggle() }
                    .buttonStyle(.link)
                    .disabled(endpointIssue)
                    .accessibilityLabel(showEndpoint ? "收起出口端点" : "修改出口端点")
            }
        }
        if showEndpoint {
            Divider().padding(.horizontal, 12)
            TextSetting("端点主机", field: "exitHost", value: uu.host, placeholder: "127.0.0.1", errors: errors)
            Divider().padding(.horizontal, 12)
            TextSetting("端点端口", field: "exitPort", value: uu.port, placeholder: "57723", errors: errors)
            FieldNote("这是 twinferry-server 在 Linux 设备上的监听地址，不是这台 Mac 的端口，也不是要访问的网站。")
                .padding(.horizontal, 16)
                .padding(.bottom, 12)
                .frame(maxWidth: .infinity, alignment: .leading)
        }
    }
}

/// 登录状态和入口。不会自动弹出二维码。
private struct UUSignInRow: View {
    @Environment(AppModel.self) private var model
    let runtime: RuntimeConfig

    private var account: UUAccount { model.uu }

    private var title: String {
        switch account.identity {
        case .authorized: "已登录"
        case .loginRequired: "尚未登录"
        case .expired: "授权已失效，请重新登录"
        case .unknown: account.isLoading ? "正在读取登录状态…" : "登录状态未知"
        }
    }

    var body: some View {
        SettingRow(title: "UU 账号", error: note) {
            HStack(spacing: 10) {
                Text(title)
                    .foregroundStyle(account.identity == .expired ? Palette.failure : Palette.secondary)
                    .fixedSize(horizontal: false, vertical: true)
                Spacer(minLength: 0)
                if account.isLoading { ProgressView().controlSize(.small).accessibilityLabel("正在读取") }
                if !account.isSigningIn { actions }
            }
        }
        // 失败时登录面板已经移除，由一直存在的这一行播报原因。
        .onChange(of: account.login) {
            if case .failed(let message) = account.login {
                AccessibilityNotification.Announcement(message).post()
            }
        }
    }

    private var note: String? {
        if case .failed(let message) = account.login { return message }
        return account.failure
    }

    @ViewBuilder private var actions: some View {
        if account.identity == .authorized {
            Menu {
                Button("重新扫码登录…") { account.signIn(using: runtime) }
                Button("退出登录…", role: .destructive) { model.signOutUU(using: runtime) }
            } label: {
                Image(systemName: "ellipsis").frame(width: 28, height: 28)
            }
            .menuStyle(.borderlessButton)
            .menuIndicator(.hidden)
            .fixedSize()
            .accessibilityLabel("UU 账号的更多操作")
        } else {
            Button("扫码登录") { account.signIn(using: runtime) }
                .buttonStyle(.borderedProminent)
                .controlSize(.large)
                .disabled(account.isLoading)
        }
    }
}

private struct UULoginPanel: View {
    @Environment(AppModel.self) private var model
    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    let runtime: RuntimeConfig

    private var status: (title: String, detail: String) {
        switch model.uu.login {
        case .code: ("用 UU 远程 App 扫描", "在手机上打开 UU 远程，扫描二维码并确认登录。二维码过期后会自动换新。")
        case .scanned: ("已扫描，等待确认", "请在手机上确认登录这台 Mac。")
        case .confirmed: ("已确认，正在完成登录", "马上就好。")
        default: ("正在获取二维码", "需要连接 UU 服务。")
        }
    }

    var body: some View {
        HStack(spacing: 20) {
            ZStack {
                RoundedRectangle(cornerRadius: 8).fill(.white)
                switch model.uu.login {
                case .code(let code):
                    UUCodeImage(code: code).accessibilityLabel("UU 登录二维码")
                case .scanned, .confirmed:
                    Image(systemName: "checkmark.circle")
                        .font(.system(size: 52))
                        .foregroundStyle(Color(red: 0.03, green: 0.44, blue: 0.26))
                        .accessibilityHidden(true)
                default:
                    // 白底固定，深色模式下的系统进度指示会看不见。
                    if reduceMotion { Image(systemName: "hourglass").foregroundStyle(.black) }
                    else { ProgressView().controlSize(.small).environment(\.colorScheme, .light) }
                }
            }
            .frame(width: 188, height: 188)
            .overlay { RoundedRectangle(cornerRadius: 8).strokeBorder(Palette.stroke) }
            VStack(alignment: .leading, spacing: 10) {
                Text(status.title).font(.headline)
                Text(status.detail)
                    .foregroundStyle(Palette.secondary)
                    .fixedSize(horizontal: false, vertical: true)
                HStack(spacing: 10) {
                    Button("换一张", systemImage: "arrow.clockwise") { model.uu.signIn(using: runtime) }
                        .disabled(model.uu.login == .preparing || model.uu.login == .confirmed)
                    Button("取消") { model.uu.cancelSignIn() }
                }
                .controlSize(.large)
            }
            Spacer(minLength: 0)
        }
        .padding(16)
        .onChange(of: status.title) { _, title in
            AccessibilityNotification.Announcement(title).post()
        }
    }
}

/// 始终白底黑码并保留四个模块的静区，深色模式下也能扫描。
struct UUCodeImage: View {
    let code: UULoginCode

    var body: some View {
        Canvas { context, size in
            let quiet = 4
            let module = min(size.width, size.height) / CGFloat(code.width + quiet * 2)
            var path = Path()
            for (index, dark) in code.modules.enumerated() where dark {
                let column = CGFloat(index % code.width + quiet)
                let row = CGFloat(index / code.width + quiet)
                path.addRect(CGRect(x: column * module, y: row * module, width: module, height: module))
            }
            context.fill(path, with: .color(.black), style: FillStyle(antialiased: false))
        }
        .accessibilityElement()
    }
}

/// 已保存的设备可能暂时不在列表里，仍要显示它，不能自动换成别的设备。
private struct UUDeviceRows: View {
    @Environment(AppModel.self) private var model
    @Binding var destination: UUDestination
    let runtime: RuntimeConfig

    private var account: UUAccount { model.uu }
    private var missing: Bool {
        !destination.deviceID.isEmpty && !account.devices.contains { $0.id == destination.deviceID }
    }

    var body: some View {
        HStack {
            Text("选择 Linux 设备").font(.body.weight(.medium))
            Spacer()
            Button("刷新", systemImage: "arrow.clockwise") {
                Task { await account.load(using: runtime) }
            }
            .buttonStyle(.link)
            .disabled(account.isLoading)
        }
        .padding(.horizontal, 16)
        .frame(minHeight: 40)
        if missing {
            row(id: destination.deviceID, title: destination.label,
                detail: account.loadedAt == nil ? "已选择" : "不在当前账号的设备列表中", tint: Palette.warning)
        }
        ForEach(account.devices) { device in
            row(id: device.id, title: device.label, detail: device.online ? "在线" : "离线",
                tint: device.online ? Palette.positive : Palette.secondary) {
                destination.deviceID = device.id
                destination.deviceName = device.name ?? ""
            }
        }
        if account.devices.isEmpty && account.loadedAt != nil {
            FieldNote("这个账号下没有其他设备。请先在 Linux 设备上运行 uu-host 并用同一账号登录。")
                .padding(.horizontal, 16)
                .padding(.bottom, 12)
                .frame(maxWidth: .infinity, alignment: .leading)
        }
    }

    private func row(id: String, title: String, detail: String, tint: Color, select: @escaping () -> Void = {}) -> some View {
        let selected = id == destination.deviceID
        return Button(action: select) {
            HStack(spacing: 12) {
                Image(systemName: selected ? "checkmark.circle.fill" : "circle")
                    .foregroundStyle(selected ? Palette.accent : Palette.field)
                    .font(.title3)
                Text(title).lineLimit(1).truncationMode(.middle)
                Spacer(minLength: 8)
                Circle().fill(tint).frame(width: 8, height: 8).accessibilityHidden(true)
                Text(detail).foregroundStyle(Palette.secondary)
            }
            .padding(.horizontal, 16)
            .frame(minHeight: 40)
            .background(selected ? Palette.select : .clear)
            .contentShape(.rect)
        }
        .buttonStyle(.plain)
        .help("\(title) · ID 末四位 \(id.suffix(4))")
        .accessibilityLabel("\(title)，\(detail)")
        .accessibilityAddTraits(selected ? .isSelected : [])
    }
}
