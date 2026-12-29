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
        case newEndpoint, newRoute(String), route(String)
    }

    @Environment(AppModel.self) private var model
    @FocusState private var focus: Focus?

    private var config: Configuration { model.config }

    var body: some View {
        ConsolePage("出口与线路") {
            Button("新建出口", systemImage: "plus") { model.editor = .endpoint(Endpoint()) }
                .foregroundStyle(Palette.accent)
                .controlSize(.large)
                .focused($focus, equals: .newEndpoint)
                .disabled(!model.canEdit)
        } content: {
            ScrollViewReader { reader in
                ScrollView {
                    VStack(alignment: .leading, spacing: 24) {
                        if let review = model.record.restoreReview {
                            RestoreChecklist(review: review)
                        }
                        if config.endpoints.isEmpty {
                            ContentUnavailableView {
                                Label("尚未配置出口", systemImage: "desktopcomputer")
                            } description: {
                                Text("先配置出口身份，再添加通往它的线路。没有出口时也可以使用本机直连。")
                            }
                            .frame(minHeight: 240)
                        }
                        ForEach(config.endpoints) { endpoint in
                            section(endpoint, routes: config.routes(of: endpoint.id)).id(endpoint.id)
                        }
                        RouteAddressView()
                    }
                }
                .onAppear { if let id = model.browsedEndpointID { reader.scrollTo(id, anchor: .top) } }
            }
            .onChange(of: config.routes) { old, new in
                // 删除后把键盘焦点移到相邻的线路，不替用户选用另一条。
                guard let missing = old.firstIndex(where: { route in !new.contains { $0.id == route.id } }) else { return }
                let endpointID = old[missing].endpointID
                guard config.endpoints.contains(where: { $0.id == endpointID }) else {
                    focus = .newEndpoint
                    return
                }
                let before = old.prefix(missing).count { $0.endpointID == endpointID }
                let rest = new.filter { $0.endpointID == endpointID }
                focus = rest.isEmpty ? .newRoute(endpointID) : .route(rest[min(before, rest.count - 1)].id)
            }
        }
    }

    private func section(_ endpoint: Endpoint, routes: [Route]) -> some View {
        VStack(alignment: .leading, spacing: 10) {
            header(endpoint, routes: routes)
            GroupCard {
                if routes.isEmpty {
                    Text("还没有线路。使用「添加线路」选择连接此出口的方式。")
                        .foregroundStyle(Palette.secondary)
                        .padding(16)
                } else {
                    ForEach(routes) { route in
                        if route.id != routes.first?.id { Divider() }
                        row(route, among: routes)
                    }
                }
            }
            .clipShape(.rect(cornerRadius: 12))
        }
    }

    private func header(_ endpoint: Endpoint, routes: [Route]) -> some View {
        let automatic = Outbound.automatic(endpointID: endpoint.id)
        let references = config.policy.rules.count { rule in
            rule.endpointID == endpoint.id || routes.contains { $0.id == rule.routeID }
        }
        return HStack(spacing: 12) {
            VStack(alignment: .leading, spacing: 3) {
                Text(endpoint.name).font(.title3.bold()).accessibilityAddTraits(.isHeader)
                Text([endpoint.serverName, references > 0 ? "\(references) 条规则使用" : nil]
                    .compactMap { $0 }.joined(separator: " · "))
                    .foregroundStyle(Palette.secondary)
                if let problem = endpoint.errors.sorted(by: { $0.key < $1.key }).first?.value {
                    Label(problem, systemImage: "exclamationmark.triangle").foregroundStyle(Palette.warning)
                }
            }
            .lineLimit(1)
            .truncationMode(.middle)
            .help("\(endpoint.name) · \(endpoint.serverName)")
            Spacer(minLength: 0)
            if config.outbound == automatic {
                Label("自动选路中", systemImage: "checkmark.circle").fixedSize()
            } else if !routes.isEmpty {
                Button("自动选路") { model.choose(automatic) }
                    .disabled(!model.canChoose)
                    .help("在此出口的线路之间自动选择")
                    .accessibilityLabel("使用 \(endpoint.name)，自动选路")
            }
            Button("添加线路", systemImage: "plus") { model.editor = .route(Route(endpointID: endpoint.id)) }
                .focused($focus, equals: .newRoute(endpoint.id))
                .disabled(!model.canEdit)
                .accessibilityLabel("为 \(endpoint.name) 添加线路")
            Menu {
                Button("编辑出口…", systemImage: "pencil") { model.editor = .endpoint(endpoint) }
                Divider()
                Button("删除出口…", systemImage: "trash", role: .destructive) { model.deleteEndpoint(endpoint) }
            } label: {
                Image(systemName: "ellipsis").frame(width: 28, height: 28)
            }
            .menuStyle(.borderlessButton)
            .menuIndicator(.hidden)
            .fixedSize()
            .disabled(!model.canEdit)
            .accessibilityLabel("\(endpoint.name) 的更多操作")
        }
        .padding(.horizontal, 4)
    }

    private func row(_ route: Route, among routes: [Route]) -> some View {
        let outbound = Outbound.route(id: route.id)
        let selected = config.outbound == outbound
        let status = model.status(of: route)
        return HStack(spacing: 16) {
            TransportMark(kind: route.transport, compact: true)
                .frame(width: 64)
                .accessibilityHidden(true)
            Divider().frame(height: 40)
            VStack(alignment: .leading, spacing: 4) {
                Text(route.name).font(.headline)
                Text("\(route.transport.title) · \(route.address)").foregroundStyle(Palette.secondary).monospacedDigit()
                OutboundStatusLabel(status: status)
            }
            .lineLimit(1)
            .truncationMode(.middle)
            .help("\(route.name) · \(route.transport.title) · \(route.address)")
            Spacer(minLength: 0)
            Button("检查") { model.checkRoute(route) }
                .disabled(!model.canCheckRoutes || status.level == .progress)
                .help(model.canCheckRoutes ? "核对出口身份并完成认证，不访问任何目标" : "启动代理后可以检查线路")
                .accessibilityLabel("检查线路 \(route.name)")
            if selected {
                Label("使用中", systemImage: "checkmark.circle").foregroundStyle(Palette.text).fixedSize()
            } else {
                Button("使用") { model.choose(outbound) }
                    .disabled(!model.canChoose)
                    .accessibilityLabel("使用线路 \(route.name) · \(route.address)")
            }
            Menu {
                Button("编辑线路…", systemImage: "pencil") { model.editor = .route(route) }
                Divider()
                Button("删除线路…", systemImage: "trash", role: .destructive) { model.deleteRoute(route) }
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
