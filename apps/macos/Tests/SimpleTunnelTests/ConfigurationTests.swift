import Foundation
import Testing
@testable import SimpleTunnel

struct ConfigurationTests {
    private func configured() -> Configuration {
        let endpoint = Endpoint(name: "测试出口", serverName: "exit.test", tokenFile: "/fixture/test.token")
        var config = Configuration(runtime: .init(nodePath: "/fixture/node", projectPath: "/fixture/app"))
        config.upsert(endpoint)
        config.upsert(Route(name: "测试线路", endpointID: endpoint.id, dialPort: "57725"))
        return config
    }

    @Test func launchUsesOnlyOperationalFields() throws {
        var config = configured()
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
        let proxy = try #require(config.launchConfig)
        #expect(proxy.fixedTarget == nil)
        for transport in [Transport.cloudflare, .tcp] {
            config.routes[0].transport = transport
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

    @Test func restartCandidatesAndDraftSurviveReopen() throws {
        try withStore { store in
            var record = try store.load()
            #expect(record.version == nil)
            let original = configured()
            var candidate = original
            candidate.runtime.projectPath = "/fixture/new-app"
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
            #expect(reopened.current.runtime.projectPath == "/fixture/app")
            #expect(reopened.pending?.config.runtime.projectPath == "/fixture/new-app")
            #expect(reopened.wizard?.endpoint.id == reopened.wizard?.route.endpointID)
        }
    }

    /// 旧版的 UU 线路指向其他工具建立的本地映射。升级后继续使用原地址，不能指向某台设备，也不能让配置无法读取。
    @Test func externalMappingsFromEarlierVersionsKeepTheirAddress() throws {
        try withStore { store in
            var legacy = configured()
            legacy.routes[0].transport = .tcp
            legacy.routes[0].dialHost = "localhost"
            let expected = legacy
            var record = ConfigRecord(current: legacy, configRevision: "active")
            record.previous = legacy
            record.pending = PendingChange(requestID: "change", supervisorID: "s", phase: .stopping,
                                           configRevision: "new", config: legacy)
            record.wizard = WizardDraft(step: 3, endpoint: legacy.endpoints[0], route: legacy.routes[0])
            _ = try store.save(record)
            let path = store.directory.appending(path: "config.json")
            let written = try String(contentsOf: path, encoding: .utf8)
            let old = written.replacing(#""transport" : "tcp""#, with: #""transport" : "uu""#)
            #expect(old.ranges(of: #""uu""#).count == 4)
            try Data(old.utf8).write(to: path)

            let loaded = try store.load()
            for config in [loaded.current, loaded.previous, loaded.pending?.config] {
                #expect(config == expected)
                #expect(config?.launchConfig == expected.launchConfig)
            }
            #expect(loaded.wizard?.route == expected.routes[0])
            #expect(loaded.configRevision == "active")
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
