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

struct TextSetting: View {
    let title: String
    let field: String
    @Binding var value: String
    let placeholder: String
    let errors: [String: String]
    let icon: String?
    let unit: String?
    let inputWidth: CGFloat?
    @State private var edited = false
    @FocusState private var focused: Bool
    @Environment(AppModel.self) private var model

    init(_ title: String, field: String, value: Binding<String>, placeholder: String = "",
         errors: [String: String], icon: String? = nil, unit: String? = nil, inputWidth: CGFloat? = nil) {
        self.title = title
        self.field = field
        _value = value
        self.placeholder = placeholder
        self.errors = errors
        self.icon = icon
        self.unit = unit
        self.inputWidth = inputWidth
    }

    var body: some View {
        let error = value.isEmpty && !edited ? nil : errors[field]
        SettingRow(title: title, icon: icon, error: error) {
            HStack(spacing: 8) {
                if inputWidth != nil { Spacer(minLength: 0) }
                TextField(title, text: $value, prompt: Text(placeholder))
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

struct ProxyFields: View {
    @Binding var proxy: ProxyConfig
    let errors: [String: String]

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            GroupCard {
                TextSetting("监听地址", field: "listenHost", value: $proxy.listenHost, errors: errors,
                            icon: "display", inputWidth: 200)
                Divider().padding(.horizontal, 12)
                TextSetting("监听端口", field: "listenPort", value: $proxy.listenPort, errors: errors,
                            icon: "server.rack", inputWidth: 200)
            }
            if proxy.isLoopback || proxy.errors["listenHost"] != nil {
                FieldNote("本地代理无需认证，建议仅监听本机地址。")
            } else {
                FieldNote("代理无认证，可能被其他设备使用。", warning: true)
            }
            if Int(proxy.listenPort) == 0 {
                FieldNote("端口将在启动时自动分配，重启后请更新应用的代理地址。")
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
