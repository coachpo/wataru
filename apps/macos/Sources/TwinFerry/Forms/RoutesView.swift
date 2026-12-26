import SwiftUI

struct RoutesView: View {
    @Environment(AppModel.self) private var model

    var body: some View {
        switch model.editor {
        case .route(let route):
            RouteEditor(route).id(route.id)
        case .endpoint(let endpoint):
            EndpointEditor(endpoint).id(endpoint.id)
        case nil:
            RouteList()
        }
    }
}

private struct RouteList: View {
    private enum Focus: Hashable {
        case newRoute, newEndpoint, route(String)
    }

    @Environment(AppModel.self) private var model
    @FocusState private var focus: Focus?

    private var endpoint: Endpoint? {
        model.config.endpoints.first { $0.id == model.browsedEndpointID }
            ?? model.config.selectedEndpoint
            ?? model.config.endpoints.first
    }

    private var routes: [Route] {
        model.config.routes.filter { $0.endpointID == endpoint?.id }
    }

    var body: some View {
        ConsolePage("出口与线路") {
            if let endpoint {
                Button("添加线路", systemImage: "plus") {
                    model.editor = .route(Route(endpointID: endpoint.id))
                }
                .foregroundStyle(Palette.accent)
                .controlSize(.large)
                .focused($focus, equals: .newRoute)
                .disabled(!model.canEdit)
            }
        } content: {
            ScrollView {
                VStack(alignment: .leading, spacing: 24) {
                    if let review = model.record.restoreReview {
                        RestoreChecklist(review: review)
                    }
                    if let endpoint {
                        endpointHeader(endpoint)
                        Divider()
                        RoutePolicyPicker()
                        routeGroup
                    } else {
                        ContentUnavailableView {
                            Label("尚未配置出口", systemImage: "desktopcomputer")
                        } description: {
                            Text("先配置出口身份，再添加指向此出口的转发线路。")
                        } actions: {
                            Button("新建出口") { model.editor = .endpoint(Endpoint()) }
                                .buttonStyle(.borderedProminent)
                                .controlSize(.large)
                                .focused($focus, equals: .newEndpoint)
                                .disabled(!model.canEdit)
                        }
                        .frame(minHeight: 240)
                    }
                    RouteAddressView()
                }
            }
            .onChange(of: routes.map(\.id)) { old, new in
                guard let missing = old.firstIndex(where: { id in
                    !model.config.routes.contains { $0.id == id }
                }) else { return }
                // 删除仅移动键盘焦点，不替用户选用另一条线路。
                if new.isEmpty {
                    focus = endpoint == nil ? .newEndpoint : .newRoute
                } else {
                    focus = .route(new[min(missing, new.count - 1)])
                }
            }
        }
    }

    private func endpointHeader(_ endpoint: Endpoint) -> some View {
        HStack(spacing: 16) {
            TunnelArt(.mini, width: 116, height: 56).accessibilityHidden(true)
            Divider().frame(height: 48)
            VStack(alignment: .leading, spacing: 4) {
                Menu {
                    ForEach(model.config.endpoints) { item in
                        Button {
                            if item.id != endpoint.id { model.formErrors = [:] }
                            model.browsedEndpointID = item.id
                        } label: {
                            if item.id == endpoint.id {
                                Label("\(item.name) · \(item.serverName)", systemImage: "checkmark")
                            } else {
                                Text("\(item.name) · \(item.serverName)")
                            }
                        }
                    }
                    Divider()
                    Button("新建出口…", systemImage: "plus") { model.editor = .endpoint(Endpoint()) }
                        .disabled(!model.canEdit)
                } label: {
                    Text(endpoint.name)
                        .font(.title2.bold())
                        .lineLimit(1)
                        .truncationMode(.middle)
                }
                .menuStyle(.borderlessButton)
                .help("浏览或新建出口")
                Text(endpoint.serverName)
                    .foregroundStyle(Palette.secondary)
                    .lineLimit(1)
                    .truncationMode(.middle)
                    .help(endpoint.serverName)
            }
            Spacer(minLength: 0)
            Button("编辑出口") { model.editor = .endpoint(endpoint) }
                .controlSize(.large)
                .disabled(!model.canEdit)
            if routes.isEmpty {
                Button("删除出口", systemImage: "trash", role: .destructive) {
                    model.deleteEndpoint(endpoint)
                }
                .labelStyle(.iconOnly)
                .controlSize(.large)
                .help("删除未使用的出口")
                .disabled(!model.canEdit)
            }
        }
        .padding(.horizontal, 8)
    }

    private var routeGroup: some View {
        VStack(alignment: .leading, spacing: 12) {
            FormCaption("转发线路")
            GroupCard {
                if routes.isEmpty {
                    ContentUnavailableView {
                        Label("暂无线路", systemImage: "arrow.triangle.branch")
                    } description: {
                        Text("使用右上角的「添加线路」选择连接此出口的方式。")
                    }
                } else {
                    ForEach(routes) { route in
                        if route.id != routes.first?.id { Divider() }
                        row(route)
                    }
                }
            }
            .clipShape(.rect(cornerRadius: 12))
            if !routes.isEmpty {
                if model.visibleState == .listening {
                    FieldNote("切换线路会中断当前连接。")
                } else if model.visibleState == .absent {
                    FieldNote("选定线路后，启动本地服务即可使用。")
                }
            }
        }
    }

    private func row(_ route: Route) -> some View {
        let selected = model.config.selectedRouteID == route.id
        let live = model.visibleState == .listening && model.snapshot.routeID == route.id && selected
        let address = route.address
        return HStack(spacing: 16) {
            TransportMark(kind: route.transport, compact: true)
                .frame(width: 64)
                .accessibilityHidden(true)
            Divider().frame(height: 40)
            VStack(alignment: .leading, spacing: 4) {
                Text(route.name).font(.headline)
                Text("\(route.transport.title) · \(address)").foregroundStyle(Palette.secondary).monospacedDigit()
                RouteHealthView(route: route)
            }
            .lineLimit(1)
            .truncationMode(.middle)
            .help("\(route.name) · \(route.transport.title) · \(address)")
            Spacer(minLength: 0)
            if selected {
                Label(live && model.config.routePolicy == .locked ? "已锁定" : "已选", systemImage: "checkmark.circle")
                    .foregroundStyle(Palette.text)
                    .fixedSize()
            } else {
                Button(model.visibleState == .listening ? "切换" : "选用") {
                    model.selectRoute(route)
                }
                .controlSize(.large)
                .disabled(!model.canEdit)
                .accessibilityLabel("选用线路 \(route.name) · \(address)")
            }
            Divider().frame(height: 28)
            Menu {
                Button("编辑线路…", systemImage: "pencil") { model.editor = .route(route) }
                Divider()
                Button("删除线路…", systemImage: "trash", role: .destructive) { model.deleteRoute(route) }
                    .disabled(route.id == model.snapshot.routeID && model.visibleState != .absent)
            } label: {
                Image(systemName: "ellipsis").frame(width: 28, height: 28)
            }
            .menuStyle(.borderlessButton)
            .menuIndicator(.hidden)
            .fixedSize()
            .disabled(!model.canEdit)
            .focused($focus, equals: .route(route.id))
            .accessibilityLabel("\(route.name) 的更多操作")
            .onMoveCommand { direction in
                guard direction == .up || direction == .down,
                      let index = routes.firstIndex(where: { $0.id == route.id }) else { return }
                let next = index + (direction == .up ? -1 : 1)
                if routes.indices.contains(next) { focus = .route(routes[next].id) }
            }
        }
        .padding(.vertical, 10)
        .frame(minHeight: 72)
        .padding(.horizontal, 16)
        .background(selected ? Palette.select : Color.clear)
    }
}

struct RouteAddressView: View {
    @Environment(AppModel.self) private var model

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            FormCaption(model.serviceConfig.proxy.isFixed ? "TCP 映射" : "应用代理")
            GroupCard {
                SettingRow(title: model.visibleState == .absent ? "配置地址，未监听" : "本地地址") {
                    HStack(spacing: 10) {
                        Spacer(minLength: 0)
                        Text(model.entryAddress ?? "—")
                            .monospacedDigit()
                            .lineLimit(1)
                            .truncationMode(.middle)
                            .foregroundStyle(Palette.secondary)
                        Button { model.copyProxy(.address) } label: {
                            Image(systemName: "doc.on.doc").frame(width: 28, height: 28)
                        }
                        .buttonStyle(.plain)
                        .foregroundStyle(Palette.accent)
                        .disabled(model.address == nil)
                        .help("复制\(model.serviceConfig.proxy.addressLabel)")
                        .accessibilityLabel("复制\(model.serviceConfig.proxy.addressLabel)")
                    }
                }
            }
        }
    }
}
