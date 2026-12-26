import SwiftUI

extension Bundle {
    // SwiftPM 可执行文件旁的资源包与独立 .app 的 Contents/Resources 布局不同。
    static let tunnelAssets = Bundle.main.url(forResource: "TwinFerry_TwinFerry", withExtension: "bundle")
        .flatMap(Bundle.init(url:)) ?? .module
}

enum Artwork: String, CaseIterable {
    case laptop, mini, cloud, globe, links, ethernet, arches

    /// 插画保留完整透明边缘；按可见框而非整张画布对齐各节点。
    var bounds: CGRect {
        switch self {
        case .laptop: CGRect(x: 115, y: 95, width: 1306, height: 854)
        case .cloud: CGRect(x: 120, y: 130, width: 1292, height: 784)
        case .mini: CGRect(x: 123, y: 147, width: 1528, height: 596)
        case .globe: CGRect(x: 309, y: 48, width: 915, height: 929)
        case .links: CGRect(x: 302, y: 78, width: 951, height: 892)
        case .ethernet: CGRect(x: 330, y: 85, width: 873, height: 859)
        case .arches: CGRect(x: 177, y: 67, width: 1169, height: 863)
        }
    }

    var canvas: CGSize {
        self == .mini ? CGSize(width: 1774, height: 887) : CGSize(width: 1536, height: 1024)
    }
}

struct TunnelArt: View {
    let source: Artwork
    let width: CGFloat
    let height: CGFloat

    init(_ source: Artwork, width: CGFloat, height: CGFloat) {
        self.source = source
        self.width = width
        self.height = height
    }

    var body: some View {
        let bounds = source.bounds
        let canvas = source.canvas
        let scale = min(width / bounds.width, height / bounds.height)
        Image(nsImage: Bundle.tunnelAssets.image(forResource: source.rawValue)!)
            .resizable()
            .interpolation(.high)
            .frame(width: canvas.width * scale, height: canvas.height * scale)
            .offset(x: (canvas.width / 2 - bounds.midX) * scale, y: (canvas.height / 2 - bounds.midY) * scale)
            .frame(width: width, height: height)
            .allowsHitTesting(false)
            .accessibilityHidden(true)
    }
}

struct BrandIcon: View {
    let size: CGFloat

    var body: some View {
        Image(nsImage: Bundle.tunnelAssets.image(forResource: "AppIcon")!)
            .resizable()
            .interpolation(.high)
            .frame(width: size, height: size)
            .clipShape(.rect(cornerRadius: size * 0.22, style: .continuous))
            .accessibilityHidden(true)
    }
}

extension Transport {
    var symbol: String {
        switch self {
        case .cloudflare: "cloud"
        case .uu: "link"
        case .tcp: "network"
        }
    }

    var artwork: Artwork {
        switch self {
        case .cloudflare: .cloud
        case .uu: .links
        case .tcp: .ethernet
        }
    }
}
