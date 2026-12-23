import SwiftUI

/// SwiftUI 的 Menu 在 macOS 上会把自定义整行标签折成一个标题。保留整行命中区，
/// 用原生菜单处理分组、勾选、键盘与屏幕边缘避让。
struct MenuBranch<Label: View>: View {
    let build: (NSMenu) -> Void
    @ViewBuilder let label: () -> Label
    @State private var anchor = NSView()
    @State private var highlighted = false

    var body: some View {
        Button(action: present) {
            label()
                .frame(maxWidth: .infinity, alignment: .leading)
                .contentShape(Rectangle())
                .background(Anchor(view: anchor))
                .background(highlighted ? Palette.select : .clear, in: .rect(cornerRadius: 6))
        }
        .buttonStyle(.plain)
        .onHover { highlighted = $0 }
        .onKeyPress(.rightArrow) { present(); return .handled }
    }

    private func present() {
        guard let window = anchor.window else { return }
        let menu = NSMenu()
        menu.autoenablesItems = false
        menu.minimumWidth = 232
        build(menu)
        let bounds = window.convertToScreen(anchor.convert(anchor.bounds, to: nil))
        let visible = window.screen?.visibleFrame ?? bounds
        let x = window.frame.maxX + menu.size.width <= visible.maxX
            ? window.frame.maxX : window.frame.minX - menu.size.width
        let y = max(bounds.maxY, visible.minY + menu.size.height)
        highlighted = true
        menu.popUp(positioning: nil, at: NSPoint(x: x, y: y), in: nil)
        highlighted = false
    }

    private struct Anchor: NSViewRepresentable {
        let view: NSView
        func makeNSView(context: Context) -> NSView { view }
        func updateNSView(_ nsView: NSView, context: Context) {}
    }
}

private final class CommandItem: NSMenuItem {
    var perform: (() -> Void)?

    @objc func invoke() { perform?() }
}

extension NSMenu {
    func addAction(_ title: String, _ symbol: String, subtitle: String? = nil,
                   enabled: Bool = true, checked: Bool = false, perform: @escaping () -> Void) {
        let item = CommandItem(title: title, action: #selector(CommandItem.invoke), keyEquivalent: "")
        item.target = item
        item.perform = perform
        item.isEnabled = enabled
        item.state = checked ? .on : .off
        item.image = NSImage(systemSymbolName: symbol, accessibilityDescription: nil)
        if #available(macOS 14.4, *) {
            item.subtitle = subtitle
        } else if let subtitle {
            item.title += "  ·  " + subtitle
        }
        addItem(item)
    }
}
