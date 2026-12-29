import SwiftUI

struct NetworkSettings: View {
    @Binding var policies: [String: RoutePolicy]

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            FormCaption("按网络调整")
            GroupCard {
                ForEach(NetworkCategory.allCases, id: \.self) { network in
                    if network != .wifi { Divider().padding(.horizontal, 12) }
                    SettingRow(title: network.title) {
                        Spacer()
                        Picker(network.title, selection: $policies[network.rawValue]) {
                            Text("使用上面的偏好").tag(Optional<RoutePolicy>.none)
                            ForEach(RoutePolicy.allCases, id: \.self) { policy in
                                Text(policy.title).tag(Optional(policy))
                            }
                        }
                        .labelsHidden()
                        .fixedSize()
                    }
                }
            }
            FieldNote("手动选定线路时始终使用该线路。高成本网络由系统识别，可能包括手机热点。")
        }
    }
}
