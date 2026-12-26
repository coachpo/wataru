import Foundation

/// 外层 UU 会话的稳定错误码。登录区、概览和链路检查共用同一份说明，组件返回的英文消息只进日志。
enum UUProblem: String, CaseIterable, Sendable {
    case loginRequired = "ERR_UU_LOGIN_REQUIRED"
    case loginExpired = "ERR_UU_LOGIN_EXPIRED"
    case loginBusy = "ERR_UU_LOGIN_BUSY"
    case loginTimeout = "ERR_UU_LOGIN_TIMEOUT"
    case serviceUnreachable = "ERR_UU_SERVICE_UNREACHABLE"
    case serviceRejected = "ERR_UU_SERVICE_REJECTED"
    case deviceOffline = "ERR_UU_DEVICE_OFFLINE"
    case deviceMissing = "ERR_UU_DEVICE_MISSING"
    case deviceUnavailable = "ERR_UU_DEVICE_UNAVAILABLE"
    case negotiationFailed = "ERR_UU_NEGOTIATION_FAILED"
    case sessionLost = "ERR_UU_SESSION_LOST"
    case connecting = "ERR_UU_CONNECTING"
    case targetRefused = "ERR_UU_TARGET_REFUSED"
    case targetTimeout = "ERR_UU_TARGET_TIMEOUT"
    case targetBusy = "ERR_UU_TARGET_BUSY"
    case targetFailed = "ERR_UU_TARGET_FAILED"
    case helper = "ERR_UU_HELPER"
    case alreadyRunning = "ERR_UU_ALREADY_RUNNING"
    case application = "ERR_UU_APPLICATION"
    case storage = "ERR_UU_STORAGE"

    var title: String {
        switch self {
        case .loginRequired: "尚未登录 UU"
        case .loginExpired: "UU 授权已失效"
        case .loginBusy: "另一次扫码登录正在进行"
        case .loginTimeout: "扫码登录已超时"
        case .serviceUnreachable: "无法连接 UU 服务"
        case .serviceRejected: "UU 服务拒绝了请求"
        case .deviceOffline: "UU 设备离线"
        case .deviceMissing: "找不到所选 UU 设备"
        case .deviceUnavailable: "UU 设备暂不接受连接"
        case .negotiationFailed: "未能建立 UU 数据通道"
        case .sessionLost: "UU 会话已中断"
        case .connecting: "正在连接 UU 设备"
        case .targetRefused: "出口设备拒绝连接隧道服务"
        case .targetTimeout: "UU 映射未能按时确认"
        case .targetBusy: "UU 会话的连接数已满"
        case .targetFailed: "UU 映射建立失败"
        case .helper: "内置 UU 组件无法运行"
        case .alreadyRunning: "内置 UU 组件已在运行"
        case .application: "内置 UU 组件不可用"
        case .storage: "无法读写 UU 登录状态"
        }
    }

    var suggestion: String {
        switch self {
        case .loginRequired: "请扫码登录后再使用此线路。"
        case .loginExpired: "请重新扫码登录。线路和设备选择会保留。"
        case .loginBusy: "请先完成或取消它，再重新获取二维码。"
        case .loginTimeout: "请重新获取二维码。"
        case .serviceUnreachable: "请检查这台 Mac 的网络连接后重试；运行中的线路会自动重连。"
        case .serviceRejected: "请稍后重试；如果持续出现，请重新扫码登录。"
        case .deviceOffline: "请确认所选设备已联网，且 UU 被控端正在运行。上线后会自动连接。"
        case .deviceMissing: "它可能已从账号中移除或不再共享，请重新选择设备。"
        case .deviceUnavailable: "请检查官方 UU Remote、其他入口或电脑是否占用该设备。仅允许一个主控的设备需先断开原会话。"
        case .negotiationFailed: "可能是被控端的会话描述不兼容，也可能是网络受限。请核对两端版本和网络。若已有官方端口映射，可改用「通用 TCP」并填写映射地址和端口。"
        case .sessionLost: "正在自动重连。中断时的连接不会重放，请在应用中重试。"
        case .connecting: "请稍候，会话建立后即可使用。"
        case .targetRefused: "UU 已连通。请确认出口服务正在监听，并核对从被控设备访问的主机和端口。"
        case .targetTimeout, .targetFailed: "UU 会话已连通。请在诊断中查看最近的映射结果，核对被控端版本及其访问出口端点的能力。"
        case .targetBusy: "一个会话最多同时承载约 120 条连接，请关闭部分连接后重试。"
        case .helper, .application: "请重新安装应用。"
        case .alreadyRunning: "请先退出另一个使用同一登录状态的程序。"
        case .storage: "请检查应用数据目录的权限和磁盘空间。"
        }
    }

    var repair: ProbeRepair? {
        switch self {
        case .loginRequired, .loginExpired: .account
        case .deviceMissing, .negotiationFailed, .targetRefused, .targetTimeout, .targetFailed: .route
        default: nil
        }
    }

    var finding: ProbeFinding { ProbeFinding(title, suggestion, repair) }

    /// UU 的错误显示标题和建议，其余错误沿用自己的说明。
    static func describe(_ error: Error) -> String {
        guard let code = (error as? DesktopError)?.code, let problem = Self(rawValue: code) else {
            return error.localizedDescription
        }
        return "\(problem.title)。\(problem.suggestion)"
    }
}
