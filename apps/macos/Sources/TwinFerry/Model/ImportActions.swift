import Foundation

extension AppModel {
    var canImportLegacy: Bool {
        !store.isAdditional && Bundle.main.bundleIdentifier != "local.twinferry.loopback" &&
            record.canImportLegacy && snapshot.state == .absent && canEdit
    }

    func requestLegacyImport() {
        guard canImportLegacy else { return }
        confirm(Confirmation(
            symbol: "square.and.arrow.down",
            title: "从 Simple Tunnel 导入？",
            detail: """
            请在 Simple Tunnel 中停止后台并退出。若旧版已开启登录项或自动启动，建议先自行关闭，避免下次登录时争用端口。

            只导入已保存的出口、身份文件路径、线路和可迁移设置。将替换本次引导草稿及 TwinFerry 的本地设置与分流规则，旧资料保持原样。

            导入后锁定原线路，采用手动接入和全局代理，不改变系统网络或登录项。原有 Cloudflare 和外部 UU 映射仍需外部客户端；内置 UU 需要重新扫码。
            """,
            action: "已停止旧服务，导入配置"
        ) {
            guard self.canImportLegacy else { self.issue = DesktopError.conflict.message; return }
            do {
                let next = try self.store.importingLegacy(into: self.record)
                if let message = self.entries?.conflict(next.current.proxy, excluding: self, routes: next.current.routes) {
                    self.issue = message
                    return
                }
                self.draftSave?.cancel()
                guard self.persist(next) else { return }
                self.showWizard = false
                self.wizard = WizardDraft(configuration: self.record.current)
                self.editor = nil
                self.browsedEndpointID = self.config.selectedEndpoint?.id
                self.page = .routes
                self.formErrors = [:]
                self.issue = nil
                self.notify("已导入，请核对线路并启动检查")
            } catch {
                self.issue = error.localizedDescription
            }
        })
    }
}
