import Foundation

enum ProbeRepair {
    case proxy, identity, route, account, target

    var title: String {
        switch self {
        case .proxy: "修改入口设置"
        case .identity: "修改出口身份"
        case .route: "编辑线路"
        case .account: "登录 UU"
        case .target: "检查选项"
        }
    }
}

struct ProbeFinding {
    let title: String
    let suggestion: String
    let repair: ProbeRepair?

    init(_ title: String, _ suggestion: String, _ repair: ProbeRepair? = nil) {
        self.title = title
        self.suggestion = suggestion
        self.repair = repair
    }

    static func invalidOptions(fixed: Bool) -> Self {
        fixed ? Self("检查参数无效", "请核对固定目标和当前运行模式。", .proxy)
              : Self("检查参数无效", "请核对检查网址和预期状态。", .target)
    }
}

extension ProbeProgress {
    private static let certificateErrors: Set<String> = [
        "ERR_TUNNEL_CERTIFICATE", "UNABLE_TO_VERIFY_LEAF_SIGNATURE", "CERT_HAS_EXPIRED",
        "SELF_SIGNED_CERT_IN_CHAIN", "DEPTH_ZERO_SELF_SIGNED_CERT", "CERT_NOT_YET_VALID",
        "UNABLE_TO_GET_ISSUER_CERT_LOCALLY", "UNABLE_TO_GET_ISSUER_CERT",
    ]

    /// 外部客户端只提供 TCP 映射，不能从端口拒绝或超时推断账号、设备会话或 Access 状态。
    func finding(for route: Route?) -> ProbeFinding? {
        guard outcome == .failed, stage == .transport, let route, route.transport == .tcp else { return finding }
        let client = route.externalClientName
        switch code {
        case "ECONNREFUSED":
            let suggestion = client.map { "请在\($0)中确认已开启 \(route.address) 的端口映射。" }
                ?? "无法连接 \(route.address)，请核对转发地址和线路状态。"
            return ProbeFinding(client == nil ? "转发端口拒绝连接" : "外部映射端口拒绝连接", suggestion, .route)
        case "ETIMEDOUT", "ECONNRESET", "EPIPE", "ERR_TUNNEL_CLOSED":
            guard let client else { return finding }
            return ProbeFinding(code == "ETIMEDOUT" ? "通过外部映射建链超时" : "通过外部映射建链中断",
                                "请在\(client)中检查 \(route.address) 的映射和连接状态，再核对远端出口服务。", .route)
        default: return finding
        }
    }

    /// 仅依据本项的阶段和稳定错误码归因。目标站与出口各有独立的 TLS 身份。
    var finding: ProbeFinding? {
        guard outcome == .failed else { return nil }
        switch stage {
        case .local:
            if code == "HPE_HEADER_OVERFLOW" {
                return ProbeFinding("检查请求超过本地入口上限", "请缩短普通 HTTP 检查网址。", .target)
            }
            if code == "ERR_PROBE_CONFIG" {
                return .invalidOptions(fixed: self.protocol == .tcp)
            }
            return ProbeFinding("本地入口不可达", "请刷新本地状态并核对监听地址。", .proxy)
        case .uu:
            return code.flatMap(UUProblem.init(rawValue:))?.finding
                ?? ProbeFinding("UU 会话不可用", "请查看日志了解原因。")
        case .transport:
            if let message = CloudflareIssue.message(for: code) {
                return ProbeFinding(message, "检查 Tunnel 主机名、Access 登录状态和出口连接器。", .route)
            }
            switch code {
            case "ERR_ROUTE_RULE":
                return ProbeFinding("线路选择与规则冲突", "请在「分流规则」中核对指定出口、线路与当前锁定的线路。")
            case "ERR_ROUTE_UNAVAILABLE":
                return ProbeFinding("所选线路不可用", "请核对当前线路的转发方式、连接状态和出口配置。", .route)
            case "ERR_TUNNEL_CAPABILITY":
                return ProbeFinding("出口不支持请求的协议", "检查 Linux 端版本及 UDP、IP 隧道能力。", .route)
            case "ERR_TUN_DEVICE":
                return ProbeFinding("出口虚拟接口未就绪", "请在 Linux 端检查 TUN 设备权限和转发设置。")
            case "ERR_SELF":
                return ProbeFinding("转发地址指向本地入口", "请将线路改为出口 TLS 服务或其独立映射端口。", .route)
            case "ECONNREFUSED":
                return ProbeFinding("转发端口拒绝连接", "请确认线路地址及转发工具是否正在运行。", .route)
            case "ERR_TLS_CERT_ALTNAME_INVALID":
                return ProbeFinding("证书名称不匹配", "请填写出口证书中的 DNS 名称或 IP 地址。", .identity)
            case let code? where Self.certificateErrors.contains(code):
                return ProbeFinding("出口证书验证失败", "请核对信任证书、证书有效期和系统时间。", .identity)
            case "ERR_TUNNEL_ALPN", "ERR_TUNNEL_TLS_VERSION", "ERR_SSL_TLSV1_ALERT_NO_APPLICATION_PROTOCOL":
                return ProbeFinding("隧道协议不匹配", "请核对两端版本和转发目标。", .route)
            case "ETIMEDOUT":
                return ProbeFinding("TCP/TLS 建链超时", "请检查转发地址及网络连接。", .route)
            default:
                return ProbeFinding("TCP/TLS 建链失败", "请检查转发地址、出口身份和两端日志。", .route)
            }
        case .authentication:
            if code == "ERR_TUNNEL_AUTH" {
                return ProbeFinding("出口拒绝了客户端凭据", "请在出口身份中重新选择与该出口匹配的客户端凭据，再重新检查。", .identity)
            }
            return ProbeFinding(code == "ETIMEDOUT" ? "认证超时" : "认证未完成", "请核对两端日志和网络连接。")
        case .target:
            let edit: ProbeRepair = self.protocol == .tcp ? .proxy : .target
            switch resultByte {
            case 2: return ProbeFinding("出口不允许访问该目标", "请核对出口允许的目标地址与端口。", edit)
            case 3: return ProbeFinding("目标网络不可达", "请检查出口的网络连接。")
            // EHOSTUNREACH 和多种解析错误共用同一结果字节，不能给出更具体的诊断。
            case 4: return ProbeFinding("目标主机不可达", "检查出口的域名解析或网络连接。", edit)
            case 5: return ProbeFinding("目标拒绝连接", "请检查目标地址和服务端口。", edit)
            case 6: return ProbeFinding("出口连接目标超时", "请检查出口的网络和目标服务。", edit)
            default:
                return ProbeFinding(code == "ETIMEDOUT" ? "等待目标结果超时" : "未能接通目标", "请核对目标及出口日志。", edit)
            }
        case .response:
            switch code {
            case "ERR_HTTP_STATUS":
                return ProbeFinding("响应状态不符合预期", "请核对目标地址和预期状态码。", .target)
            case "ERR_BODY_MISMATCH":
                return ProbeFinding("响应正文不符合预期", "请核对预期的正文片段。", .target)
            case "ERR_INCOMPLETE_RESPONSE":
                return ProbeFinding("响应未完整接收", "请检查目标服务和两端的中断记录。")
            case "HPE_HEADER_OVERFLOW":
                return ProbeFinding("响应头超过检查客户端上限", "请使用响应头较小的检查目标，或用实际应用核对响应。", .target)
            case "ETIMEDOUT":
                return ProbeFinding("等待应用响应超时", "请检查目标服务。", .target)
            default:
                if let code, Self.certificateErrors.contains(code) ||
                    code.contains("CERT") || code.contains("TLS") || code.contains("SSL") {
                    return ProbeFinding("目标站点 TLS 验证失败", "请检查目标站点的证书和 HTTPS 设置。", .target)
                }
                return ProbeFinding("应用响应失败", "请检查目标站点及相关日志。", .target)
            }
        }
    }

    var timeText: String? { finishedAt.map(ActivityFormat.localTime) }

    var durationText: String? { elapsedMs.map { "\($0) ms" } }

    /// 只输出允许复制的结构化字段，不带网址、文件、名称、原始错误与正文。
    var reportLine: String {
        var fields = [self.protocol.title, stage.rawValue, outcome?.rawValue ?? "running"]
        if let finishedAt, let date = ActivityFormat.timestamp(finishedAt) {
            fields.append(date.ISO8601Format(.init(includingFractionalSeconds: true)))
        }
        if let durationText { fields.append(durationText) }
        if let code, ActivityFormat.exportableCodes.contains(code) { fields.append(code) }
        if let resultByte { fields.append(String(format: "RESULT 0x%02X", resultByte)) }
        if let httpStatus { fields.append("HTTP \(httpStatus)") }
        return fields.joined(separator: " · ")
    }
}
