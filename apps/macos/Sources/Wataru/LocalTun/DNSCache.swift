import Foundation
import Network
import Observation

/// 文件只传动作、序号和页首；域名与地址仅从本轮栈的私有管道进入当前可见页。
@MainActor @Observable
final class LocalTunDNSCache {
    struct Entry: Decodable, Equatable, Sendable {
        let host: String
        let ip: String
        let ttl: Int

        var valid: Bool {
            guard (1...3600).contains(ttl), (1...253).contains(host.utf8.count),
                  host.utf8.allSatisfy({ (33...126).contains($0) }), !ip.contains("%") else { return false }
            if let address = IPv4Address(ip)?.rawValue {
                return address[0] == 198 && (18...19).contains(address[1])
            }
            return IPv6Address(ip)?.rawValue.starts(with: [0xfd, 0x7a, 0x77, 0x61, 0x74, 0x61, 0x72, 0x75]) == true
        }
    }

    struct Page: Decodable, Equatable, Sendable {
        let event: String
        let serial: Int
        let cleared: Bool
        let total: Int
        let offset: Int
        let entries: [Entry]
    }

    private struct Request: Encodable {
        let serial: Int
        let action: String
        let offset: Int
    }

    static let pageSize = 32
    private static let maximum = 65532 * 2
    private var control: URL?
    private var pending: Request?
    @ObservationIgnored private var serial = Int.random(in: 1...Int(Int32.max))
    @ObservationIgnored private var timeout: Task<Void, Never>?
    private(set) var page: Page?
    private(set) var issue: String?
    var attached: Bool { control != nil }
    var busy: Bool { pending != nil }

    func attach(to control: URL) {
        detach()
        self.control = control
    }

    func detach() {
        control = nil
        reset()
    }

    func hide() {
        // 用户刚确认清理就切走时，不让下一次翻页覆盖还未被组件读取的清理命令。
        if pending?.action == "clear" { page = nil } else { reset() }
    }

    private func reset() {
        timeout?.cancel()
        timeout = nil
        pending = nil
        page = nil
        issue = nil
    }

    func refresh(offset: Int = 0) { request("list", offset: offset) }
    func clear() { request("clear", offset: 0) }

    private func request(_ action: String, offset: Int) {
        guard let control, !busy, (0...Self.maximum).contains(offset) else { return }
        serial = serial == Int(Int32.max) ? 1 : serial + 1
        let command = Request(serial: serial, action: action, offset: offset)
        issue = nil
        do {
            try JSONEncoder().encode(command).write(to: control, options: .atomic)
            pending = command
            timeout = Task { [weak self] in
                do { try await Task.sleep(for: .seconds(5)) } catch { return }
                guard let self, self.pending?.serial == command.serial else { return }
                self.reset()
                self.issue = "没有收到 DNS 回执。请确认本地 TUN 仍在运行，再刷新缓存。"
            }
        } catch {
            reset()
            issue = "无法向当前本地 TUN 发送 DNS 请求，请检查运行状态。"
        }
    }

    func receive(data: Data) {
        guard let pending, data.count <= 32768,
              let reply = try? JSONDecoder().decode(Page.self, from: data),
              reply.event == "dnsCache", reply.serial == pending.serial else { return }
        reset()
        guard reply.cleared == (pending.action == "clear"), !reply.cleared || reply.total == 0,
              reply.offset == pending.offset,
              (0...Self.maximum).contains(reply.total),
              reply.entries.count == min(Self.pageSize, max(0, reply.total - reply.offset)),
              reply.entries.allSatisfy(\.valid) else {
            issue = "DNS 缓存回执无效，请刷新。"
            return
        }
        page = reply
    }
}
