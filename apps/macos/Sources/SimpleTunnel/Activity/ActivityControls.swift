import SwiftUI

extension AppModel {
    var canFindActivity: Bool {
        !showWizard && confirmation == nil && !showProbeOptions && !activity.showRawLog &&
            (page == .connections || page == .logs)
    }

    func findActivity() {
        guard canFindActivity else { return }
        searchRequest += 1
    }
}

struct ActivityTools: View {
    @Environment(AppModel.self) private var model
    @FocusState private var isSearching: Bool
    var placeholder: String
    @Binding var search: String
    var paused: Bool
    let togglePause: () -> Void

    var body: some View {
        HStack(spacing: 12) {
            HStack(spacing: 8) {
                // 「编辑」菜单在展开时才刷新可用状态。让窗口直接响应切页后的第一次 ⌘F。
                Button("查找", systemImage: "magnifyingglass", action: model.findActivity)
                    .buttonStyle(.plain)
                    .labelStyle(.iconOnly)
                    .foregroundStyle(Palette.secondary)
                    .keyboardShortcut("f")
                    .disabled(!model.canFindActivity)
                TextField(placeholder, text: $search)
                    .textFieldStyle(.plain)
                    .focused($isSearching)
                    .onChange(of: model.searchRequest) { isSearching = true }
                if !search.isEmpty {
                    Button("清除搜索", systemImage: "xmark.circle.fill") { search = "" }
                        .buttonStyle(.plain)
                        .labelStyle(.iconOnly)
                        .foregroundStyle(Palette.secondary)
                }
            }
            .padding(.horizontal, 10)
            .frame(minWidth: 122, idealWidth: 212, maxWidth: 224, minHeight: 30)
            .background(Palette.group, in: .rect(cornerRadius: 10))
            .overlay {
                RoundedRectangle(cornerRadius: 10)
                    .stroke(isSearching ? Palette.accent : Palette.field, lineWidth: isSearching ? 2 : 1)
                    .allowsHitTesting(false)
            }
            Button(action: togglePause) {
                Image(systemName: paused ? "play.fill" : "pause.fill")
                    .frame(width: 30, height: 30)
                    .background(Palette.group, in: Circle())
                    .overlay { Circle().stroke(Palette.field) }
            }
            .buttonStyle(.plain)
            .help(paused ? "恢复视图更新" : "暂停视图更新，不会停止本地服务")
            .accessibilityLabel(paused ? "恢复视图更新" : "暂停视图更新")
        }
    }
}

struct ActivityFooter: View {
    var pausedAt: Date?
    var available: Bool
    var detail: String

    var body: some View {
        HStack(spacing: 8) {
            if let pausedAt {
                Label("已暂停 · \(ActivityFormat.localTime(pausedAt))", systemImage: "pause.circle")
                    .foregroundStyle(Palette.warning)
            } else if available {
                Circle().fill(Palette.positive).frame(width: 9, height: 9)
                Text("实时更新")
            } else {
                Label("暂无实时数据", systemImage: "minus.circle")
                    .foregroundStyle(Palette.secondary)
            }
            Spacer(minLength: 4)
            Text(detail)
                .foregroundStyle(Palette.secondary)
                .lineLimit(1)
                .truncationMode(.middle)
                .help(detail)
        }
        .font(.callout)
        .padding(.top, 10)
        .overlay(alignment: .top) { Divider() }
    }
}

extension View {
    func activityTable() -> some View {
        self
            .environment(\.defaultMinListRowHeight, 32)
            .background(Palette.group)
            .clipShape(.rect(cornerRadius: 10))
            .overlay { RoundedRectangle(cornerRadius: 10).stroke(Palette.stroke).allowsHitTesting(false) }
    }
}
