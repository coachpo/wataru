import SwiftUI

struct CaptureStatus: View {
    @Environment(AppModel.self) private var model

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            Label(model.capture.statusText, systemImage: "network")
                .font(.callout)
                .foregroundStyle(Palette.secondary)
                .fixedSize(horizontal: false, vertical: true)
            if let message = model.capture.issue {
                FieldNote(message, warning: true)
                Button(model.snapshot.state == .absent ? "重试恢复网络设置" : "重试接管", action: model.retryCapture)
                    .disabled(!model.canEdit || model.capture.busy)
            }
        }
        .frame(maxWidth: .infinity, alignment: .leading)
    }
}
