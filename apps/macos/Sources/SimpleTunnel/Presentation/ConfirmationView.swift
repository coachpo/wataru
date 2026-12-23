import SwiftUI

struct ConfirmationView: View {
    @Environment(AppModel.self) private var model
    @Environment(\.accessibilityReduceTransparency) private var opaque
    @FocusState private var focused: Bool
    let prompt: Confirmation

    private var quit: Bool { prompt.alternative != nil }

    var body: some View {
        ZStack {
            Color.black.opacity(0.23).ignoresSafeArea()
            VStack(spacing: 16) {
                BrandIcon(size: 68)
                    .overlay(alignment: .bottomTrailing) {
                        Image(systemName: prompt.symbol)
                            .font(.system(size: 13, weight: .semibold))
                            .foregroundStyle(prompt.destructive ? Palette.failure : Palette.accent)
                            .frame(width: 26, height: 26)
                            .background(Palette.group, in: Circle())
                            .shadow(color: .black.opacity(0.15), radius: 3)
                            .offset(x: 6, y: 4)
                            .accessibilityHidden(true)
                    }
                ViewThatFits(in: .vertical) {
                    explanation
                    ScrollView { explanation }
                }
                if quit {
                    if model.config.preferences.keepRunningOnQuit || model.snapshot.state == .unknown {
                        accept
                        alternative
                    } else {
                        alternative
                        accept
                    }
                    cancel
                } else {
                    HStack(spacing: 12) { cancel; accept }
                }
            }
            .controlSize(.large)
            .padding(24)
            .frame(width: quit ? 348 : 380)
            .background {
                if opaque { Palette.group }
                else { Rectangle().fill(.thickMaterial) }
            }
            .clipShape(.rect(cornerRadius: 22))
            .overlay { RoundedRectangle(cornerRadius: 22).strokeBorder(Palette.stroke) }
            .shadow(color: .black.opacity(0.22), radius: 22, y: 8)
            .accessibilityAddTraits(.isModal)
            .onAppear { focused = true }
            .padding(.vertical, 28)
        }
    }

    private var explanation: some View {
        VStack(spacing: 8) {
            Text(prompt.title)
                .font(.system(size: 20, weight: .bold))
                .accessibilityAddTraits(.isHeader)
            Text(prompt.detail)
                .font(.system(size: 14))
                .foregroundStyle(Palette.secondary)
        }
        .multilineTextAlignment(.center)
        .fixedSize(horizontal: false, vertical: true)
    }

    private var accept: some View {
        Button {
            model.confirmation = nil
            prompt.perform()
        } label: {
            Text(prompt.action).frame(maxWidth: .infinity)
        }
        .buttonStyle(.borderedProminent)
        .tint(prompt.destructive ? .red : Palette.button)
    }

    private var alternative: some View {
        Button {
            model.confirmation = nil
            prompt.alternativeAction?()
        } label: {
            Text(prompt.alternative ?? "")
                .foregroundStyle(model.snapshot.state == .unknown ? Palette.text : Palette.failure)
                .frame(maxWidth: .infinity)
        }
    }

    private var cancel: some View {
        Button { model.confirmation = nil } label: { Text(prompt.cancel).frame(maxWidth: .infinity) }
            .focused($focused)
            .keyboardShortcut(.cancelAction)
    }
}
