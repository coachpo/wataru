import AppKit
import SwiftUI

private struct FileSetting: View {
    let title: String
    let field: String
    let icon: String
    @Binding var path: String
    var folder = false
    var optionalCA = false
    var version: String?
    var verified = false
    let errors: [String: String]
    let onReselect: () -> Void
    @FocusState private var choosing: Bool
    @Environment(AppModel.self) private var model

    private var display: String {
        if let version { return version }
        if path.isEmpty { return optionalCA ? "Node 默认信任" : "未选择" }
        if field == "tokenFile" || field == "caFile" { return URL(filePath: path).lastPathComponent }
        return (path as NSString).abbreviatingWithTildeInPath
    }

    var body: some View {
        let error = errors[field]
        SettingRow(title: title, icon: icon, verified: verified && error == nil, error: error) {
            HStack(spacing: 10) {
                Text(display)
                    .font(.system(.body, design: path.isEmpty ? .default : .monospaced))
                    .foregroundStyle(path.isEmpty ? Palette.secondary : Palette.text)
                    .lineLimit(1)
                    .truncationMode(.middle)
                    .help(field == "nodePath" || field == "projectPath" ? path : display)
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
        panel.canChooseDirectories = folder
        panel.canChooseFiles = !folder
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

struct RuntimeFields: View {
    @Binding var runtime: RuntimeConfig
    let version: String?
    let checking: Bool
    let errors: [String: String]
    let onReselect: () -> Void

    var body: some View {
        GroupCard {
            FileSetting(title: "Node.js", field: "nodePath", icon: "terminal",
                        path: $runtime.nodePath, version: version, verified: version != nil,
                        errors: errors, onReselect: onReselect)
            Divider().padding(.horizontal, 12)
            FileSetting(title: "项目目录", field: "projectPath", icon: "folder",
                        path: $runtime.projectPath, folder: true, verified: version != nil,
                        errors: errors, onReselect: onReselect)
        }
        .overlay(alignment: .bottom) {
            if checking { ProgressView().progressViewStyle(.linear).accessibilityLabel("正在检查运行环境") }
        }
    }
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
