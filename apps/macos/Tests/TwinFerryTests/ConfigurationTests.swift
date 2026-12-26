import Foundation
import Testing
@testable import TwinFerry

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
        #expect(initial.dialHost == "127.0.0.1")
        #expect(initial.serverName == "exit.test")
        #expect(initial.caFile == nil)
        #expect(initial.connectTimeoutMs == 15_000)
        #expect(initial.heartbeatTimeoutMs == 90_000)
        #expect(initial.stallTimeoutMs == 300_000)
        #expect(initial.maxConnections == 1024)
        config.routes[0].name = "新名称"
        config.endpoints[0].name = "新出口名"
        config.preferences.showMenuBar.toggle()
        config.probes.connect.url = "https://example.test/"
        config.upsert(Route(name: "另一条线路", endpointID: config.endpoints[0].id, transport: .uu,
                            uu: UUDestination(deviceID: "linux-1")))
        #expect(config.launchConfig == initial)
        config.endpoints[0].caFile = "/fixture/ca.pem"
        #expect(config.launchConfig?.caFile == "/fixture/ca.pem")
        config.limits.maxConnections = "0"
        config.proxy.listenPort = "0"
        #expect(config.launchConfig?.maxConnections == 0)
        #expect(config.launchConfig?.listenPort == 0)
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
        #expect(config.launchConfig?.maxConnections == 9_007_199_254_740_991)
        config.limits.maxConnections = "9007199254740992"
        #expect(config.launchConfig == nil)
    }

    @Test func fixedEntryLaunchConfigIsIndependentOfTransport() throws {
        let legacy = Data(#"{"listenHost":"127.0.0.1","listenPort":"18080"}"#.utf8)
        var config = configured()
        config.proxy = try JSONDecoder().decode(ProxyConfig.self, from: legacy)
        for transport in [Transport.cloudflare, .tcp] {
            config.routes[0].transport = transport
            config.routes[0].hostname = "edge.example.test"
            let proxy = try #require(config.launchConfig)
            #expect(proxy.fixedTarget == nil)
            // 同一个回环地址在出口和入口并不指向同一台机器。
            config.proxy.fixedTarget = "127.0.0.1:18080"
            let fixed = try #require(config.launchConfig)
            #expect(fixed != proxy)
            #expect(fixed.fixedTarget == "127.0.0.1:18080")
            #expect(fixed.dialPort == proxy.dialPort)
            #expect(fixed.serverName == proxy.serverName)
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
        #expect(managed.uu == .init(deviceID: "linux-1", exitHost: "127.0.0.1", exitPort: 57723))
        #expect(managed.dialHost == nil && managed.dialPort == nil)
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
            #expect(config.launchConfig?.uu == .init(deviceID: "linux-1", exitHost: host, exitPort: Int(port)!))
        }
        let hostLimit = String(repeating: "端", count: 85)
        config.routes[0].uu?.host = hostLimit
        #expect(config.launchConfig?.uu?.exitHost == hostLimit)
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
            #expect(config.launchConfig?.fixedTarget == target)
        }
        for target in ["", ":80", "test", "test:0", "test:001234", "test:65536", "test:+1", "test:１２",
                       "https://head.test:443", "user:p@db:80", "foo:80:90", "a b:80", "a\0b:80", "foo:80/",
                       "[db]:80", "::1:80", "[::1]", "[fe80::a%lo0]:80", "[::ffff:127.0.0.1]:80", "\(unicodeHost)x:80"] {
            config.proxy.fixedTarget = target
            #expect(config.errors["fixedTarget"] != nil, "误接受 \(target)")
            #expect(config.launchConfig == nil)
        }
    }

    @Test func endpointSelectionIsNotBasedOnName() throws {
        var config = configured()
        let first = try #require(config.selectedRoute)
        var other = first
        other.id = UUID().uuidString
        other.dialPort = "40512"
        config.upsert(other)
        let removedInUse = config.removeEndpoint(id: first.endpointID)
        #expect(!removedInUse)
        config.removeRoute(id: first.id)
        #expect(config.routes == [other])
        #expect(config.selectedRouteID == nil)
        #expect(config.launchConfig == nil)
        config.selectedRouteID = other.id
        #expect(config.launchConfig?.dialPort == 40512)
        config.removeRoute(id: other.id)
        #expect(config.endpoints.count == 1)
        let removedUnused = config.removeEndpoint(id: other.endpointID)
        #expect(removedUnused)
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
        config.runtime.nodePath = "node"
        #expect(Set(config.errors.keys) == ["dialPort", "dialHost", "tokenFile", "serverName", "listenPort", "nodePath"])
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
            let draftRoute = additional ? LegacyRouteJSON.cloudflareMapping : LegacyRouteJSON.uuMapping
            let raw = Data("""
            {"version":"disk","entryName":"原入口","configRevision":"active","importedLegacy":true,
             "current":\(LegacyRouteJSON.config(selected: selected, port: "54001")),
             "previous":\(LegacyRouteJSON.config(selected: other, port: "54002", seconds: "45")),
             "pending":{"requestID":"change","supervisorID":"s","phase":"starting","configRevision":"new",
               "wizardCheck":true,"config":\(LegacyRouteJSON.config(selected: selected, port: "54500", seconds: "28"))},
             "wizard":\(LegacyRouteJSON.wizard(draftRoute, external: true))}
            """.utf8)
            try FileManager.default.createDirectory(at: store.directory, withIntermediateDirectories: true)
            let path = store.directory.appending(path: "config.json")
            try raw.write(to: path)
            let loaded = try store.load()
            #expect(try Data(contentsOf: path) == raw)
            #expect(loaded.version == "disk" && loaded.configRevision == "active")
            #expect(loaded.entryName == "原入口" && loaded.importedLegacy == true)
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
                #expect(config.routes.map(\.id) == ["u", "c", "t", "device", "edge", "old"])
                #expect(config.routes.map(\.transport) == [.tcp, .tcp, .tcp, .uu, .cloudflare, .tcp])
                #expect(config.routes.map(\.name) == ["映射甲", "映射乙", "Cloudflare 与 UU", "设备", "隧道", "旧映射"])
                #expect(config.routes.allSatisfy { $0.endpointID == "exit" })
                #expect(config.routes.filter { $0.transport == .tcp }.map(\.address) ==
                    ["192.0.2.12:40512", "127.0.0.1:57725", "exit.test:57723", "localhost:42001"])
                #expect(config.routes.first { $0.id == "device" }?.uu?.deviceID == "old-linux")
                #expect(config.routes.first { $0.id == "edge" }?.hostname == "edge.test")
                #expect(config.policy.mode == .custom && config.routePolicy == .locked)
                #expect(config.routePolicies == ["wifi": .preferUU, "wired": .preferCloudflare])
                let rule = try #require(config.policy.rules.first)
                #expect(rule.id == "rule" && rule.routeID == config.selectedRouteID && rule.endpointID == "exit")
                let launch = try #require(config.launchConfig)
                let route = try #require(config.selectedRoute)
                #expect(launch.routes.map(\.kind) == [.tcp] && launch.uu == nil && launch.cloudflare == nil)
                #expect(launch.dialHost == route.dialHost && launch.dialPort == Int(route.dialPort))
                #expect(launch.serverName == "exit.test" && launch.tokenFile == "/fixture/client.token")
                #expect(launch.caFile == "/fixture/ca.pem" && launch.endpointID == "exit")
                var earlier = config
                earlier.selectedRouteID = "old"
                let old = try #require(earlier.launchConfig)
                #expect(old.dialHost == "localhost" && old.dialPort == 42001 && old.uu == nil)
            }
            let saved = try store.save(loaded)
            let written = try String(contentsOf: path, encoding: .utf8)
            #expect(!written.contains("externalProvider") && !written.contains("externalFixedProxy"))
            #expect(saved.version != loaded.version && saved.pending == pending)
            let reopened = try store.load()
            #expect(reopened == saved)
            #expect(reopened.current.restoring(reopened.previous) == previous)
            #expect(throws: ConfigStoreError.conflict) { try store.save(loaded) }
            let cancelled = try store.markCancelling(pending)
            #expect(cancelled.pending?.phase == .cancelling && cancelled.pending?.config == pending.config)
            #expect(cancelled.current == loaded.current && cancelled.previous == previous)
            #expect(try store.load() == cancelled)
        }
    }

    @MainActor @Test(arguments: ["u", "c"])
    func restoringPreviousMappingDoesNotStartTheManagedCandidate(_ id: String) async throws {
        let directory = FileManager.default.temporaryDirectory.appending(path: UUID().uuidString)
        defer { try? FileManager.default.removeItem(at: directory) }
        let store = ConfigStore(directory: directory)
        let raw = Data("""
        {"version":"disk","configRevision":"active",
         "current":\(LegacyRouteJSON.config(selected: "t", port: "54001")),
         "previous":\(LegacyRouteJSON.config(selected: id, port: "54002", seconds: "45")),
         "pending":{"requestID":"change","phase":"starting","configRevision":"new","wizardCheck":false,
           "config":\(LegacyRouteJSON.config(selected: "device", port: "54003"))}}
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
        #expect(confirmation.detail.contains("通用 TCP") && confirmation.detail.contains(route.address))
        #expect(control.actions == [.snapshot])
        model.confirmation = nil
        confirmation.perform()
        await model.operation?.value
        #expect(control.actions == [.snapshot, .preflight, .start])
        let launch = try #require(control.calls.last?.config)
        #expect(launch.selectedRouteID == id && launch.dialHost == route.dialHost && launch.dialPort == Int(route.dialPort))
        #expect(launch.listenPort == 54002 && launch.connectTimeoutMs == 45_000)
        #expect(launch.uu == nil && launch.cloudflare == nil && launch.routes.map(\.kind) == [.tcp])
        let saved = try store.load()
        #expect(saved.current == previous && saved.previous == previous && saved.pending == nil)
        #expect(saved.configRevision == control.current.configRevision && saved.configRevision != "new")
    }

    @Test func oldWizardOnlyKeepsAnExplicitPresetForTheActiveChoice() throws {
        func check(_ route: String, external: Bool? = nil, managed: Bool = false, applies: Bool) throws {
            let raw = LegacyRouteJSON.wizard(route, external: external, managed: managed)
            let draft = try JSONDecoder().decode(WizardDraft.self, from: Data(raw.utf8))
            let current = Configuration()
            #expect(draft.usesFixedProxy(in: current) == applies)
            let candidate = draft.applying(to: current)
            #expect(candidate.policy.mode == (applies ? .proxy : .smart))
            #expect(candidate.routePolicy == (applies ? .locked : .automatic))
            #expect(candidate.limits.connectSeconds == (applies ? "45" : "15"))
            let data = try JSONEncoder().encode(draft)
            let saved = String(decoding: data, as: UTF8.self)
            #expect(!saved.contains("externalProvider") && !saved.contains("externalFixedProxy"))
            #expect(!saved.contains("managedFixedProxy"))
            #expect(try JSONDecoder().decode(WizardDraft.self, from: data) == draft)
        }
        for route in [LegacyRouteJSON.uuMapping, LegacyRouteJSON.cloudflareMapping] {
            try check(route, external: true, applies: true)
            try check(route, external: false, managed: true, applies: false)
            try check(route, applies: false)
        }
        // 切换到普通 TCP 后，旧表单仍可能带有两种模式的历史选择。
        try check(LegacyRouteJSON.tcp, external: true, managed: true, applies: false)
        try check(LegacyRouteJSON.oldUU, applies: false)
        for route in [LegacyRouteJSON.uu, LegacyRouteJSON.cloudflare] {
            try check(route, external: false, managed: true, applies: true)
            try check(route, external: true, applies: false)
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
            #expect(request.config == original)

            var edited = restored
            edited.transport = transport
            config.upsert(edited)
            let managed = try #require(config.launchConfig)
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
    @Test func launchRoutesUseTheirOwnIdentityAndNeverInferATunnelHostname() throws {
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
        let selected = try #require(config.launchConfig)
        #expect(selected.selectedRouteID == cf.id && selected.endpointID == main.id)
        #expect(selected.dialHost == nil && selected.dialPort == nil && selected.uu == nil)
        #expect(selected.cloudflare?.hostname == "edge.example.test")
        #expect(selected.routes.map(\.id) == [cf.id, config.routes[0].id])
        #expect(selected.routes.first?.cloudflare == selected.cloudflare)
        #expect(selected.routePolicies == config.routePolicies && selected.dnsServers == config.dnsServers)
        #expect(selected.policy.mode == .smart && selected.capture.mode == .manual)
        let rule = PolicyRule(value: "example.test", action: .proxy, endpointID: other.id, routeID: uu.id)
        config.policy.rules = [rule]
        let launch = try #require(config.launchConfig)
        let remote = try #require(launch.routes.first { $0.id == uu.id })
        #expect(remote.uu?.deviceID == "host" && remote.uu?.exitHost == "::1")
        #expect(remote.serverName == other.serverName && remote.caFile == other.caFile)
        #expect(remote.tokenFile != selected.tokenFile && remote.tokenFile == other.tokenFile)
        #expect(remote.cloudflare == nil && remote.dialHost == nil && remote.dialPort == nil)
        config.policy.rules[0].enabled = false
        #expect(config.launchConfig?.routes == selected.routes)
        config.routePolicy = .locked
        #expect(config.launchConfig?.routes.map(\.id) == [cf.id])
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
            #expect(request.config?.cloudflare?.helper == cloud.path)
            #expect(request.config?.routes.first?.cloudflare == request.config?.cloudflare)
            #expect(request.config?.routes.last?.uu?.helper == client.path)
            #expect(request.config?.routes.last?.uu?.stateDir == store.uuDirectory.path)
            #expect(request.config?.cloudflare?.stateDir == store.cloudflareDirectory.path)
            #expect(store.uuDirectory != store.cloudflareDirectory)
            #expect(launch.cloudflare?.helper == nil && launch.routes.last?.uu?.helper == nil)
            var login = ControlRequest(action: .cloudflareLogin, cloudflare: .init(hostname: managed.cloudflareHost))
            login.attachHelpers(uuClient: client, cloudflared: cloud, store: store)
            #expect(login.cloudflare == request.config?.cloudflare)
            #expect(login.config == nil && login.uu == nil)
        }
    }

    @Test func fixedTransportRejectsCaptureAndRemainsIndependentOfPolicy() throws {
        var config = configured()
        config.proxy.fixedTarget = "127.0.0.1:8080"
        let fixed = try #require(config.launchConfig)
        config.policy.mode = .direct
        config.policy.rules = [PolicyRule(value: "example.com", action: .direct)]
        config.dnsServers = ["192.0.2.1"]
        #expect(config.launchConfig == fixed)
        for mode in [CaptureMode.system, .transparent, .tun] {
            config.capture.mode = mode
            #expect(config.launchConfig == nil && config.errors["capture"] != nil)
        }
        config.proxy.fixedTarget = nil
        config.bypass = ["192.0.2.0/24", "2001:db8::1"]
        let tun = try #require(config.launchConfig)
        #expect(tun.bypass == config.bypass && tun.capture.mode == .tun)
        #expect(tun.policy.mode == .direct && tun.dnsServers == ["192.0.2.1"])
    }

    @Test func runtimeIsAlwaysTakenFromTheInstalledBundleNotTheSavedRecord() throws {
        try withStore { store in
            var config = configured()
            config.runtime = .init(nodePath: "/obsolete/node", projectPath: "/obsolete/project")
            let draft = WizardDraft(runtime: config.runtime)
            _ = try store.save(ConfigRecord(current: config, previous: config, pending: PendingChange(config: config),
                                            wizard: draft, configRevision: "active"))
            let file = store.directory.appending(path: "config.json")
            let raw = try String(contentsOf: file, encoding: .utf8)
            #expect(!raw.contains("nodePath") && !raw.contains("projectPath") && !raw.contains("/obsolete"))
            let injected = raw.replacing(#""current" : {"#, with:
                #""current" : {"runtime":{"nodePath":"/other/node","projectPath":"/other/project"},"#)
            #expect(injected != raw)
            try Data(injected.utf8).write(to: file)
            let restored = try store.load()
            for item in [restored.current, restored.previous, restored.pending?.config] {
                #expect(item?.runtime == RuntimeConfig())
            }
            #expect(restored.wizard?.runtime == RuntimeConfig())
            #expect(restored.current.runtime.nodePath.hasSuffix("/Contents/Helpers/node"))
            #expect(restored.current.runtime.projectPath.hasSuffix("/Contents/Resources/core"))
        }
    }

    @Test @MainActor func legacyImportIsExplicitReadOnlyAndNeverAdoptsAnOldSupervisor() async throws {
        let fm = FileManager.default
        let support = fm.temporaryDirectory.appending(path: UUID().uuidString, directoryHint: .isDirectory)
        defer { try? fm.removeItem(at: support) }
        let source = support.appending(path: "Simple Tunnel", directoryHint: .isDirectory)
        let oldState = source.appending(path: "state", directoryHint: .isDirectory)
        try fm.createDirectory(at: oldState, withIntermediateDirectories: true)
        let file = source.appending(path: "config.json")
        let store = ConfigStore(directory: support.appending(path: "TwinFerry", directoryHint: .isDirectory))
        let old = Data(LegacyRouteJSON.simpleTunnel.utf8)
        try old.write(to: file)
        let pid = oldState.appending(path: "client.pid")
        try Data("123\n".utf8).write(to: pid)
        let control = SimulatedControl()
        let model = AppModel(store: store, control: control)
        await model.bootstrap()
        #expect(model.canImportLegacy && model.showWizard)
        model.requestLegacyImport()
        let before = try store.load()
        #expect(before.version == nil)
        let refused = try #require(model.confirmation)
        model.confirmation = nil
        refused.perform()
        #expect(model.issue == LegacyImportError.running.localizedDescription)
        let blocked = try store.load()
        #expect(blocked.version == nil)
        let savedPID = try Data(contentsOf: pid)
        #expect(savedPID == Data("123\n".utf8))
        try fm.removeItem(at: pid)
        model.requestLegacyImport()
        let confirmed = try #require(model.confirmation)
        #expect(confirmed.detail.contains("登录项") && confirmed.detail.contains("争用端口"))
        #expect(confirmed.detail.contains("通用 TCP"))
        model.confirmation = nil
        confirmed.perform()
        let record = try store.load()
        #expect(record.version != nil && record.version != "old-disk-version")
        #expect(record.configRevision == nil && record.previous == nil && record.pending == nil && record.wizard == nil)
        #expect(record.importedLegacy == true && !model.canImportLegacy)
        #expect(record.current.capture.mode == .manual && !record.current.capture.dnsProxy)
        #expect(record.current.policy.mode == .proxy && record.current.routePolicy == .locked)
        #expect(record.current.proxy == ProxyConfig(listenPort: "57724", fixedTarget: "127.0.0.1:8080"))
        #expect(record.current.limits == Limits(connectSeconds: "16.125"))
        #expect(record.current.probes == ProbeOptions(connect: ProbeTarget(url: "https://probe.test/")))
        let endpoint = Endpoint(id: "exit", name: "原出口", serverName: "exit.test",
                                caFile: "/fixture/ca.pem", tokenFile: "/fixture/client.token")
        #expect(record.current.endpoints == [endpoint])
        #expect(record.current.preferences.appearance == .dark && !record.current.preferences.showMenuBar)
        #expect(!record.current.preferences.launchAtLogin)
        #expect(record.current.routes.map(\.transport) == [.tcp, .tcp, .uu, .tcp])
        #expect(record.current.routes.map(\.id) == ["cf", "old", "device", "t"])
        #expect(record.current.routes.map(\.name) == ["旧隧道", "旧映射", "设备", "Cloudflare 与 UU"])
        #expect(record.current.routes.allSatisfy { $0.endpointID == "exit" })
        for (id, host, port) in [("cf", "127.0.0.1", 57725), ("old", "localhost", 42001), ("t", "exit.test", 57723)] {
            var selected = record.current
            selected.selectedRouteID = id
            let launch = try #require(selected.launchConfig)
            #expect(launch.cloudflare == nil && launch.uu == nil)
            #expect(launch.routes.count == 1 && launch.routes[0].kind == .tcp)
            #expect(launch.dialHost == host && launch.dialPort == port)
        }
        var managed = record.current
        managed.selectedRouteID = "device"
        #expect(managed.selectedRoute?.uu?.deviceName == "书房")
        #expect(managed.launchConfig?.uu == .init(deviceID: "old-linux", exitHost: "::1", exitPort: 57723))
        #expect(record.current.selectedRouteID == "cf")
        let preserved = try Data(contentsOf: file)
        #expect(preserved == old)
        let migrated = try String(contentsOf: store.directory.appending(path: "config.json"), encoding: .utf8)
        #expect(!migrated.contains("/legacy") && !migrated.contains("old-owner"))
        #expect(!migrated.contains("externalProvider"))
        #expect(!fm.fileExists(atPath: store.stateDirectory.path))
        #expect(!fm.fileExists(atPath: store.uuDirectory.path))
        #expect(!fm.fileExists(atPath: store.cloudflareDirectory.path))
        #expect(control.actions == [.snapshot])
        var cleared = record
        cleared.current = Configuration()
        #expect(throws: LegacyImportError.unavailable) { try store.importingLegacy(into: cleared) }
        model.toastTimer?.cancel()
    }

    @Test @MainActor func legacyImportRefusesForwardingIntoAnotherEntry() async throws {
        let fm = FileManager.default
        let support = fm.temporaryDirectory.appending(path: UUID().uuidString, directoryHint: .isDirectory)
        defer { try? fm.removeItem(at: support) }
        let source = support.appending(path: "Simple Tunnel", directoryHint: .isDirectory)
        try fm.createDirectory(at: source, withIntermediateDirectories: true)
        try Data(LegacyRouteJSON.simpleTunnel.utf8).write(to: source.appending(path: "config.json"))
        let store = ConfigStore(directory: support.appending(path: "TwinFerry", directoryHint: .isDirectory))
        let sibling = ConfigStore(directory: store.directory.appending(path: "entries/\(UUID())", directoryHint: .isDirectory),
                                  isAdditional: true)
        var other = Configuration()
        other.proxy.listenPort = "57725"
        let saved = try sibling.save(ConfigRecord(current: other, entryName: "其他入口"))
        let entries = EntryCollection(store: store) { AppModel(store: $0, control: SimulatedControl()) }
        let model = entries.primary
        await model.bootstrap()
        model.requestLegacyImport()
        let confirmed = try #require(model.confirmation)
        model.confirmation = nil
        confirmed.perform()
        #expect(model.issue?.contains("其他入口") == true)
        #expect(model.canImportLegacy && model.showWizard)
        let unchanged = try store.load()
        #expect(unchanged.version == nil)
        let retained = try sibling.load()
        #expect(retained == saved)
    }
}

extension ConfigurationTests {
    @Test(arguments: [Transport.uu, .cloudflare, .tcp])
    func tunnelBootstrapDNSDependsOnAllParticipatingRoutes(_ kind: Transport) throws {
        var config = configured()
        config.capture.mode = .tun
        config.routes[0].dialHost = "2001:db8::1"
        // 证书名是域名并不意味着外层需解析；直接拨 IPv6 和 IPv4 都能使用隧道 DNS。
        #expect(config.launchConfig?.capture.dnsProxy == false)
        config.routes[0].dialHost = "192.0.2.10"
        #expect(config.launchConfig?.capture.dnsProxy == false)
        let endpoint = config.endpoints[0]
        let alternative = Route(name: "备用", endpointID: endpoint.id, transport: kind,
                                dialHost: "host.example.test", dialPort: "57002", uu: .init(deviceID: "device"),
                                hostname: "edge.example.test")
        config.upsert(alternative)
        #expect(config.launchConfig == nil && config.errors["capture"]?.contains("备用") == true)
        config.capture.dnsProxy = true
        let enabled = try #require(config.launchConfig)
        #expect(enabled.capture.dnsProxy && enabled.capture.mode == .tun && enabled.routes.count == 2)
        config.capture.dnsProxy = false
        config.routePolicy = .locked
        #expect(config.launchConfig?.routes.count == 1 && config.tunnelDNSRequirement == nil)
        config.selectedRouteID = alternative.id
        #expect(config.launchConfig == nil && config.tunnelDNSRequirement != nil)
        config.selectedRouteID = config.routes[0].id
        config.routePolicy = .automatic
        let other = Endpoint(name: "另一出口", serverName: "second.test", tokenFile: "/fixture/second")
        config.upsert(other)
        config.routes[1].endpointID = other.id
        #expect(config.launchConfig?.routes.count == 1)
        config.policy.rules = [.init(value: "example.test", action: .proxy, endpointID: other.id)]
        #expect(config.launchConfig == nil && config.tunnelDNSRequirement != nil)
        config.policy.rules[0].enabled = false
        #expect(config.launchConfig?.capture.dnsProxy == false)
        var draft = WizardDraft(step: 3, endpoint: endpoint, route: alternative, capture: config.capture)
        #expect(draft.routeErrors["capture"] != nil && !draft.canSubmit(check: false))
        draft.capture.dnsProxy = true
        #expect(draft.routeErrors.isEmpty && draft.canSubmit(check: false))
    }
}
