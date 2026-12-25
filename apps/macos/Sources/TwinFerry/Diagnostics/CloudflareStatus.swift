import SwiftUI

enum CloudflareIssue {
    static func message(for code: String?) -> String? {
        switch code {
        case "ERR_CLOUDFLARE_LOGIN_REQUIRED": "需要在浏览器中登录 Cloudflare Access"
        case "ERR_CLOUDFLARE_DENIED": "Cloudflare Access 拒绝访问"
        case "ERR_CLOUDFLARE_BROWSER": "无法打开默认浏览器"
        case "ERR_CLOUDFLARE_CONNECT": "无法连接 Cloudflare Tunnel"
        case "ERR_CLOUDFLARE_HELPER": "内置 cloudflared 运行异常"
        case "ERR_CLOUDFLARE_LISTENER": "未能确认 cloudflared 本地监听"
        case "ERR_CLOUDFLARE_LOGIN_FAILED": "Cloudflare Access 登录失败"
        case "ERR_CLOUDFLARE_LOGIN_TIMEOUT": "Cloudflare Access 登录超时"
        default: nil
        }
    }
}

struct CloudflareStatus: View {
    @Environment(AppModel.self) private var model
    let route: Route

    var body: some View {
        let status = model.snapshot.metrics?.routes?.first(where: { $0.id == route.id })
        if route.transport == .cloudflare {
            if let message = CloudflareIssue.message(for: status?.code) {
                FieldNote(message, warning: true)
            }
            if status?.access == "loginRequired" || status?.access == "denied" ||
                status?.code == "ERR_CLOUDFLARE_LOGIN_REQUIRED" || status?.code == "ERR_CLOUDFLARE_BROWSER" ||
                status?.code == "ERR_CLOUDFLARE_DENIED" {
                CloudflareAccessButton(route: route)
            }
        }
    }
}
