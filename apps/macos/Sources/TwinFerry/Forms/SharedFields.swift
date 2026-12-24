import SwiftUI

/// 错误首次出现或窄窗令字段重新排版后定位，不在每次输入时抢焦点。
struct FormScroll<Content: View>: View {
    let field: String?
    @ViewBuilder var content: Content

    var body: some View {
        ScrollViewReader { reader in
            ScrollView {
                content
                    .onGeometryChange(for: CGSize.self) { $0.size } action: { _ in
                        if let field { reader.scrollTo(field, anchor: .center) }
                    }
            }
            .scrollBounceBehavior(.basedOnSize)
            .task(id: field) {
                guard let field else { return }
                await Task.yield()
                if !Task.isCancelled { reader.scrollTo(field, anchor: .center) }
            }
        }
    }
}

struct FormCaption: View {
    let title: String

    init(_ title: String) {
        self.title = title
    }

    var body: some View {
        Text(title)
            .font(.title3.weight(.semibold))
            .accessibilityAddTraits(.isHeader)
    }
}

struct FieldNote: View {
    let message: String
    var warning = false

    init(_ message: String, warning: Bool = false) {
        self.message = message
        self.warning = warning
    }

    var body: some View {
        HStack(alignment: .firstTextBaseline, spacing: 8) {
            Image(systemName: warning ? "exclamationmark.triangle" : "info.circle")
                .foregroundStyle(warning ? Palette.warning : Palette.accent)
                .accessibilityHidden(true)
            Text(message)
                .font(.callout)
                .foregroundStyle(Palette.secondary)
                .fixedSize(horizontal: false, vertical: true)
        }
    }
}

struct PendingEditNote: View {
    @Environment(AppModel.self) private var model

    var body: some View {
        if model.pendingReplacesDraft && !model.busy && model.recovery == nil {
            FieldNote("上次变更尚未确认，请等待本地服务状态更新后再编辑。")
        }
    }
}

struct SettingRow<Content: View>: View {
    let title: String
    var icon: String?
    var verified = false
    var error: String?
    @ViewBuilder var content: Content
    @State private var stacked = false
    @ScaledMetric private var labelWidth: CGFloat = 156

    var body: some View {
        let layout = stacked
            ? AnyLayout(VStackLayout(alignment: .leading, spacing: 6))
            : AnyLayout(HStackLayout(spacing: 12))
        layout {
            HStack(spacing: 10) {
                if verified {
                    Image(systemName: "checkmark.circle")
                        .font(.title3)
                        .foregroundStyle(Palette.positive)
                        .frame(width: 20)
                        .accessibilityLabel("已通过")
                } else if let icon {
                    Image(systemName: icon)
                        .font(.title3)
                        .foregroundStyle(Palette.accent)
                        .frame(width: 20)
                        .accessibilityHidden(true)
                }
                Text(title)
                    .font(.body.weight(.medium))
                    .fixedSize(horizontal: false, vertical: true)
            }
            .frame(width: stacked ? nil : labelWidth, alignment: .leading)
            VStack(alignment: .leading, spacing: 4) {
                content
                if let error {
                    Label(error, systemImage: "exclamationmark.circle")
                        .foregroundStyle(Palette.failure)
                        .font(.callout)
                        .fixedSize(horizontal: false, vertical: true)
                }
            }
            .frame(maxWidth: .infinity, alignment: .leading)
        }
        .padding(.horizontal, 16)
        .padding(.vertical, 8)
        .frame(minHeight: 48)
        .onGeometryChange(for: CGFloat.self) { $0.size.width } action: { width in
            stacked = width < labelWidth + 32 + 12 + 320
        }
    }
}

// SwiftUI 的 TextField 会合并规范等价的字符串，使直接粘贴的不同 UTF-8 字节无法到达绑定。
// 网址和正文交给原生单行编辑器，保留输入法标记文本与 AppKit 的正常提交、撤销和键盘导航。
private struct LiteralTextField: NSViewRepresentable {
    @Binding var text: String
    let placeholder: String

    final class Coordinator: NSObject, NSTextFieldDelegate {
        var text: Binding<String>
        init(_ text: Binding<String>) { self.text = text }

        func controlTextDidChange(_ notification: Notification) {
            guard let field = notification.object as? NSTextField else { return }
            text.wrappedValue = field.stringValue
        }
    }

    func makeCoordinator() -> Coordinator { Coordinator($text) }

    func makeNSView(context: Context) -> NSTextField {
        let field = NSTextField(string: text)
        field.delegate = context.coordinator
        field.bezelStyle = .roundedBezel
        field.controlSize = .large
        field.usesSingleLineMode = true
        field.cell?.isScrollable = true
        field.setContentCompressionResistancePriority(.defaultLow, for: .horizontal)
        return field
    }

    func updateNSView(_ field: NSTextField, context: Context) {
        context.coordinator.text = $text
        field.placeholderString = placeholder
        field.isEnabled = context.environment.isEnabled
        if field.currentEditor() == nil && !field.stringValue.utf8.elementsEqual(text.utf8) {
            field.stringValue = text
        }
    }
}

struct TextSetting: View {
    let title: String
    let field: String
    @Binding var value: String
    let placeholder: String
    let literalUTF8: Bool
    let errors: [String: String]
    let icon: String?
    let unit: String?
    let inputWidth: CGFloat?
    @State private var edited = false
    @FocusState private var focused: Bool
    @Environment(AppModel.self) private var model

    init(_ title: String, field: String, value: Binding<String>, placeholder: String = "", literalUTF8: Bool = false,
         errors: [String: String], icon: String? = nil, unit: String? = nil, inputWidth: CGFloat? = nil) {
        self.title = title
        self.field = field
        _value = value
        self.placeholder = placeholder
        self.literalUTF8 = literalUTF8
        self.errors = errors
        self.icon = icon
        self.unit = unit
        self.inputWidth = inputWidth
    }

    @ViewBuilder private var editor: some View {
        if literalUTF8 { LiteralTextField(text: $value, placeholder: placeholder) }
        else { TextField(title, text: $value, prompt: Text(placeholder)) }
    }

    var body: some View {
        let error = value.isEmpty && !edited ? nil : errors[field]
        SettingRow(title: title, icon: icon, error: error) {
            HStack(spacing: 8) {
                if inputWidth != nil { Spacer(minLength: 0) }
                editor
                    .labelsHidden()
                    .textFieldStyle(.roundedBorder)
                    .controlSize(.large)
                    .multilineTextAlignment(unit == nil ? .leading : .trailing)
                    .monospacedDigit()
                    .frame(maxWidth: inputWidth ?? .infinity, minHeight: 28)
                    .focused($focused)
                    .overlay {
                        if !focused || error != nil {
                            RoundedRectangle(cornerRadius: 6)
                                .strokeBorder(error == nil ? Palette.field : Palette.failure,
                                              lineWidth: error == nil ? 0.75 : 1.5)
                                .allowsHitTesting(false)
                        }
                    }
                    .accessibilityIdentifier(field)
                    .accessibilityLabel(title)
                    .accessibilityHint(error ?? "")
                    .onAppear {
                        if field == "name" && value.isEmpty && model.formErrors.isEmpty { focused = true }
                    }
                    .onChange(of: focused) { if !focused { edited = true } }
                    .onChange(of: model.formErrors[field], initial: true) {
                        if model.formErrors[field] != nil { focused = true }
                    }
                    .onSubmit { edited = true }
                if let unit {
                    Text(unit).fixedSize()
                }
            }
        }
        .id(field)
    }
}

struct EntryModeFields: View {
    @Binding var proxy: ProxyConfig
    let errors: [String: String]

    // 移除文本框的同一轮更新中 SwiftUI 仍可能读取或提交旧绑定，不能强解包或恢复已关闭的固定模式。
    private var target: Binding<String> {
        Binding(get: { proxy.fixedTarget ?? "" }, set: { value in
            if proxy.isFixed { proxy.fixedTarget = value }
        })
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            GroupCard {
                SettingRow(title: "入口模式", icon: "arrow.left.arrow.right") {
                    Picker("入口模式", selection: Binding(
                        get: { proxy.isFixed },
                        set: { fixed in
                            if proxy.isFixed != fixed { proxy.fixedTarget = fixed ? "" : nil }
                        }
                    )) {
                        Text("SOCKS5 / HTTP 代理").tag(false)
                        Text("固定 TCP 映射").tag(true)
                    }
                    .labelsHidden()
                    .pickerStyle(.segmented)
                    .controlSize(.large)
                }
                if proxy.isFixed {
                    Divider().padding(.horizontal, 12)
                    TextSetting("固定目标", field: "fixedTarget", value: target,
                                placeholder: "127.0.0.1:8080", errors: errors, icon: "scope")
                }
            }
            if proxy.isFixed {
                FieldNote("所有线路都由出口连接此目标。127.0.0.1 指出口本机。检查只建立 TCP 连接，不发送业务数据。")
            }
        }
    }
}

struct ProxyFields: View {
    @Binding var proxy: ProxyConfig
    let errors: [String: String]

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            GroupCard {
                TextSetting("监听地址", field: "listenHost", value: $proxy.listenHost, errors: errors,
                            icon: "display")
                Divider().padding(.horizontal, 12)
                TextSetting("监听端口", field: "listenPort", value: $proxy.listenPort, errors: errors,
                            icon: "server.rack", inputWidth: 200)
            }
            if proxy.isLoopback || proxy.errors["listenHost"] != nil {
                FieldNote("本地入口无需认证，建议仅监听本机地址。")
            } else {
                FieldNote("本地入口无认证，可能被其他设备使用。", warning: true)
            }
            if Int(proxy.listenPort) == 0 {
                FieldNote("端口将在启动时自动分配，重启后请更新\(proxy.addressLabel)。")
            }
        }
    }
}

struct FormFooter<Leading: View>: View {
    let saveTitle: String
    let canSave: Bool
    let action: () -> Void
    @ViewBuilder var leading: Leading

    var body: some View {
        VStack(spacing: 0) {
            Divider()
            HStack(spacing: 12) {
                leading
                Button(action: action) {
                    Text(saveTitle).frame(minWidth: 78)
                }
                .buttonStyle(.borderedProminent)
                .disabled(!canSave)
            }
            .controlSize(.large)
            .padding(.top, 14)
        }
    }
}
