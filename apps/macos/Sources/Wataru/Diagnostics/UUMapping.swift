import Foundation

extension UUStatus {
    /// 目标状态与累计统计分别采样，只采用与本次会话最新结果一致的失败分类。
    var mappingHeadline: String? {
        guard session == .connected, let targetState else { return nil }
        switch targetState {
        case .accepted: return "最近一次已开通"
        case .unknown: return "尚未确认"
        case .refused: return "被控设备拒绝连接出口"
        case .busy, .timeout:
            if targetFailure == .waitingTimeout { return "映射请求入队前超时" }
            if targetState == .busy { return "连接数已满" }
            switch targetFailure {
            case .ackTimeout: return "请求已入队，未按时取得匹配应答"
            case .remoteTimeout: return "被控端报告连接出口超时"
            default: return "未能按时确认"
            }
        case .failed:
            switch targetFailure {
            case .malformed: return "映射应答格式无效"
            case .unexpectedReply: return "映射应答与建连步骤不符"
            case .remoteRejected: return "被控端未接受映射"
            case .cancelled: return "映射已取消"
            default: return "未能开通"
            }
        }
    }

    var mappingAdvice: String? {
        guard session == .connected else { return nil }
        switch (targetState, targetFailure) {
        case (.timeout, .waitingTimeout), (.busy, .waitingTimeout):
            return "请减少并发连接，再检查线路。此超时不能用来判断远端端口是否开放。"
        case (.timeout, .ackTimeout):
            return "请核对被控端是否支持端口映射。查看通道写入与未关联应答计数，不能仅凭超时认定出口拒绝连接。"
        case (.timeout, .remoteTimeout), (.failed, .remoteRejected), (.refused, _):
            return "请核对被控设备上实际可达的隧道服务地址和端口，不要填本机映射端口。"
        case (.failed, .malformed), (.failed, .unexpectedReply):
            return "请核对两端版本。若已有官方端口映射，可改用「通用 TCP」并填写映射地址和端口。"
        default:
            return nil
        }
    }

    private func counters(_ fields: [(String, Int?)]) -> String {
        fields.compactMap { name, value in value.map { "\(name) \($0)" } }.joined(separator: " · ")
    }

    /// 同一份安全摘要用于诊断页和复制报告。通道计数与组件累计量不能相减推断单次失败原因。
    var mappingLines: [String] {
        var lines: [String] = []
        if let channels {
            if let stage = channels.stage { lines.append("最近协商阶段：\(stage.title)") }
            let flags: [(String, Bool?)] = [
                ("控制通道确认", channels.controlAck), ("映射通道确认", channels.fileAck),
                ("收到控制消息", channels.controlReceived), ("收到工具状态", channels.toolStatus),
            ]
            let readiness = flags.compactMap { name, flag in flag.map { "\(name)：\($0 ? "是" : "否")" } }
            if !readiness.isEmpty { lines.append(readiness.joined(separator: " · ")) }
            let events = counters([("写入建连请求", channels.synWritten), ("收到确认帧", channels.ackReceived),
                                   ("忽略消息", channels.ignored), ("无效消息", channels.invalid)])
            if !events.isEmpty { lines.append("本次协商：\(events)") }
        }
        if let m = mapping {
            if session == .connected, let active = m.active { lines.append("当前活动映射：\(active)") }
            lines.append("组件运行期累计（含重连前）")
            lines.append(counters([("请求入队", m.synQueued), ("确认成功", m.ackMatched), ("拒绝", m.ackRejected),
                                   ("未关联应答", m.ackUnmatched), ("格式异常", m.malformed)]))
            lines.append(counters([("入队前超时", m.waitingTimeouts), ("待确认超时", m.ackTimeouts),
                                   ("远端报告超时", m.remoteTimeouts), ("取消", m.cancelled)]))
            lines.append(counters([("已开通", m.opened), ("失败", m.failed), ("上行字节", m.bytesSent), ("下行字节", m.bytesReceived)]))
            if let first = m.firstFailure { lines.append("首次失败：\(first.title)") }
            if let last = m.lastFailure { lines.append("最近失败：\(last.title)") }
        }
        return lines.filter { !$0.isEmpty }
    }
}

private extension UUStatus.Channels.Stage {
    var title: String {
        switch self {
        case .joining: "加入设备房间"
        case .room: "信令房间"
        case .toolGranted: "端口映射授权"
        case .offer: "发送会话描述"
        case .answer: "接收会话应答"
        case .ice: "ICE 路径协商"
        case .dtls: "DTLS 身份校验"
        case .sctp: "SCTP 连接"
        case .openingChannels: "打开数据通道"
        case .ready: "数据通道就绪"
        case .unknown: "未知"
        }
    }
}

private extension UUStatus.Failure {
    var title: String {
        switch self {
        case .waitingTimeout: "入队前超时"
        case .ackTimeout: "未按时取得匹配应答"
        case .remoteTimeout: "被控端报告超时"
        case .remoteRejected: "被控端拒绝"
        case .malformed: "应答格式异常"
        case .unexpectedReply: "应答与建连步骤不符"
        case .cancelled: "已取消"
        case .localBusy: "本机连接数已满"
        case .streamFailure: "数据流异常"
        case .unknown: "未知"
        }
    }
}
