import SwiftUI

struct SetupSidebar: View {
    @Environment(\.colorScheme) private var scheme
    let current: SetupStep
    let back: (SetupStep) -> Void

    var body: some View {
        VStack(alignment: .leading, spacing: 20) {
            HStack(spacing: 8) {
                BrandIcon(size: 48)
                Text("Simple Tunnel")
                    .font(.system(size: 16, weight: .semibold))
                    .lineLimit(1)
                    .minimumScaleFactor(0.8)
            }
            .padding(.leading, 14)
            .padding(.trailing, 8)
            VStack(spacing: 4) {
                ForEach(SetupStep.allCases, id: \.self) { step in
                    if step.rawValue < current.rawValue {
                        Button { back(step) } label: { row(step) }
                            .buttonStyle(.plain)
                            .accessibilityLabel("已完成，返回\(step.title)")
                    } else {
                        row(step)
                            .accessibilityLabel("第 \(step.rawValue) 步，\(step.title)")
                            .accessibilityAddTraits(step == current ? .isSelected : [])
                    }
                }
            }
            .padding(.horizontal, 8)
            Spacer()
        }
        .padding(.top, 52)
        .frame(width: 190)
        .background(SidebarSurface())
    }

    private func row(_ step: SetupStep) -> some View {
        let active = step == current
        let complete = step.rawValue < current.rawValue
        return HStack(spacing: 12) {
            ZStack {
                if complete {
                    Image(systemName: "checkmark.circle")
                        .font(.system(size: 22))
                        .foregroundStyle(Palette.positive)
                } else {
                    if active { Circle().fill(Palette.button) }
                    else { Circle().strokeBorder(Palette.field, lineWidth: 1.3) }
                    Text("\(step.rawValue)")
                        .font(.body.weight(.medium))
                        .foregroundStyle(active ? Color.white : Palette.secondary)
                }
            }
            .frame(width: 23, height: 23)
            .overlay(alignment: .top) {
                if step != .verification {
                    Rectangle()
                        .fill(complete ? Palette.positive : Palette.field)
                        .frame(width: 1, height: 16)
                        .offset(y: 25)
                }
            }
            Text(step.title)
                .font(.system(size: 15, weight: active ? .semibold : .regular))
        }
        .padding(.horizontal, 12)
        .frame(maxWidth: .infinity, minHeight: 40, alignment: .leading)
        .background(active ? (scheme == .dark ? Palette.select : Palette.accent.opacity(0.13)) : .clear,
                    in: .rect(cornerRadius: 8))
        .contentShape(.rect)
        .accessibilityElement(children: .combine)
    }
}

struct SetupHeading: View {
    let title: String
    let subtitle: String
    @ScaledMetric(relativeTo: .title) private var titleSize: CGFloat = 28

    var body: some View {
        VStack(spacing: 8) {
            Text(title)
                .font(.system(size: titleSize, weight: .bold))
                .accessibilityAddTraits(.isHeader)
            Text(subtitle)
                .font(.system(size: 16))
                .foregroundStyle(Palette.secondary)
                .lineLimit(2)
                .truncationMode(.middle)
                .help(subtitle)
        }
        .multilineTextAlignment(.center)
    }
}

struct SetupPathArt: View {
    let compact: Bool

    var body: some View {
        HStack(spacing: 4) {
            TunnelArt(.laptop, width: 156, height: compact ? 80 : 102)
            link
            TunnelArt(.arches, width: 116, height: compact ? 80 : 86)
            link
            TunnelArt(.mini, width: 156, height: 61)
        }
        .frame(maxWidth: compact ? 500 : 550)
        .accessibilityHidden(true)
    }

    private var link: some View {
        GeometryReader { bounds in
            Path { path in
                path.move(to: .zero)
                path.addLine(to: CGPoint(x: bounds.size.width, y: 0))
            }
            .stroke(Palette.accent, style: StrokeStyle(lineWidth: 1.25, dash: [4, 4]))
        }
        .frame(height: 1)
    }
}
