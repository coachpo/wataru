import AppKit
import SwiftUI
import Testing
@testable import SimpleTunnel

@MainActor
struct AssetTests {
    @Test func artworkMatchesItsVisibleAlignmentBox() throws {
        for art in Artwork.allCases {
            let image = try #require(Bundle.tunnelAssets.image(forResource: art.rawValue))
            let rep = try #require(image.representations.first)
            #expect(rep.hasAlpha)
            #expect(CGSize(width: rep.pixelsWide, height: rep.pixelsHigh) == art.canvas)
            #expect(CGRect(origin: .zero, size: art.canvas).contains(art.bounds))
        }
        let icon = try #require(Bundle.tunnelAssets.image(forResource: "AppIcon"))
        #expect(icon.representations.first?.pixelsWide == 1024)
        #expect(icon.representations.first?.pixelsHigh == 1024)
    }

    @Test(arguments: [false, true], [false, true])
    func lifecycleActionAppearsOnceInNarrowOverviewAndMenu(menu: Bool, retry: Bool) throws {
        _ = NSApplication.shared
        let directory = FileManager.default.temporaryDirectory.appending(path: UUID().uuidString)
        defer { try? FileManager.default.removeItem(at: directory) }
        let model = AppModel(store: ConfigStore(directory: directory))
        let endpoint = Endpoint(name: "测试出口", serverName: "localhost", tokenFile: "/fixture/test.token")
        model.record.current.runtime = .init()
        model.record.current.upsert(endpoint)
        model.record.current.upsert(Route(name: "测试线路", endpointID: endpoint.id, dialPort: "57725"))
        model.record.version = "test"
        model.showWizard = false
        model.snapshot = ServiceSnapshot(state: retry ? .backoff : .absent, restartCount: retry ? 1 : 0)
        if !retry { model.phase = .starting }
        // 直接挂载窄窗使用的两个组件，离屏 NSScrollView 不会列出其中的 SwiftUI 虚拟按钮。
        let root = menu ? AnyView(TunnelMenu()) : AnyView(VStack { ServiceHeader(); CheckSummary(placement: .narrow) })
        let host = NSHostingView(rootView: root.environment(model).environment(\.accessibilityEnabled, true))
        let window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: menu ? 340 : 550, height: 800),
                              styleMask: .borderless, backing: .buffered, defer: false)
        window.contentView = host
        defer { window.contentView = nil }
        host.layoutSubtreeIfNeeded()
        let action = retry ? "停止重试" : "取消启动"
        @MainActor func count(_ node: AnyObject) -> Int {
            if node.accessibilityRole?() == .button,
               node.accessibilityLabel?() == action || node.accessibilityTitle?() == action { return 1 }
            return (node.accessibilityChildren?() ?? []).reduce(0) { $0 + count($1 as AnyObject) }
        }
        #expect(count(host) == 1)
    }

    @Test(arguments: ["cold", "retry", "switch", "reload", "recover"], [false, true])
    func preflightAndRecoveryAreNotMissingConfiguration(stage: String, menu: Bool) throws {
        _ = NSApplication.shared
        let directory = FileManager.default.temporaryDirectory.appending(path: UUID().uuidString)
        defer { try? FileManager.default.removeItem(at: directory) }
        let model = AppModel(store: ConfigStore(directory: directory))
        model.record.current.runtime = RuntimeConfig(nodePath: "/fixture/node", projectPath: "/fixture/project")
        let endpoint = Endpoint(name: "测试出口", serverName: "localhost", tokenFile: "/fixture/test.token")
        model.record.current.upsert(endpoint)
        model.record.current.upsert(Route(name: "当前线路", endpointID: endpoint.id, dialPort: "57725"))
        model.record.current.proxy.listenPort = "0"
        model.record.version = "test"
        model.showWizard = false
        model.snapshot = ServiceSnapshot(state: .absent)
        try #require(model.canStart)
        if stage == "switch" {
            model.snapshot = ServiceSnapshot(state: .listening, boundAddress: "::1", boundPort: 49170)
        }
        if stage == "retry" || stage == "recover" { model.recovery = .candidate }
        let validating = stage == "cold" || stage == "switch" || stage == "retry"
        if validating { model.phase = .validating }
        if stage == "reload" { model.needsReload = true }
        let root = menu ? AnyView(TunnelMenu()) : AnyView(VStack { ServiceHeader(); CheckSummary() })
        let host = NSHostingView(rootView: root.environment(model).environment(\.accessibilityEnabled, true))
        let window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: menu ? 340 : 760, height: 760),
                              styleMask: .borderless, backing: .buffered, defer: false)
        window.contentView = host
        defer { window.contentView = nil }
        host.layoutSubtreeIfNeeded()
        @MainActor func texts(_ node: AnyObject) -> [String] {
            var result: [String] = []
            if let label = node.accessibilityLabel?() { result.append(label) }
            if node.accessibilityRole?() == .staticText, let text: String = node.accessibilityValue?() {
                result.append(text)
            }
            return result + (node.accessibilityChildren?() ?? []).flatMap { texts($0 as AnyObject) }
        }
        let items = texts(host)
        #expect(items.contains { $0.contains("正在校验配置") } == validating)
        #expect(!items.contains { $0.contains("请先完成线路与入口配置") })
        #expect(!items.contains("管理线路"))
        #expect(!items.contains("启动代理") && !items.contains("取消启动"))
        if stage == "switch" {
            #expect(items.contains("本地代理运行中"))
            #expect(items.contains("[::1]:49170"))
            #expect(model.address == nil)
        }
    }

    @Test func overviewMenuStaysCompactBesideRefreshWhenResized() throws {
        _ = NSApplication.shared
        let directory = FileManager.default.temporaryDirectory.appending(path: UUID().uuidString)
        defer { try? FileManager.default.removeItem(at: directory) }
        let model = AppModel(store: ConfigStore(directory: directory))
        model.snapshot = ServiceSnapshot(state: .absent)
        let host = NSHostingView(rootView: OverviewView().environment(model).environment(\.accessibilityEnabled, true))
        let window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 550, height: 640),
                              styleMask: .borderless, backing: .buffered, defer: false)
        window.contentView = host
        defer { window.contentView = nil }
        for width in [550, 1200] {
            window.setContentSize(NSSize(width: width, height: 640))
            host.layoutSubtreeIfNeeded()
            let items = (host.accessibilityChildren() ?? []).map { $0 as AnyObject }
            let menu = try #require(items.first { $0.accessibilityRole?() == .menuButton })
            let refresh = try #require(items.first { $0.accessibilityLabel?() == "刷新状态" })
            let frame = try #require(menu.accessibilityFrame?())
            let adjacent = try #require(refresh.accessibilityFrame?())
            // 原生菜单的命中区域略宽于可见圆形，但不应呈现普通下拉框的长条比例。
            #expect(frame.width > 0 && frame.width < frame.height * 1.5)
            #expect(abs(frame.midY - adjacent.midY) <= 1)
        }
    }

    @Test func menuRequestsRoomForItsControlsEvenWhenMeasuredFromZero() throws {
        _ = NSApplication.shared
        let directory = FileManager.default.temporaryDirectory.appending(path: UUID().uuidString)
        defer { try? FileManager.default.removeItem(at: directory) }
        let model = AppModel(store: ConfigStore(directory: directory))
        model.record.current.runtime = .init()
        model.showWizard = false
        model.snapshot = ServiceSnapshot(state: .absent)
        let host = NSHostingController(rootView: TunnelMenu().environment(model))
        // 菜单栏窗口从最小提议尺寸开始布局，固定画布会掩盖滚动视图塌缩。
        let minimum = host.sizeThatFits(in: CGSize(width: 340, height: 0))
        let available = host.sizeThatFits(in: CGSize(width: 340, height: 660))
        #expect(minimum.height > 100)
        #expect(minimum.height == available.height)
    }

    @Test(arguments: [false, true])
    func menuAccessibilityDescribesEachActionOnce(fixed: Bool) throws {
        _ = NSApplication.shared
        let directory = FileManager.default.temporaryDirectory.appending(path: UUID().uuidString)
        defer { try? FileManager.default.removeItem(at: directory) }
        let model = AppModel(store: ConfigStore(directory: directory))
        let endpoint = Endpoint(name: "测试出口", serverName: "localhost", tokenFile: "/fixture/test.token")
        model.record.current.runtime = .init()
        model.record.current.upsert(endpoint)
        model.record.current.upsert(Route(name: "测试线路", endpointID: endpoint.id, dialPort: "57725"))
        if fixed { model.record.current.proxy.fixedTarget = "localhost:8080" }
        model.record.version = "test"
        model.showWizard = false
        model.snapshot = ServiceSnapshot(state: .absent)
        let host = NSHostingView(rootView: TunnelMenu().environment(model).environment(\.accessibilityEnabled, true))
        let window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 340, height: 660),
                              styleMask: .borderless, backing: .buffered, defer: false)
        window.contentView = host
        defer { window.contentView = nil }
        host.layoutSubtreeIfNeeded()

        // SwiftUI 的虚拟子节点提供 AppKit 的 AX 方法，但未必是 NSView 或声明遵循完整协议。
        let items = (host.accessibilityChildren() ?? []).map { $0 as AnyObject }
        let route = try #require(items.first { $0.accessibilityLabel?()?.contains("测试线路") == true })
        #expect(route.accessibilityLabel?()?.contains("选择线路") == true)
        #expect(route.accessibilityHelp?() == model.routeLabel)
        for action in ["打开控制台", "设置…", "退出控制台", fixed ? "复制本地映射地址" : "复制代理配置"] {
            #expect(items.contains { $0.accessibilityHelp?() == action }, "\(action) 应提供一份完整帮助")
        }
    }

    @Test func menuUsesMonochromeTemplatesAndPreservesBothScales() throws {
        let template = try #require(Bundle.tunnelAssets.image(forResource: "TunnelTemplate"))
        #expect(Set(template.representations.map(\.pixelsWide)) == [18, 36])
        for representation in template.representations { #expect(representation.hasAlpha) }
        for badge in [nil, "questionmark.circle", "arrow.triangle.2.circlepath", "exclamationmark.circle.fill"] {
            let mark = MenuLabel.template(dim: true, badge: badge)
            #expect(mark.isTemplate)
            #expect(mark.size.height == 18)
            #expect(mark.size.width == (badge == nil ? 18 : 26))
            #expect(mark.tiffRepresentation != nil)
        }
    }
}
