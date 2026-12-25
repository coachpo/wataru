import AppKit
import Network
import SwiftUI

struct CenterIcon: View {
    let pid: Int?
    let path: String?
    let bundle: String?

    // 历史记录不能仅按 PID 查图标。应用已退或身份不再匹配时只画占位图。
    private var verifiedIcon: NSImage? {
        guard let pid, let number = pid_t(exactly: pid), number > 0, let path,
              let app = NSRunningApplication(processIdentifier: number),
              app.executableURL?.path == path, app.bundleIdentifier == bundle else { return nil }
        return app.icon
    }

    var body: some View {
        Group {
            if let icon = verifiedIcon {
                Image(nsImage: icon).resizable().scaledToFit()
            } else {
                Image(systemName: "app.dashed").foregroundStyle(Palette.secondary)
            }
        }
        .frame(width: 20, height: 20)
        .accessibilityHidden(true)
    }
}

struct CenterCell: View {
    let title: String
    let subtitle: String

    var body: some View {
        VStack(alignment: .leading, spacing: 2) {
            Text(title)
            Text(subtitle).font(.callout).foregroundStyle(Palette.secondary)
        }
        .lineLimit(1)
        .truncationMode(.middle)
        .frame(minHeight: 40)
        .help("\(title)\n\(subtitle)")
        .accessibilityElement(children: .combine)
    }
}

struct CenterTrafficCell: View {
    let rate: Double?
    let bytes: Int

    var body: some View {
        VStack(alignment: .trailing, spacing: 2) {
            Text(ActivityFormat.rate(rate)).fontWeight(.medium)
            Text(ActivityFormat.bytes(bytes)).font(.callout).foregroundStyle(Palette.secondary)
        }
        .monospacedDigit()
        .lineLimit(1)
        .minimumScaleFactor(0.75)
        .frame(maxWidth: .infinity, alignment: .trailing)
        .accessibilityElement(children: .combine)
        .help("速率 \(ActivityFormat.rate(rate)) · 累计 \(ActivityFormat.bytes(bytes))")
    }
}

private struct CenterDetail<Actions: View, Fields: View>: View {
    let title: String
    @ViewBuilder let actions: () -> Actions
    @ViewBuilder let fields: () -> Fields

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            HStack {
                Text(title).font(.headline).lineLimit(1).truncationMode(.middle).help(title)
                Spacer(minLength: 4)
                actions().fixedSize()
            }
            ScrollView {
                VStack(alignment: .leading, spacing: 6, content: fields)
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .foregroundStyle(Palette.secondary)
                    .monospacedDigit()
                    .textSelection(.enabled)
            }
        }
        .padding(.top, 8)
    }
}

private struct CenterOrigin: View {
    let process: String?
    let bundle: String?
    let signingID: String?
    let pid: Int?
    let path: String?

    var body: some View {
        Text("进程：\(process ?? "未知")　PID：\(pid.map(String.init) ?? "未知")")
        Text("进程路径：\(path ?? "未知")")
        Text("Bundle ID：\(bundle ?? "未知")")
        if let signingID { Text("签名标识：\(signingID)") }
    }
}

struct CenterApplicationDetails<Actions: View>: View {
    let app: CenterApp
    @ViewBuilder let actions: () -> Actions

    var body: some View {
        CenterDetail(title: app.name, actions: actions) {
            CenterOrigin(process: app.process, bundle: app.bundle, signingID: app.signingID, pid: app.pid, path: app.path)
            Text("活动 \(app.activeCount) 条 · 累计 \(app.count) 条")
            if !app.routes.isEmpty { Text("当前使用：\(app.routes.sorted().joined(separator: "、"))") }
            Text("下载 \(ActivityFormat.bytes(app.downBytes))　上传 \(ActivityFormat.bytes(app.upBytes))")
            if app.id == "unknown" {
                Text("无法识别来源的连接合并统计，不代表同一个应用。")
            }
        }
    }
}

struct CenterConnectionDetails<Actions: View>: View {
    let row: CenterRow
    let collection: EntryCollection
    @ViewBuilder let actions: () -> Actions

    private var source: String {
        if let source = row.origin { return source }
        guard let id = row.sourceID else { return "未知" }
        if id == "recommended" { return "内置推荐" }
        if let subscription = collection.subscriptions.sources.first(where: { $0.id == id }) {
            return "订阅（当前名称）· " + subscription.draft.name
        }
        return "未知订阅"
    }

    private var ownerStatus: String {
        if row.originStatus == "forwarder" { return "中间转发进程，来源未知" }
        if row.originStatus == "socket" { return "本机套接字匹配" }
        if row.signingID != nil { return "系统签名标识" }
        return row.appID == "unknown" ? "未知" : "已识别"
    }

    private var domain: String {
        guard !row.host.isEmpty, IPv4Address(row.host) == nil, IPv6Address(row.host) == nil else { return "未知" }
        return row.host
    }

    var body: some View {
        CenterDetail(title: row.target, actions: actions) {
            Text("\(row.isActive ? "活动中" : "已结束") · \(row.method) · \(row.accessLabel)")
            Text("入口：\(row.entryName ?? "未知")　实际路径：\(row.pathSummary)")
            if row.action == "proxy" {
                Text("出口：\(row.endpoint ?? "未知")　传输：\(row.carrier ?? "未知")")
                if let path = row.uuPath { Text("UU 路径：\(path)") }
            }
            Text("命中：\(row.hitSummary)　优先级：\(row.priority.map(String.init) ?? "未知")")
            Text("规则来源：\(source)")
            if let reason = row.reason, reason != row.hitSummary { Text("原因：\(reason)") }
            if let group = row.group ?? row.groupID { Text("策略组：\(group)") }
            Text("建链：\(row.openMs.map { "\($0) ms" } ?? "未知")　持续：\(ActivityFormat.duration(row.duration))")
            if let stage = row.stage { Text("失败阶段：\(stage)") }
            if row.method == "IP" {
                Text("此行是完整的 IP 会话，隧道对端不代表单个网站或应用。")
            } else {
                Text("域名：\(domain)　端口：\(row.port > 0 ? String(row.port) : "未知")")
                Text("实际 IP：\(row.realIP ?? "未知")　解析：\(row.dns ?? "未知")")
                if row.isFakeIP { Text("Fake-IP：\(row.ip ?? "未知")") }
            }
            Text("来源应用：\(row.appName)　识别：\(ownerStatus)")
            CenterOrigin(process: row.process, bundle: row.bundle, signingID: row.signingID, pid: row.pid, path: row.path)
            if let parent = row.parentBundle { Text("所属应用：\(parent)") }
            Text("来源地址：\(row.sourceIP ?? "未知")　来源端口：\(row.sourcePort.map(String.init) ?? "未知")")
            Text("开始 \(ActivityFormat.localTime(row.openedAt))　最后采样 \(ActivityFormat.localTime(row.sampledAt))")
            if !row.isActive {
                Text("结束：\(row.endedAt.map(ActivityFormat.localTime) ?? "未知")　原因：\(row.endReason ?? "未知")")
            }
            Text("下载速度 \(ActivityFormat.rate(row.download))　上传速度 \(ActivityFormat.rate(row.upload))")
            Text("下载 \(ActivityFormat.bytes(row.downBytes))　上传 \(ActivityFormat.bytes(row.upBytes))")
        }
    }
}
