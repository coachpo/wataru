import SwiftUI

struct ProbeStatusIcon: View {
    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    let status: ProbeStepStatus

    var body: some View {
        switch status {
        case .pending: Image(systemName: "minus.circle").foregroundStyle(Palette.secondary)
        case .checking:
            if reduceMotion {
                Image(systemName: "clock").foregroundStyle(Palette.accent)
            } else {
                ProgressView().controlSize(.small)
            }
        case .passed: Image(systemName: "checkmark.circle").foregroundStyle(Palette.positive)
        case .failed: Image(systemName: "xmark.circle").foregroundStyle(Palette.failure)
        case .cancelled: Image(systemName: "stop.circle").foregroundStyle(Palette.secondary)
        case .unknown: Image(systemName: "questionmark.circle").foregroundStyle(Palette.secondary)
        }
    }
}

struct ProbeStepRow: View {
    @Environment(AppModel.self) private var model

    let stage: ProbeStage
    let compact: Bool
    let status: ProbeStepStatus
    let result: ProbeProgress?
    let item: ProbeRequest.Item?
    @Binding var expanded: ProbeStage?
    let repair: (ProbeRepair) -> Void

    private var isOpen: Bool { expanded == stage }
    private var isLast: Bool { stage == (model.serviceConfig.proxy.isFixed ? .target : .response) }

    var body: some View {
        VStack(spacing: 0) {
            Button {
                expanded = isOpen ? nil : stage
            } label: {
                HStack(spacing: 14) {
                    marker.frame(width: 28)
                    Text(stage.title).font(.headline)
                    Spacer(minLength: 4)
                    Text(description)
                        .lineLimit(2)
                        .truncationMode(.middle)
                        .foregroundStyle(status == .failed ? Palette.failure : Palette.secondary)
                        .multilineTextAlignment(.trailing)
                    Image(systemName: isOpen ? "chevron.down" : "chevron.right")
                        .font(.caption.weight(.medium))
                        .foregroundStyle(Palette.secondary)
                }
                .padding(.horizontal, 6)
                .frame(minHeight: compact ? 38 : 52)
                .contentShape(Rectangle())
            }
            .buttonStyle(.plain)
            .accessibilityValue(isOpen ? "已展开" : "已收起")
            .accessibilityHint("显示或隐藏检查详情")
            if isOpen { detail }
            Divider().padding(.leading, isLast ? 0 : 48)
        }
    }

    private var description: String {
        switch status {
        case .pending: return "未执行"
        case .checking: return "检查中"
        case .cancelled: return "已取消"
        case .unknown: return "状态未知"
        case .failed: return result?.finding(for: model.serviceConfig.remoteRoute)?.title ?? "失败"
        case .passed:
            switch stage {
            case .local: return model.entryAddress ?? "已监听"
            case .uu: return "会话可用"
            case .transport: return "出口证书与名称验证通过"
            case .response: return result?.httpStatus.map { "HTTP \($0)" } ?? "通过"
            default: return "通过"
            }
        }
    }

    private var marker: some View {
        ZStack {
            VStack(spacing: 0) {
                Rectangle().fill(stage == .local ? .clear : lineColor)
                Rectangle().fill(isLast ? .clear : lineColor)
            }
            .frame(width: 2)
            ProbeStatusIcon(status: status)
                .font(.system(size: 21, weight: .medium))
                .padding(.vertical, 1)
                .background(Palette.canvas)
        }
        .accessibilityHidden(true)
    }

    private var lineColor: Color {
        status == .passed ? Palette.positive.opacity(0.35) : Palette.stroke
    }

    private var detail: some View {
        VStack(alignment: .leading, spacing: 6) {
            if let item {
                Text("\(item.protocol.title) · \(stage.rawValue)")
                    .font(.system(.body, design: .monospaced))
            }
            switch stage {
            case .local:
                Text("通过本机实际监听地址发起检查，不使用直连例外。")
            case .direct:
                Text("默认出口为本机直连，由这台 Mac 解析并连接目标，不经过远端出口。")
            case .uu:
                if let uu = model.serviceConfig.remoteRoute?.uu {
                    Text("UU 设备：\(uu.label)")
                    Text("出口端点：\(uu.address)（在该设备上访问）")
                }
            case .transport:
                if let route = model.serviceConfig.remoteRoute {
                    switch route.transport {
                    case .tcp: Text("拨号地址：\(route.address)")
                    case .cloudflare: Text("Tunnel 主机名：\(route.address)")
                    case .uu: EmptyView()
                    }
                }
                if let endpoint = model.serviceConfig.selectedEndpoint {
                    Text("出口证书名称：\(endpoint.serverName)")
                }
            case .authentication:
                Text("出口身份验证通过后才发送客户端凭据。")
            case .target:
                let target = model.serviceConfig.proxy.fixedTarget ?? item?.url ?? model.serviceConfig.probes.connect.url
                if !target.isEmpty { Text("目标：\(target)") }
            case .response:
                if let item, let expected = item.expectedStatus {
                    Text("预期 HTTP 状态码：\(expected)")
                    if item.expectedText != nil { Text("同时验证正文片段。") }
                }
                if let httpStatus = result?.httpStatus { Text("实际 HTTP 状态码：\(httpStatus)") }
            }
            if let result, result.stage == stage {
                if let code = result.code { Text("错误码：\(code)") }
                if let byte = result.resultByte { Text("结果码：\(String(format: "0x%02X", byte))") }
                if let action = result.finding(for: model.serviceConfig.remoteRoute)?.repair {
                    Button(action.title) { repair(action) }.disabled(model.busy || model.probe.isRunning)
                }
            }
        }
        .textSelection(.enabled)
        .foregroundStyle(Palette.secondary)
        .frame(maxWidth: .infinity, alignment: .leading)
        .padding(.leading, 48)
        .padding(.bottom, 12)
    }
}
