import SwiftUI

enum Palette {
    private static func pair(_ light: Int, _ dark: Int) -> Color {
        Color(nsColor: NSColor(name: nil) { appearance in
            let hex = appearance.bestMatch(from: [.aqua, .darkAqua]) == .darkAqua ? dark : light
            return NSColor(srgbRed: CGFloat(hex >> 16) / 255,
                           green: CGFloat(hex >> 8 & 255) / 255,
                           blue: CGFloat(hex & 255) / 255, alpha: 1)
        })
    }

    static let canvas = pair(0xF6F8FD, 0x121722)
    static let group = pair(0xFFFFFF, 0x1D2330)
    static let text = pair(0x171C25, 0xF4F6FC)
    static let secondary = pair(0x505B70, 0xB7C0D3)
    static let accent = pair(0x005BCB, 0x5EAEFF)
    static let button = pair(0x0060D9, 0x0064DE)
    static let select = pair(0xCFE5FF, 0x164D9F)
    static let positive = pair(0x087143, 0x5EE18A)
    static let warning = pair(0x874700, 0xFFBF61)
    static let failure = pair(0xBA2429, 0xFF8986)
    static let hint = pair(0xEAF3FF, 0x162944)
    static let caution = pair(0xFFF1DA, 0x37291E)
    static let stroke = pair(0xCDD4DF, 0x424B5D)
    static let field = pair(0x798392, 0x7D899E)
}

struct GroupCard<Content: View>: View {
    @Environment(\.colorSchemeContrast) private var contrast
    @ViewBuilder let content: () -> Content

    var body: some View {
        VStack(spacing: 0, content: content)
            .frame(maxWidth: .infinity)
            .background(Palette.group, in: .rect(cornerRadius: 12))
            .overlay {
                RoundedRectangle(cornerRadius: 12)
                    .strokeBorder(contrast == .increased ? Palette.field : Palette.stroke, lineWidth: 1)
                    .allowsHitTesting(false)
            }
    }
}

struct SidebarSurface: View {
    @Environment(\.colorScheme) private var scheme
    @Environment(\.accessibilityReduceTransparency) private var opaque

    var body: some View {
        ZStack {
            if !opaque { Rectangle().fill(.regularMaterial) }
            if scheme == .dark {
                Color(red: 0.06, green: 0.15, blue: 0.31).opacity(opaque ? 1 : 0.87)
            } else {
                Color(red: 0.78, green: 0.89, blue: 1).opacity(opaque ? 1 : 0.74)
            }
        }
        .ignoresSafeArea()
    }
}

struct ConsolePage<Actions: View, Content: View>: View {
    @Environment(AppModel.self) private var model
    let title: String
    let back: (() -> Void)?
    @ViewBuilder let actions: () -> Actions
    @ViewBuilder let content: () -> Content

    init(_ title: String, back: (() -> Void)? = nil,
         @ViewBuilder _ actions: @escaping () -> Actions, @ViewBuilder content: @escaping () -> Content) {
        self.title = title
        self.back = back
        self.actions = actions
        self.content = content
    }

    var body: some View {
        VStack(spacing: 0) {
            HStack(spacing: 12) {
                if !model.sidebarVisible {
                    Button("展开侧边栏", systemImage: "sidebar.left") { model.sidebarVisible = true }
                        .labelStyle(.iconOnly)
                        .buttonStyle(.borderless)
                        .help("展开侧边栏")
                        .padding(.leading, 70)
                }
                if let back {
                    Button("返回", systemImage: "chevron.left", action: back)
                        .labelStyle(.iconOnly)
                        .buttonBorderShape(.circle)
                        .help("返回")
                        .disabled(!model.canNavigate)
                }
                Text(title)
                    .font(.system(size: 20, weight: .bold))
                    .accessibilityAddTraits(.isHeader)
                    .fixedSize()
                Spacer(minLength: 4)
                actions()
            }
            .padding(.horizontal, 20)
            .frame(minHeight: 56)
            Divider()
            content()
                .frame(maxWidth: 960, maxHeight: .infinity, alignment: .top)
                .padding(20)
                .frame(maxWidth: .infinity)
        }
    }
}

extension ConsolePage where Actions == EmptyView {
    init(_ title: String, back: (() -> Void)? = nil, @ViewBuilder content: @escaping () -> Content) {
        self.init(title, back: back, { EmptyView() }, content: content)
    }
}
