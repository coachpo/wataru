import AppKit
import SwiftUI

private struct FileSetting: View {
    let title: String
    let field: String
    let icon: String
    @Binding var path: String
    var optionalCA = false
    let errors: [String: String]
    let onReselect: () -> Void
    @FocusState private var choosing: Bool
    @Environment(AppModel.self) private var model

    private var display: String {
        if path.isEmpty { return optionalCA ? "默认信任" : "未选择" }
        return URL(filePath: path).lastPathComponent
    }

    var body: some View {
        let error = errors[field]
        SettingRow(title: title, icon: icon, error: error) {
            HStack(spacing: 10) {
                Text(display)
                    .font(.system(.body, design: path.isEmpty ? .default : .monospaced))
                    .foregroundStyle(path.isEmpty ? Palette.secondary : Palette.text)
                    .lineLimit(1)
                    .truncationMode(.middle)
                    .help(display)
                Spacer(minLength: 0)
                if optionalCA && !path.isEmpty {
                    Button("使用默认信任") { path = "" }
                        .buttonStyle(.link)
                        .fixedSize()
                }
                Button(error != nil && !path.isEmpty ? "重新选择…" : "选择…", action: select)
                    .controlSize(.large)
                    .fixedSize()
                    .focused($choosing)
                    .accessibilityIdentifier(field)
                    .accessibilityLabel("选择\(title)")
                    .accessibilityHint(error ?? "")
                    .onChange(of: model.formErrors[field], initial: true) {
                        if model.formErrors[field] != nil { choosing = true }
                    }
            }
        }
        .id(field)
    }

    private func select() {
        let panel = NSOpenPanel()
        panel.title = "选择\(title)"
        panel.canChooseDirectories = false
        panel.canChooseFiles = true
        panel.allowsMultipleSelection = false
        panel.canCreateDirectories = false
        panel.showsHiddenFiles = true
        if !path.isEmpty {
            panel.directoryURL = URL(filePath: path).deletingLastPathComponent()
        }
        guard let window = NSApp.keyWindow else { return }
        panel.beginSheetModal(for: window) { response in
            choosing = true
            guard response == .OK, let url = panel.url else { return }
            if url.path == path {
                onReselect()
            } else {
                path = url.path
            }
        }
    }
}

struct ComponentCheck: View {
    let check: FileCheck
    let errors: [String: String]
    let retry: () -> Void

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            GroupCard {
                SettingRow(title: "内置组件", icon: "shippingbox",
                           verified: check.version != nil && message == nil, error: message) {
                    HStack {
                        Spacer()
                        if check.checking {
                            ProgressView().controlSize(.small)
                        } else {
                            if check.version != nil && message == nil { Text("可用").foregroundStyle(Palette.positive) }
                            Button("重新检查", action: retry)
                        }
                    }
                }
            }
        }
    }

    private var message: String? { errors["nodePath"] ?? errors["projectPath"] }
}

struct EndpointFields: View {
    @Binding var endpoint: Endpoint
    let errors: [String: String]
    var showTitles = false
    let onReselect: () -> Void

    var body: some View {
        VStack(alignment: .leading, spacing: showTitles ? 20 : 16) {
            VStack(alignment: .leading, spacing: 8) {
                if showTitles { FormCaption("基本信息") }
                GroupCard {
                    TextSetting("出口名称", field: "name", value: $endpoint.name,
                                placeholder: "输入出口名称", errors: errors)
                    Divider().padding(.horizontal, 12)
                    TextSetting("证书名称", field: "serverName", value: $endpoint.serverName,
                                placeholder: "DNS 名称或 IP 地址", errors: errors)
                }
                Text("填写出口证书中的 DNS 名称或 IP 地址。")
                    .font(.callout)
                    .foregroundStyle(Palette.secondary)
                    .padding(.leading, 8)
            }
            VStack(alignment: .leading, spacing: 8) {
                if showTitles { FormCaption("信任与认证") }
                GroupCard {
                    FileSetting(title: "信任证书", field: "caFile", icon: "checkmark.seal",
                                path: $endpoint.caFile, optionalCA: true, errors: errors,
                                onReselect: onReselect)
                    Divider().padding(.horizontal, 12)
                    FileSetting(title: "客户端凭据", field: "tokenFile", icon: "key",
                                path: $endpoint.tokenFile, errors: errors, onReselect: onReselect)
                }
            }
        }
    }
}
