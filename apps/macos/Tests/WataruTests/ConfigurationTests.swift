import Foundation
import Testing
@testable import Wataru

struct ConfigurationTests {
    private func configured() -> Configuration {
        let endpoint = Endpoint(name: "测试出口", serverName: "exit.test", tokenFile: "/fixture/test.token")
        var config = Configuration()
        config.upsert(endpoint)
        config.upsert(Route(name: "测试线路", endpointID: endpoint.id, dialPort: "57725"))
        return config
    }

    @Test func launchUsesOnlyOperationalFields() throws {
        var config = configured()
        config.routePolicy = .locked
        let initial = try #require(config.launchConfig)
        #expect(initial.configuration.version == 2)
        #expect(initial.route?.dialHost == "127.0.0.1" && initial.selection.policy == .locked)
        #expect(initial.endpoint?.serverName == "exit.test" && initial.endpoint?.caFile == nil)
        #expect(initial.inbound.connectTimeoutMs == 15_000)
        #expect(initial.inbound.heartbeatTimeoutMs == 90_000)
        #expect(initial.inbound.stallTimeoutMs == 300_000)
        #expect(initial.inbound.maxConnections == 1024)
        let operational = config.operational
        config.routes[0].name = "新名称"
        config.endpoints[0].name = "新出口名"
        config.preferences.showMenuBar.toggle()
        config.probes.connect.url = "https://example.test/"
        #expect(config.launchConfig == initial && config.operational == operational)
        // 闲置线路也完整交给内核，由它判断会不会用到。
        config.upsert(Route(name: "另一条线路", endpointID: config.endpoints[0].id, transport: .uu))
        let unfinished = try #require(config.launchConfig)
        #expect(unfinished.configuration.routes.count == 2 && unfinished.route == initial.route)
        #expect(config.operational != operational)
        config.endpoints[0].caFile = "/fixture/ca.pem"
        #expect(config.launchConfig?.endpoint?.caFile == "/fixture/ca.pem")
        config.limits.maxConnections = "0"
        config.proxy.listenPort = "0"
        #expect(config.launchConfig?.inbound.maxConnections == 0)
        #expect(config.launchConfig?.inbound.listenPort == 0)
    }

    @Test func timeoutBoundariesAndPreciseDecimalConversion() {
        for value in ["", "0", "0.000", ".5", "1.", "12.3.4", "1.0001", "1e2", "+2", " 2", "3s", "2147483.648"] {
            #expect(Limits.milliseconds(value) == nil)
        }
        #expect(Limits.milliseconds("0.001") == 1)
        #expect(Limits.milliseconds("1.001") == 1001)
        #expect(Limits.milliseconds("0.4") == 400)
        #expect(Limits.milliseconds("1.09") == 1090)
        #expect(Limits.milliseconds("2147483.647") == 2_147_483_647)
        var config = configured()
        config.limits.maxConnections = "9007199254740991"
        #expect(config.launchConfig?.inbound.maxConnections == 9_007_199_254_740_991)
        config.limits.maxConnections = "9007199254740992"
        #expect(config.launchConfig == nil)
    }

    @Test func fixedEntryLaunchConfigIsIndependentOfTransport() throws {
        let proxySettings = Data(#"{"listenHost":"127.0.0.1","listenPort":"18080"}"#.utf8)
        var config = configured()
        config.proxy = try JSONDecoder().decode(ProxyConfig.self, from: proxySettings)
        for transport in [Transport.cloudflare, .tcp] {
            config.routes[0].transport = transport
            config.routes[0].hostname = "edge.example.test"
            let proxy = try #require(config.launchConfig)
            #expect(proxy.inbound.fixedTarget == nil)
            // 同一个回环地址在出口和入口并不指向同一台机器。
            config.proxy.fixedTarget = "127.0.0.1:18080"
            let fixed = try #require(config.launchConfig)
            #expect(fixed != proxy)
            #expect(fixed.inbound.fixedTarget == "127.0.0.1:18080")
            #expect(fixed.route == proxy.route && fixed.endpoint == proxy.endpoint)
            #expect(try JSONDecoder().decode(Configuration.self, from: JSONEncoder().encode(config)) == config)
            config.proxy.fixedTarget = nil
            #expect(config.launchConfig == proxy)
        }
    }

    @Test func managedRouteLaunchesByDeviceAndExitEndpointOnly() throws {
        var config = configured()
        config.routes[0].transport = .uu
        #expect(Set(config.errors.keys) == ["device"])
        #expect(config.launchConfig == nil)
        config.routes[0].uu = UUDestination(deviceID: "linux-1", deviceName: "书房 Linux")
        let managed = try #require(config.launchConfig)
        #expect(managed.route?.uu == .init(deviceID: "linux-1", exitHost: "127.0.0.1", exitPort: 57723))
        #expect(managed.route?.dialHost == nil && managed.route?.dialPort == nil)
        #expect(config.routes[0].address == "书房 Linux · 127.0.0.1:57723")

        // 名称和未使用的转发地址不改变运行参数。
        config.routes[0].uu?.deviceName = "新名称"
        config.routes[0].dialPort = "1"
        #expect(config.launchConfig == managed)
        // 出口端点在另一台设备上，与本地监听同端口也不冲突。
        config.proxy.listenPort = "57723"
        config.routes[0].dialPort = "57723"
        #expect(config.errors.isEmpty)

        for (host, port) in [("::1", "4443"), ("tls.internal", "57723")] {
            config.routes[0].uu?.host = host
            config.routes[0].uu?.port = port
            #expect(config.launchConfig?.route?.uu == .init(deviceID: "linux-1", exitHost: host, exitPort: Int(port)!))
        }
        let hostLimit = String(repeating: "端", count: 85)
        config.routes[0].uu?.host = hostLimit
        #expect(config.launchConfig?.route?.uu?.exitHost == hostLimit)
        for host in [hostLimit + "x", "fe80::a%lo0", "::ffff:127.0.0.1", "tls\u{FEFF}.internal"] {
            config.routes[0].uu?.host = host
            #expect(config.errors["exitHost"] != nil && config.launchConfig == nil)
        }
        config.routes[0].uu?.host = "tls.internal:57723"
        config.routes[0].uu?.port = "0"
        #expect(Set(config.errors.keys) == ["exitHost", "exitPort"])
        #expect(try JSONDecoder().decode(Configuration.self, from: JSONEncoder().encode(config)) == config)
    }

    @Test func fixedTargetsRequireExplicitSupportedAuthority() {
        var config = configured()
        let unicodeHost = String(repeating: "端", count: 85)
        for target in ["127.0.0.1:8080", "db.test:1", "[::1]:65535", "[2001:db8::f]:443", "\(unicodeHost):8080"] {
            config.proxy.fixedTarget = target
            #expect(config.launchConfig?.inbound.fixedTarget == target)
        }
        for target in ["", ":80", "test", "test:0", "test:001234", "test:65536", "test:+1", "test:１２",
                       "https://head.test:443", "user:p@db:80", "foo:80:90", "a b:80", "a\0b:80", "foo:80/",
                       "[db]:80", "::1:80", "[::1]", "[fe80::a%lo0]:80", "[::ffff:127.0.0.1]:80", "\(unicodeHost)x:80"] {
            config.proxy.fixedTarget = target
            #expect(config.errors["fixedTarget"] != nil, "误接受 \(target)")
            #expect(config.launchConfig == nil)
        }
    }

    @Test func deletingALineNeverPicksAnotherExit() throws {
        var config = configured()
        let first = try #require(config.selectedRoute)
        var other = first
        other.id = UUID().uuidString
        other.dialPort = "40512"
        config.upsert(other)
        // 自动选路时出口还有别的线路，继续使用这个出口。
        var automatic = config
        automatic.removeRoute(id: first.id)
        #expect(automatic.routes == [other] && automatic.outbound == .automatic(endpointID: first.endpointID))
        #expect(automatic.launchConfig?.route?.dialPort == 40512)
        // 明确选定的线路删除后没有去向，不能改用别的线路，也不能当作允许直连。
        config.choose(.route(id: first.id))
        config.removeRoute(id: first.id)
        #expect(config.selectedRouteID == nil && config.outbound == nil && !config.usesLocal)
        #expect(config.launchConfig == nil && config.errors["selectedRouteID"] != nil)
        config.choose(.route(id: other.id))
        #expect(config.launchConfig?.route?.dialPort == 40512)
        config.removeEndpoint(id: other.endpointID)
        #expect(config.endpoints.isEmpty && config.routes.isEmpty && config.outbound == nil)
    }

    @Test func localKeepsTheRemoteChoiceAndNeedsNoExit() throws {
        var empty = Configuration()
        #expect(empty.launchConfig == nil, "没有选择不等于允许直连")
        empty.choose(.local)
        let bare = try #require(empty.launchConfig)
        #expect(bare.selection.direct && bare.selection.routeID == nil && empty.activeRouteID == "")
        #expect(bare.configuration.endpoints.isEmpty && bare.configuration.routes.isEmpty)

        var config = configured()
        config.routePolicy = .preferUU
        let route = config.routes[0]
        config.choose(.route(id: route.id))
        #expect(config.outbound == .route(id: route.id) && config.preference == .preferUU)
        config.choose(.local)
        // 保留的出口有问题也不妨碍本机直连。
        config.endpoints[0].tokenFile = ""
        config.routes[0].dialPort = ""
        let local = try #require(config.launchConfig)
        #expect(local.selection.direct && local.selection.routeID == route.id && local.route?.dialPort == 0)
        #expect(config.remoteRoute == nil && config.selectedRoute?.id == route.id)
        #expect(try JSONDecoder().decode(Configuration.self, from: JSONEncoder().encode(config)) == config)
        config.choose(.automatic(endpointID: route.endpointID))
        #expect(!config.usesLocal && config.routePolicy == .preferUU && config.selectedRouteID == route.id)
        #expect(config.launchConfig == nil && config.errors["tokenFile"] != nil)
        config.preference = .automatic
        #expect(config.routePolicy == .automatic)
    }

    @Test func choosingAnotherExitNeverMixesIdentities() throws {
        var config = configured()
        let other = Endpoint(name: "书房 Mac", serverName: "mac.test", tokenFile: "/fixture/mac")
        config.upsert(other)
        config.choose(.automatic(endpointID: other.id))
        #expect(config.outbound == nil, "没有线路的出口不能使用，也不会留在原来的出口")
        let lan = Route(name: "局域网", endpointID: other.id, dialHost: "192.0.2.20", dialPort: "57723")
        config.upsert(lan)
        config.choose(.automatic(endpointID: other.id))
        #expect(config.outbound == .automatic(endpointID: other.id) && config.selectedRouteID == lan.id)
        #expect(config.launchConfig?.endpoint?.serverName == "mac.test")
        #expect(config.title(of: .route(id: lan.id)) == "书房 Mac · 局域网")
    }

    @Test func knownListenerAliasesAgreeWithPreflight() {
        let pairs = [
            ("localhost", "127.0.0.1"), ("127.0.0.1", "LOCALHOST."), ("localhost.", "::1"),
            ("::", "127.0.0.2"), ("0.0.0.0", "127.0.0.2"), ("::", "::1"),
            ("::ffff:7f00:1", "127.0.0.1"), ("127.0.0.1", "::ffff:0.0.0.0"), ("::1", "::"),
        ]
        for (host, dial) in pairs {
            let proxy = ProxyConfig(listenHost: host, listenPort: "40512")
            var route = Route(dialHost: dial, dialPort: "40512")
            #expect(proxy.conflicts(with: route), "\(host) → \(dial)")
            route.dialPort = "57725"
            #expect(!proxy.conflicts(with: route))
        }
        for (host, dial) in [("127.0.0.1", "::1"), ("127.0.0.1", "127.0.0.2"), ("::", "192.0.2.1")] {
            #expect(!ProxyConfig(listenHost: host).conflicts(with: Route(dialHost: dial, dialPort: "57724")))
        }
    }

    @Test func fieldErrorsAndSelfReference() {
        var config = configured()
        config.routes[0].dialPort = "57724"
        #expect(config.errors["dialPort"] != nil)
        config.routes[0].dialHost = "remote.test"
        #expect(config.errors.isEmpty)
        config.proxy.listenHost = "::1"
        config.routes[0].dialHost = "0:0:0:0:0:0:0:1"
        #expect(config.errors["dialPort"] != nil)
        #expect(config.proxy.isLoopback)
        config.proxy.listenHost = "0.0.0.0"
        config.routes[0].dialHost = "127.0.0.1"
        #expect(!config.proxy.isLoopback)
        #expect(config.errors["dialPort"] != nil)
        config.routes[0].dialPort = "0"
        config.routes[0].dialHost = "host.test:123"
        config.endpoints[0].tokenFile = ""
        config.endpoints[0].serverName = "https://exit.test"
        config.proxy.listenPort = "65536"
        config.runtime.corePath = "wataru-core"
        #expect(Set(config.errors.keys) == ["dialPort", "dialHost", "tokenFile", "serverName", "listenPort", "corePath"])
        #expect(config.launchConfig == nil)
    }

    private func withStore(_ body: (ConfigStore) throws -> Void) throws {
        let directory = FileManager.default.temporaryDirectory.appending(path: UUID().uuidString, directoryHint: .isDirectory)
        defer { try? FileManager.default.removeItem(at: directory) }
        try body(ConfigStore(directory: directory))
    }

    @Test @MainActor func copyUsesLoopbackOnlyForWildcardAddresses() throws {
        try withStore { store in
            _ = try store.save(ConfigRecord(current: configured()))
            let model = AppModel(store: store)
            for (host, expected) in [
                ("0.0.0.0", "127.0.0.1"), ("::", "[::1]"), ("0:0:0:0:0:0:0:0", "[::1]"),
                ("::ffff:0:0", "[::ffff:127.0.0.1]"), ("::ffff:0.0.0.0", "[::ffff:127.0.0.1]"),
                ("::ffff:192.0.2.1", "[::ffff:192.0.2.1]"), ("2001:db8::1", "[2001:db8::1]"),
                ("entry.test", "entry.test"),
            ] {
                model.record.current.proxy = ProxyConfig(listenHost: host)
                model.snapshot = ServiceSnapshot(state: .absent)
                #expect(model.copyValue(.http) == "http://\(expected):57724", "配置地址：\(host)")
                model.record.current.proxy = ProxyConfig(listenPort: "0", fixedTarget: "db.test:80")
                model.snapshot = ServiceSnapshot(state: .listening, boundAddress: host, boundPort: 49178)
                #expect(model.copyValue(.address) == "\(expected):49178", "实际监听：\(host)")
                #expect(model.copyValue(.http) == nil)
            }
        }
    }

    @Test func restartCandidatesAndDraftSurviveReopen() throws {
        try withStore { store in
            var record = try store.load()
            #expect(record.version == nil)
            let original = configured()
            var candidate = original
            candidate.limits.connectSeconds = "24"
            record.current = original
            record.configRevision = "old"
            record.pending = PendingChange(
                requestID: "change", supervisorID: "active", phase: .stopping,
                configRevision: "new", config: candidate
            )
            record.wizard = WizardDraft(step: 2)
            let saved = try store.save(record)
            let reopened = try ConfigStore(directory: store.directory).load()
            #expect(reopened == saved)
            #expect(reopened.current.limits.connectSeconds == "15")
            #expect(reopened.pending?.config.limits.connectSeconds == "24")
            #expect(reopened.current.runtime == RuntimeConfig())
            #expect(reopened.pending?.config.runtime == RuntimeConfig())
            #expect(reopened.wizard?.endpoint.id == reopened.wizard?.route.endpointID)
        }
    }

    @Test(arguments: [false, true])
    func savedMappingsSurvivePendingChangesAndRollback(additional: Bool) throws {
        try withStore { base in
            let store = additional ? base.child(id: UUID()) : base
            let selected = additional ? "c" : "u"
            let other = additional ? "u" : "c"
            let draftRoute = additional ? RouteJSON.cloudflareMapping : RouteJSON.uuMapping
            let raw = Data("""
            {"version":"disk","entryName":"原入口","configRevision":"active",
             "current":\(RouteJSON.config(selected: selected, port: "54001")),
             "previous":\(RouteJSON.config(selected: other, port: "54002", seconds: "45")),
             "pending":{"requestID":"change","supervisorID":"s","phase":"starting","configRevision":"new",
               "wizardCheck":true,"config":\(RouteJSON.config(selected: selected, port: "54500", seconds: "28"))},
             "wizard":\(RouteJSON.wizard(draftRoute, fixedProxy: true))}
            """.utf8)
            try FileManager.default.createDirectory(at: store.directory, withIntermediateDirectories: true)
            let path = store.directory.appending(path: "config.json")
            try raw.write(to: path)
            let loaded = try store.load()
            #expect(try Data(contentsOf: path) == raw)
            #expect(loaded.version == "disk" && loaded.configRevision == "active")
            #expect(loaded.entryName == "原入口")
            let pending = try #require(loaded.pending)
            let previous = try #require(loaded.previous)
            #expect(pending.requestID == "change" && pending.supervisorID == "s" && pending.wizardCheck)
            #expect(pending.configRevision == "new" && pending.phase == .starting)
            #expect(loaded.wizard?.route == pending.config.selectedRoute)
            #expect(loaded.wizard?.usesFixedProxy(in: Configuration()) == true)
            let configs = [loaded.current, previous, pending.config]
            #expect(configs.compactMap(\.selectedRouteID) == [selected, other, selected])
            #expect(configs.map(\.proxy.listenPort) == ["54001", "54002", "54500"])
            #expect(configs.map(\.limits.connectSeconds) == ["16.125", "45", "28"])
            for config in configs {
                #expect(config.routes.map(\.id) == ["u", "c", "t", "device", "edge"])
                #expect(config.routes.map(\.transport) == [.tcp, .tcp, .tcp, .uu, .cloudflare])
                #expect(config.routes.map(\.name) == ["映射甲", "映射乙", "Cloudflare 与 UU", "设备", "隧道"])
                #expect(config.routes.allSatisfy { $0.endpointID == "exit" })
                #expect(config.routes.filter { $0.transport == .tcp }.map(\.address) ==
                    ["192.0.2.12:40512", "127.0.0.1:57725", "exit.test:57723"])
                #expect(config.routes.first { $0.id == "device" }?.uu?.deviceID == "linux-device")
                #expect(config.routes.first { $0.id == "edge" }?.hostname == "edge.test")
                #expect(config.policy.mode == .custom && config.routePolicy == .locked)
                #expect(config.routePolicies == ["wifi": .preferUU, "wired": .preferCloudflare])
                let rule = try #require(config.policy.rules.first)
                #expect(rule.id == "rule" && rule.routeID == config.selectedRouteID && rule.endpointID == "exit")
                let launch = try #require(config.launchConfig)
                let route = try #require(config.selectedRoute)
                #expect(launch.route?.kind == .tcp && launch.selection.policy == .locked && !launch.selection.direct)
                #expect(launch.route?.dialHost == route.dialHost && launch.route?.dialPort == Int(route.dialPort))
                #expect(launch.endpoint == .init(id: "exit", serverName: "exit.test", caFile: "/fixture/ca.pem",
                                                 tokenFile: "/fixture/client.token"))
            }
            #expect(!FileManager.default.fileExists(atPath: store.legacyFile.path), "只读取不留副本")
            let saved = try store.save(loaded)
            #expect(try Data(contentsOf: store.legacyFile) == raw, "旧版本可以用原件继续")
            #expect(saved.version != loaded.version && saved.pending == pending && saved.schema == 2)
            let reopened = try store.load()
            #expect(reopened == saved)
            #expect(reopened.current.restoring(reopened.previous) == previous)
            #expect(throws: ConfigStoreError.conflict) { try store.save(loaded) }
            let cancelled = try store.markCancelling(pending)
            #expect(cancelled.pending?.phase == .cancelling && cancelled.pending?.config == pending.config)
            #expect(cancelled.current == loaded.current && cancelled.previous == previous)
            #expect(try store.load() == cancelled)
            #expect(try Data(contentsOf: store.legacyFile) == raw, "之后的保存不再改动副本")
        }
    }

    @Test func aNewerFormatIsNeitherReadNorReplaced() throws {
        try withStore { store in
            _ = try store.save(ConfigRecord(current: configured()))
            let file = store.directory.appending(path: "config.json")
            // 更新的格式可能含有这里不认识的限制，连同未知取值一起拒绝，而不是报告文件损坏。
            let raw = Data(#"{"schema":3,"version":"later","current":{"direct":"scheduled"}}"#.utf8)
            try raw.write(to: file)
            #expect(throws: ConfigStoreError.newer) { try store.load() }
            #expect(throws: ConfigStoreError.newer) { try store.save(ConfigRecord()) }
            #expect(try Data(contentsOf: file) == raw)
            #expect(!FileManager.default.fileExists(atPath: store.legacyFile.path))
        }
    }

    @Test func failingToKeepTheOldFileLeavesItInPlace() throws {
        try withStore { store in
            try FileManager.default.createDirectory(at: store.legacyFile, withIntermediateDirectories: true)
            let file = store.directory.appending(path: "config.json")
            let raw = Data(#"{"version":"disk","current":\#(RouteJSON.config(selected: "u", port: "54001"))}"#.utf8)
            try raw.write(to: file)
            #expect(throws: (any Error).self) { try store.save(store.load()) }
            #expect(try Data(contentsOf: file) == raw)
        }
    }

    @MainActor @Test(arguments: ["u", "c"])
    func restoringPreviousMappingDoesNotStartTheManagedCandidate(_ id: String) async throws {
        let directory = FileManager.default.temporaryDirectory.appending(path: UUID().uuidString)
        defer { try? FileManager.default.removeItem(at: directory) }
        let store = ConfigStore(directory: directory)
        let raw = Data("""
        {"version":"disk","configRevision":"active",
         "current":\(RouteJSON.config(selected: "t", port: "54001")),
         "previous":\(RouteJSON.config(selected: id, port: "54002", seconds: "45")),
         "pending":{"requestID":"change","phase":"starting","configRevision":"new","wizardCheck":false,
           "config":\(RouteJSON.config(selected: "device", port: "54003"))}}
        """.utf8)
        try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
        try raw.write(to: directory.appending(path: "config.json"))
        let control = SimulatedControl()
        let model = AppModel(store: store, control: control)
        await model.bootstrap()
        #expect(model.recovery == .candidate)
        let previous = try #require(model.record.previous)
        let route = try #require(previous.selectedRoute)
        model.retryCandidate(restore: true)
        let confirmation = try #require(model.confirmation)
        #expect(confirmation.detail.contains("原出口 · \(route.name)"))
        #expect(control.actions == [.snapshot])
        model.confirmation = nil
        confirmation.perform()
        await model.operation?.value
        #expect(control.actions == [.snapshot, .preflight, .start])
        let launch = try #require(control.calls.last?.config)
        #expect(launch.selection.routeID == id && launch.route?.kind == .tcp)
        #expect(launch.route?.dialHost == route.dialHost && launch.route?.dialPort == Int(route.dialPort))
        #expect(launch.inbound.listenPort == 54002 && launch.inbound.connectTimeoutMs == 45_000)
        let saved = try store.load()
        #expect(saved.current == previous && saved.previous == previous && saved.pending == nil)
        #expect(saved.configRevision == control.current.configRevision && saved.configRevision != "new")
    }

    @Test(arguments: [RouteJSON.uuMapping, RouteJSON.cloudflareMapping, RouteJSON.tcp, RouteJSON.uu, RouteJSON.cloudflare],
          [false, true])
    func wizardKeepsTheExplicitProxyPreset(_ route: String, _ applyPreset: Bool) throws {
        let raw = RouteJSON.wizard(route, fixedProxy: applyPreset)
        let draft = try JSONDecoder().decode(WizardDraft.self, from: Data(raw.utf8))
        let current = Configuration()
        #expect(draft.usesFixedProxy(in: current) == applyPreset)
        let candidate = draft.applying(to: current)
        #expect(candidate.policy.mode == (applyPreset ? .proxy : .smart))
        #expect(candidate.routePolicy == (applyPreset ? .locked : .automatic))
        #expect(candidate.limits.connectSeconds == (applyPreset ? "45" : "15"))
        let data = try JSONEncoder().encode(draft)
        #expect(try JSONDecoder().decode(WizardDraft.self, from: data) == draft)
    }

    @Test func unknownTransportDoesNotBecomeADialPoint() throws {
        let raw = RouteJSON.tcp.replacing(#""transport":"tcp""#, with: #""transport":"uu""#)
        #expect(throws: DecodingError.self) {
            _ = try JSONDecoder().decode(Route.self, from: Data(raw.utf8))
        }
    }

    @Test func unfinishedManagedRouteStaysManagedAfterReopen() throws {
        try withStore { store in
            let draft = WizardDraft(step: 3, route: Route(name: "新线路", endpointID: "e", transport: .uu))
            var record = try store.load()
            record.wizard = draft
            _ = try store.save(record)
            #expect(try store.load().wizard?.route.transport == .uu)
        }
    }

    @Test(arguments: [Transport.uu, .cloudflare])
    func switchingToTCPDoesNotActivateSavedHelperSettings(_ transport: Transport) throws {
        try withStore { store in
            var config = configured()
            let original = try #require(config.launchConfig)
            var route = config.routes[0]
            route.transport = transport
            #expect(route.errors[transport == .uu ? "device" : "hostname"] != nil)
            route.transport = .tcp
            #expect(route.errors.isEmpty)
            #expect(ProxyConfig(listenPort: route.dialPort).conflicts(with: route))
            route.uu = UUDestination(deviceID: "device")
            route.hostname = "edge.example.test"
            config.upsert(route)
            let draft = WizardDraft(step: 3, endpoint: config.endpoints[0], route: route)
            #expect(draft.routeErrors.isEmpty)
            _ = try store.save(ConfigRecord(current: config, wizard: draft))
            let saved = try store.load()
            let restored = try #require(saved.current.selectedRoute)
            #expect(restored.transport == .tcp && restored.transport.title == "通用 TCP")
            #expect(saved.wizard?.route == restored)
            var request = ControlRequest(action: .start, config: saved.current.launchConfig)
            request.attachHelpers(uuClient: URL(filePath: "/bundle/uu-client"),
                                  cloudflared: URL(filePath: "/bundle/cloudflared"), store: store)
            #expect(request.config?.configuration == original.configuration)

            var edited = restored
            edited.transport = transport
            config.upsert(edited)
            let managed = try #require(config.launchConfig?.route)
            #expect(managed.dialHost == nil && managed.dialPort == nil)
            #expect((managed.uu != nil) == (transport == .uu))
            #expect((managed.cloudflare != nil) == (transport == .cloudflare))
            let updated = try #require(saved.wizard?.mergingChanges(from: saved.current, to: config))
            #expect(updated.route.transport == transport)
            let before = config
            edited.transport = .tcp
            config.upsert(edited)
            #expect(config.launchConfig == original)
            let resumed = try #require(updated.mergingChanges(from: before, to: config))
            #expect(resumed.route == restored)
        }
    }

    @Test func deferredWizardKeepsURLCredentialsOutOfStorage() throws {
        try withStore { store in
            var draft = WizardDraft(step: 3)
            for url in ["https://user:example@example.test/", "https://user@example.test/"] {
                draft.probes.connect.url = url
                var record = try store.load()
                record.wizard = draft.persistable
                _ = try store.save(record)
                let saved = try #require(try store.load().wizard)
                #expect(saved.probes.connect.url.isEmpty)
                #expect(saved.step == 3)
                #expect(draft.probes.connect.url == url)
            }
            draft.probes.connect.url = "https://example.test/a@b?address=x@y"
            #expect(draft.persistable == draft)
        }
    }

    @Test func staleEditsAndDanglingRoutesCannotReplaceSavedConfig() throws {
        try withStore { store in
            let first = try store.save(ConfigRecord(current: configured()))
            var edited = first
            edited.current.preferences.startOnOpen = true
            let next = try store.save(edited)
            #expect(throws: ConfigStoreError.conflict) { try store.save(first) }
            var orphan = next
            orphan.current.endpoints.removeAll()
            #expect(throws: ConfigStoreError.invalid) { try store.save(orphan) }
            #expect(try store.load() == next)
        }
    }

    @Test func corruptMetadataCannotBeOverwrittenByEmptyConfig() throws {
        try withStore { store in
            _ = try store.save(ConfigRecord(current: configured()))
            let path = store.directory.appending(path: "config.json")
            let original = Data("{".utf8)
            try original.write(to: path)
            #expect(throws: ConfigStoreError.invalid) { try store.load() }
            #expect(throws: ConfigStoreError.invalid) { try store.save(ConfigRecord()) }
            #expect(try Data(contentsOf: path) == original)
        }
    }
}

extension ConfigurationTests {
    @Test func routesKeepTheirOwnIdentityAndNeverInferATunnelHostname() throws {
        var config = configured()
        let main = config.endpoints[0]
        let other = Endpoint(name: "另一出口", serverName: "second.test", caFile: "/fixture/second.pem",
                             tokenFile: "/fixture/second.token")
        config.upsert(other)
        let cf = Route(name: "CF", endpointID: main.id, transport: .cloudflare,
                       dialPort: "57724", hostname: "edge.example.test")
        let uu = Route(name: "UU", endpointID: other.id, transport: .uu,
                       uu: .init(deviceID: "host", host: "::1"))
        config.upsert(cf)
        config.upsert(uu)
        config.selectedRouteID = cf.id
        config.routePolicies = ["wifi": .preferUU, "wired": .preferCloudflare]
        config.dnsServers = ["2001:db8::1", "192.0.2.1"]
        config.policy.rules = [PolicyRule(value: "example.test", action: .proxy, endpointID: other.id, routeID: uu.id),
                               PolicyRule(value: "blocked.test", action: .reject)]
        let launch = try #require(config.launchConfig)
        #expect(launch.selection == .init(direct: false, routeID: cf.id, policy: .automatic))
        #expect(launch.route?.cloudflare?.hostname == "edge.example.test" && launch.endpoint?.id == main.id)
        #expect(launch.route?.dialHost == nil && launch.route?.dialPort == nil && launch.route?.uu == nil)
        let remote = try #require(launch.route(uu.id))
        #expect(remote.endpointID == other.id && remote.uu == .init(deviceID: "host", exitHost: "::1", exitPort: 57723))
        #expect(remote.cloudflare == nil && remote.dialHost == nil && remote.dialPort == nil)
        let identity = try #require(launch.configuration.endpoints.last)
        #expect(identity == .init(id: other.id, serverName: "second.test", caFile: "/fixture/second.pem",
                                  tokenFile: "/fixture/second.token"))
        #expect(launch.configuration.routePolicies == config.routePolicies)
        #expect(launch.configuration.dnsServers == config.dnsServers && launch.configuration.policy == config.policy)
        // 规则另外用到的线路由内核核对，这里只检查所选线路。
        config.routes[2].uu = nil
        #expect(config.errors.isEmpty)
        config.routes[1].hostname = nil
        #expect(config.errors["hostname"] != nil && config.launchConfig == nil)
    }

    @Test func cloudflareRequiresAPublishedHostnameAndNeverPersistsURLCredentials() throws {
        var route = Route(name: "Cloudflare", endpointID: "one", transport: .cloudflare)
        for host in ["", "http://host.example", "example.test:123", "localhost", "127.0.0.1", "::1",
                     "-edge.example", "x-.example", ".example", "example.", "a..b", "edge_host.example"] {
            route.hostname = host
            #expect(route.errors["hostname"] != nil)
        }
        route.hostname = "cf.xn--fiqs8s"
        #expect(route.errors.isEmpty)
        route.hostname = "user:secret@edge.example.test"
        let draft = WizardDraft(route: route)
        #expect(draft.persistable.route.hostname == nil)
        #expect(draft.route.hostname == route.hostname)
    }

    @Test func helperPathsAreInjectedOnlyIntoPrivateControlMessages() throws {
        try withStore { store in
            var config = configured()
            let endpoint = config.endpoints[0]
            let managed = Route(name: "Cloudflare", endpointID: endpoint.id, transport: .cloudflare,
                                hostname: "edge.example.test")
            let uu = Route(name: "UU", endpointID: endpoint.id, transport: .uu, uu: .init(deviceID: "linux-1"))
            config.upsert(managed)
            config.upsert(uu)
            config.selectedRouteID = managed.id
            let launch = try #require(config.launchConfig)
            var request = ControlRequest(action: .start, config: launch)
            let client = URL(filePath: "/bundle/uu-client")
            let cloud = URL(filePath: "/bundle/cloudflared")
            request.attachHelpers(uuClient: client, cloudflared: cloud, store: store)
            let components = try #require(request.config?.components)
            #expect(components.uu == .init(helper: client.path, stateDir: store.uuDirectory.path))
            #expect(components.cloudflare == .init(helper: cloud.path, stateDir: store.cloudflareDirectory.path))
            #expect(store.uuDirectory != store.cloudflareDirectory)
            #expect(launch.components == nil && request.config?.configuration == launch.configuration)
            var login = ControlRequest(action: .cloudflareLogin, cloudflare: .init(hostname: managed.cloudflareHost))
            login.attachHelpers(uuClient: client, cloudflared: cloud, store: store)
            #expect(login.cloudflare == .init(hostname: managed.cloudflareHost, helper: cloud.path,
                                              stateDir: store.cloudflareDirectory.path))
            #expect(login.config == nil && login.uu == nil)
        }
    }

    @Test func fixedMappingsRejectCapture() throws {
        var config = configured()
        config.proxy.fixedTarget = "127.0.0.1:8080"
        // 固定映射不分流，保存着的规则有问题也不妨碍它。
        config.policy.rules = [PolicyRule(value: "example.com", action: .proxy, routeID: "removed")]
        #expect(config.launchConfig != nil)
        for mode in [CaptureMode.system, .transparent, .tun] {
            config.capture.mode = mode
            #expect(config.launchConfig == nil && config.errors["capture"] != nil)
        }
        config.proxy.fixedTarget = nil
        #expect(config.errors["policy"] != nil)
        config.policy.rules = []
        config.bypass = ["192.0.2.0/24", "2001:db8::1"]
        let tun = try #require(config.launchConfig?.configuration)
        #expect(tun.bypass == config.bypass && tun.capture == .init(mode: .tun, mtu: 1280, dnsProxy: false))
        config.capture.mode = .manual
        #expect(config.launchConfig?.configuration.capture == .init(mode: .manual, mtu: nil, dnsProxy: false))
    }

    @Test func runtimeIsAlwaysTakenFromTheInstalledBundleNotTheSavedRecord() throws {
        try withStore { store in
            var config = configured()
            config.runtime = .init(corePath: "/obsolete/core")
            let draft = WizardDraft(runtime: config.runtime)
            _ = try store.save(ConfigRecord(current: config, previous: config, pending: PendingChange(config: config),
                                            wizard: draft, configRevision: "active"))
            let file = store.directory.appending(path: "config.json")
            let raw = try String(contentsOf: file, encoding: .utf8)
            #expect(!raw.contains("corePath") && !raw.contains("/obsolete"))
            // 旧文件里残留的运行位置既不采用，也不再写出。
            let injected = raw.replacing(#""current" : {"#, with:
                #""current" : {"runtime":{"nodePath":"/other/node","projectPath":"/other/project"},"#)
            #expect(injected != raw)
            try Data(injected.utf8).write(to: file)
            let restored = try store.load()
            for item in [restored.current, restored.previous, restored.pending?.config] {
                #expect(item?.runtime == RuntimeConfig())
            }
            #expect(restored.wizard?.runtime == RuntimeConfig())
            #expect(restored.current.runtime.corePath.hasSuffix("/Contents/Helpers/wataru-core"))
            _ = try store.save(restored)
            let rewritten = try String(contentsOf: file, encoding: .utf8)
            for text in ["corePath", "nodePath", "projectPath", "/other/"] { #expect(!rewritten.contains(text)) }
        }
    }
}

extension ConfigurationTests {
    @Test(arguments: [Transport.uu, .cloudflare, .tcp])
    func tunnelsHintAtBootstrapDNSForTheSelectedLine(_ kind: Transport) throws {
        var config = configured()
        config.capture.mode = .tun
        // 证书名是域名并不意味着外层需解析；直接拨 IPv6 和 IPv4 都能使用隧道 DNS。
        for host in ["2001:db8::1", "192.0.2.10"] {
            config.routes[0].dialHost = host
            #expect(config.launchConfig?.configuration.capture.dnsProxy == false)
        }
        let endpoint = config.endpoints[0]
        let alternative = Route(name: "备用", endpointID: endpoint.id, transport: kind,
                                dialHost: "host.example.test", dialPort: "57002", uu: .init(deviceID: "device"),
                                hostname: "edge.example.test")
        config.upsert(alternative)
        // 备用线路会不会用到由内核判断，表单只就所选线路给出即时提示。
        #expect(config.tunnelDNSRequirement == nil && config.launchConfig != nil)
        config.choose(.route(id: alternative.id))
        #expect(config.launchConfig == nil && config.errors["capture"]?.contains("备用") == true)
        config.capture.dnsProxy = true
        #expect(config.launchConfig?.configuration.capture.dnsProxy == true)
        config.capture.dnsProxy = false
        config.choose(.local)
        #expect(config.tunnelDNSRequirement == nil)
        var draft = WizardDraft(step: 3, endpoint: endpoint, route: alternative, capture: config.capture)
        #expect(draft.routeErrors["capture"] != nil && !draft.canSubmit(check: false))
        draft.capture.dnsProxy = true
        #expect(draft.routeErrors.isEmpty && draft.canSubmit(check: false))
    }
}
