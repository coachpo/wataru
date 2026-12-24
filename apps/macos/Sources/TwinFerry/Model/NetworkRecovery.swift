import Foundation

extension AppModel {
    /// 主配置损坏时不能认领后台。网络改动有独立的归属记录，仍可由用户明确撤销。
    func readRecoveryLease() {
        do {
            recoveryLease = try capture.activeLease()
        } catch {
            recoveryLease = nil
            issue = "本机配置与接管记录均不可读，无法自动恢复。请在系统设置中核对代理、VPN 和 DNS。"
        }
    }

    func requestNetworkRecovery() {
        guard loadFailed, !busy, let lease = recoveryLease else { return }
        confirm(Confirmation(
            symbol: "arrow.counterclockwise", title: "仅恢复网络设置？",
            detail: """
            无法读取本机配置。将根据独立记录撤销仍由 TwinFerry 管理的\(lease.profile.mode.title)，不会启动、停止或接管未知后台，也不会改写主配置。
            已由其他程序更改的设置不会被覆盖。恢复期间现有连接可能中断。
            """,
            action: "仅恢复网络设置"
        ) {
            guard self.loadFailed, !self.busy else { return }
            self.recoveringNetworkOnly = true
            self.operation = Task {
                defer {
                    self.recoveringNetworkOnly = false
                    self.operation = nil
                    self.showingQuitWait = false
                }
                do {
                    try await self.capture.stop(owner: lease.owner)
                    self.recoveryLease = nil
                    self.issue = "已按接管记录恢复网络设置。主配置仍无法读取，请修正后重新载入。"
                } catch {
                    self.issue = "主配置仍无法读取。网络恢复未完成：\(error.localizedDescription)"
                    self.readRecoveryLease()
                }
            }
        })
    }
}
