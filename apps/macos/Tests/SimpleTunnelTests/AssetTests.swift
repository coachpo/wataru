import AppKit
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
