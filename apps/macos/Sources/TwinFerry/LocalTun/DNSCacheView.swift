import SwiftUI

struct LocalTunDNSCacheView: View {
    let cache: LocalTunDNSCache
    @State private var confirming = false

    var body: some View {
        VStack(alignment: .leading, spacing: 10) {
            HStack {
                FormCaption("Fake-IP 缓存")
                Spacer()
                if cache.busy { ProgressView().controlSize(.small) }
                Button("刷新缓存", systemImage: "arrow.clockwise") { cache.refresh() }
                    .disabled(!cache.attached || cache.busy)
                Button("清理缓存…") { confirming = true }
                    .disabled(!cache.attached || cache.busy)
                    .confirmationDialog("清理本轮 DNS 缓存？", isPresented: $confirming, titleVisibility: .visible) {
                        Button("清理缓存", role: .destructive) { cache.clear() }
                        Button("取消", role: .cancel) {}
                    } message: {
                        Text("已建立的连接不会断开。使用旧 Fake-IP 的新连接需要重新解析域名。系统和应用自身的缓存不会改变。")
                    }
            }
            if let issue = cache.issue {
                FieldNote(issue, warning: true)
            } else if let page = cache.page {
                if page.cleared { Text("本轮 DNS 缓存已清理。").foregroundStyle(Palette.positive) }
                if !page.entries.isEmpty {
                    GroupCard {
                        ForEach(Array(page.entries.enumerated()), id: \.offset) { i, entry in
                            if i > 0 { Divider() }
                            HStack {
                                Text(entry.host).lineLimit(1).truncationMode(.middle).help(entry.host)
                                Spacer()
                                Text(entry.ip).font(.body.monospaced())
                                Text("\(entry.ttl) 秒").monospacedDigit().frame(minWidth: 62, alignment: .trailing)
                            }
                            .padding(10)
                        }
                    }
                }
                HStack {
                    Text("刷新时有效 \(page.total) 条 · 剩余秒数按刷新时计算").foregroundStyle(Palette.secondary)
                    Spacer()
                    if page.offset > 0 {
                        Button("上一页") { cache.refresh(offset: max(0, page.offset - LocalTunDNSCache.pageSize)) }
                    }
                    if page.offset + page.entries.count < page.total {
                        Button("下一页") { cache.refresh(offset: page.offset + page.entries.count) }
                    }
                }
                .disabled(cache.busy)
            } else if !cache.busy {
                FieldNote(cache.attached ? "点「刷新缓存」查看本轮的域名与地址映射。" : "本地 TUN 运行期间可查看和清理本轮缓存。")
            }
        }
        .onDisappear { cache.hide() }
    }
}
