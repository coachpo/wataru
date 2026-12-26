import SwiftUI

struct CloudflareAccessButton: View {
    @Environment(AppModel.self) private var model
    let route: Route

    var body: some View {
        Button("在浏览器中登录 Access…", systemImage: "safari") {
            model.requestAccessLogin(route)
        }
        .disabled(route.transport != .cloudflare || route.errors["hostname"] != nil ||
                    !model.canEdit || model.probe.isRunning)
    }
}
