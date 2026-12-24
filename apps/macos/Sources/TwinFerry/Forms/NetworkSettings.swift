import SwiftUI

struct NetworkSettings: View {
    @Environment(AppModel.self) private var model
    @Binding var policies: [String: RoutePolicy]

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            FormCaption("按网络选择线路策略")
            GroupCard {
                ForEach(NetworkCategory.allCases, id: \.self) { network in
                    if network != .wifi { Divider().padding(.horizontal, 12) }
                    SettingRow(title: network.title) {
                        Spacer()
                        Picker(network.title, selection: $policies[network.rawValue]) {
                            Text("使用默认值").tag(Optional<RoutePolicy>.none)
                            ForEach(RoutePolicy.allCases, id: \.self) { policy in
                                Text(policy.title).tag(Optional(policy))
                            }
                        }
                        .labelsHidden()
                        .fixedSize()
                    }
                }
            }
            FieldNote("默认值为“\(model.config.routePolicy.title)”。手动锁定时始终使用所选线路。高成本网络由系统识别，可能包括手机热点。")
        }
    }
}
