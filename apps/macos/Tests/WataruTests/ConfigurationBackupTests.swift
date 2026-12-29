import Foundation
import Testing
@testable import Wataru

@MainActor
struct ConfigurationBackupTests {
    private func open(_ store: ConfigStore) -> EntryCollection {
        EntryCollection(store: store) { AppModel(store: $0, control: SimulatedControl()) }
    }

    private func pair() -> ConfigurationBackup {
        // 复制入口后标识可以相同，关联必须限定在各自入口内部。
        let endpoint = Endpoint(name: "出口", serverName: "first.test",
                                caFile: "/old/private.pem", tokenFile: "/old/client.token")
        let route = Route(name: "边缘", endpointID: endpoint.id, transport: .cloudflare,
                          dialPort: "51009", hostname: "edge.test")
        var a = Configuration(proxy: .init(listenPort: "51001"), limits: .init(connectSeconds: "45"),
                              endpoints: [endpoint], routes: [route], selectedRouteID: route.id)
        a.capture = CaptureProfile(mode: .system, serviceIDs: ["old-service"])
        a.preferences = Preferences(launchAtLogin: true, startOnOpen: true, showMenuBar: false)
        a.policy.mode = .proxy
        a.policy.rules = [PolicyRule(value: "api.test", endpointID: endpoint.id, routeID: route.id)]
        a.routePolicy = .locked
        a.probes.connect.url = "https://check.test/"
        var b = a
        b.capture = CaptureProfile()
        b.proxy.listenPort = "51002"
        b.endpoints[0].serverName = "second.test"
        b.endpoints[0].caFile = ""
        b.routes[0].name = "主机"
        b.routes[0].transport = .uu
        b.routes[0].hostname = nil
        b.routes[0].uu = UUDestination(deviceID: "old-device", deviceName: "old-name", host: "::1", port: "51003")
        return ConfigurationBackup(items: [.init(name: "甲", config: a), .init(name: "乙", config: b)])
    }

    private func withStore(_ body: (ConfigStore, EntryCollection) async throws -> Void) async throws {
        let directory = FileManager.default.temporaryDirectory.appending(path: UUID().uuidString)
        defer { try? FileManager.default.removeItem(at: directory) }
        let base = ConfigStore(directory: directory)
        let original = pair().items[0].config
        _ = try base.save(ConfigRecord(current: original, configRevision: "old-revision", entryName: "原配置"))
        let collection = open(base)
        defer { collection.endMonitoring() }
        await collection.primary.bootstrap(allowAutoStart: false)
        try await body(base, collection)
    }

    @Test func backupKeepsRouteRelationshipsButNotDeviceState() async throws {
        try await withStore { base, collection in
            let second = pair().items[1]
            _ = try base.child(id: UUID()).save(ConfigRecord(current: second.config, entryName: second.name))
            let source = open(base)
            let data = try source.exportBackup()
            let text = String(decoding: data, as: UTF8.self)
            for sourceOnly in ["/old/", "old-device", "old-name", "old-service", "old-revision", "\"51009\""] {
                #expect(!text.contains(sourceOnly))
            }
            let backup = try ConfigurationBackup.read(data)
            try #require(backup.items.count == 2)
            let a = backup.items[0].config
            let b = backup.items[1].config
            #expect(a.selectedRoute?.hostname == "edge.test")
            #expect(b.selectedRoute?.uu?.address == "[::1]:51003")
            #expect(b.selectedRoute?.uu?.deviceID == "")
            #expect(a.selectedEndpoint?.serverName == "first.test")
            #expect(b.selectedEndpoint?.serverName == "second.test")
            #expect(a.capture.serviceIDs.isEmpty && !a.preferences.launchAtLogin)
            for item in backup.items {
                let config = item.config
                let rule = try #require(config.policy.rules.first)
                #expect(rule.routeID == config.selectedRouteID)
                #expect(rule.endpointID == config.selectedEndpoint?.id)
                #expect(config.policy.mode == .proxy && config.routePolicy == .locked)
                #expect(config.probes.connect.url == "https://check.test/")
                #expect(config.limits.connectSeconds == "45")
            }
            // 导入时不继承旧机启动选项和接管状态，外观偏好仍可恢复。
            for entry in source.entries { await entry.model.bootstrap(allowAutoStart: false) }
            try source.restore(backup)
            for entry in source.entries {
                let config = entry.model.config
                #expect(!config.preferences.startOnOpen && !config.preferences.launchAtLogin)
                #expect(!config.preferences.showMenuBar)
                #expect(config.capture.mode == .manual && config.capture.serviceIDs.isEmpty)
                #expect(config.launchConfig == nil)
            }
            #expect(source.primary.record.restoreReview?.capture.mode == .system)
            #expect(source.primary.record.restoreReview?.startOnOpen == true)
            #expect(collection.primary.record.configRevision == "old-revision")
        }
    }

    @Test func versionOneBackupRestoresMappingsAsTCPAndCanSwitchBack() async throws {
        try await withStore { base, collection in
            let original = try base.load()
            let raw = Data("""
            {"format":"Wataru","version":1,"items":[
              {"name":"甲","config":\(RouteJSON.config(selected: "u", port: "54001", seconds: "45", portable: true))},
              {"name":"乙","config":\(RouteJSON.config(selected: "c", port: "54002", portable: true))}
            ]}
            """.utf8)
            let backup = try ConfigurationBackup.read(raw)
            try collection.restore(backup)
            let reopened = open(base)
            defer { reopened.endMonitoring() }
            #expect(reopened.entries.map(\.name) == ["甲", "乙"])
            let configs = reopened.entries.map { $0.model.config }
            #expect(configs == backup.items.map(\.config))
            #expect(configs.compactMap(\.selectedRouteID) == ["u", "c"])
            #expect(configs.compactMap(\.selectedRoute?.address) == ["192.0.2.12:40512", "127.0.0.1:57725"])
            #expect(configs.map(\.proxy.listenPort) == ["54001", "54002"])
            #expect(configs.map(\.limits.connectSeconds) == ["45", "16.125"])
            for entry in reopened.entries {
                let model = entry.model
                await model.bootstrap()
                let control = try #require(model.control as? SimulatedControl)
                #expect(control.actions == [.snapshot])
                var config = model.config
                #expect(config.routes.map(\.id) == ["u", "c", "t"])
                #expect(config.routes.allSatisfy { $0.transport == .tcp && $0.endpointID == "exit" })
                #expect(config.routePolicy == .locked && config.policy.mode == .custom)
                #expect(config.routePolicies == ["wifi": .preferUU, "wired": .preferCloudflare])
                let rule = try #require(config.policy.rules.first)
                #expect(rule.routeID == config.selectedRouteID && rule.endpointID == "exit")
                var endpoint = try #require(config.selectedEndpoint)
                #expect(endpoint.tokenFile.isEmpty && endpoint.caFile.isEmpty && endpoint.requiresPrivateCA == true)
                #expect(config.launchConfig == nil)
                endpoint.caFile = "/fresh/ca.pem"
                endpoint.tokenFile = "/fresh/client.token"
                config.upsert(endpoint)
                let launch = try #require(config.launchConfig)
                let route = try #require(config.selectedRoute)
                #expect(launch.route?.kind == .tcp && launch.selection.policy == .locked && !launch.selection.direct)
                #expect(launch.route?.dialHost == route.dialHost && launch.route?.dialPort == Int(route.dialPort))
            }
            let exported = try reopened.exportBackup()
            let document = try #require(JSONSerialization.jsonObject(with: exported) as? [String: Any])
            #expect(document["format"] as? String == "Wataru")
            #expect(document["version"] as? Int == 2)
            #expect(try ConfigurationBackup.read(exported).items.map(\.config) == configs)
            try reopened.undoRestore()
            #expect(open(base).primary.record == original)
            #expect(!reopened.hasBackground)
        }
    }

    @Test func newChoicesSurviveABackupWithoutLocalMaterial() throws {
        var source = pair()
        source.items[0].config.choose(.local)
        source.items[0].config.automaticPolicy = .preferUU
        source.items[0].config.policy.rules.append(PolicyRule(value: "blocked.test", action: .reject))
        let restored = try ConfigurationBackup.read(source.encoded()).items[0].config
        #expect(restored.usesLocal && restored.preference == .preferUU)
        #expect(restored.selectedRouteID == source.items[0].config.selectedRouteID, "保留的远端选择一并恢复")
        #expect(restored.policy.rules.last?.action == .reject)
        #expect(restored.endpoints.allSatisfy { $0.tokenFile.isEmpty && $0.caFile.isEmpty })
    }

    @Test func foreignPathsCannotSelectLocalCredentialsOrSilentlyChangeTrust() throws {
        // 直接编码未清理的输入，模拟非本程序生成的文件，不能依赖导出端先行过滤。
        struct Foreign: Encodable {
            let format = "Wataru"
            let version = 1
            let items: [ConfigurationBackup.Item]
        }
        let input = try JSONEncoder().encode(Foreign(items: pair().items))
        var backup = try ConfigurationBackup.read(input)
        try #require(backup.items.count == 2)
        for item in backup.items {
            let endpoint = try #require(item.config.selectedEndpoint)
            #expect(endpoint.tokenFile.isEmpty && endpoint.caFile.isEmpty)
        }
        var endpoint = try #require(backup.items[0].config.selectedEndpoint)
        endpoint.tokenFile = "/fresh/token"
        #expect(endpoint.errors["caFile"] != nil)
        #expect(backup.items[1].config.selectedEndpoint?.errors["caFile"] == nil)
        backup.items[0].config.upsert(endpoint)
        let next = try ConfigurationBackup.read(backup.encoded())
        #expect(next.items[0].config.selectedEndpoint?.requiresPrivateCA == true)
        #expect(next.items[0].config.selectedEndpoint?.tokenFile == "")
        #expect(next.items[1].config.selectedRoute?.uu?.deviceID == "")
    }

    @Test func malformedOrIncompatibleBackupCannotReplaceSavedConfiguration() async throws {
        try await withStore { base, collection in
            let before = try base.load()
            let bytes = try pair().encoded()
            var document = try #require(JSONSerialization.jsonObject(with: bytes) as? [String: Any])
            document["format"] = "Unrelated"
            let foreign = try JSONSerialization.data(withJSONObject: document)
            document["format"] = "Wataru"
            // 更新的版本可能换了结构，仍要说明是版本问题，而不是文件损坏。
            document["version"] = 999
            document["items"] = "later"
            let unsupported = try JSONSerialization.data(withJSONObject: document)
            for data in [foreign, unsupported, Data(bytes.prefix(80))] {
                #expect(throws: BackupFailure.self) { try collection.restore(ConfigurationBackup.read(data)) }
            }
            let failure = #expect(throws: BackupFailure.self) { try ConfigurationBackup.read(unsupported) }
            #expect(failure?.message.contains("更新版本") == true)
            var conflict = pair()
            conflict.items[1].config.proxy.listenPort = "51001"
            #expect(throws: BackupFailure.self) { try collection.restore(conflict) }
            var missing = pair()
            missing.items[1].config.policy.rules[0].routeID = "missing"
            #expect(throws: BackupFailure.self) { try collection.restore(missing) }
            #expect(!collection.canUndoRestore)
            #expect(try base.load() == before)
            #expect(open(base).primary.record == before)
        }
    }

    @Test func damagedRecordCanBeReplacedOnlyWhenNoBackgroundRecordRemains() async throws {
        try await withStore { base, source in
            let backup = try ConfigurationBackup.read(source.exportBackup())
            let file = base.directory.appending(path: "config.json")
            let broken = Data("{".utf8)
            try broken.write(to: file)
            let damaged = open(base)
            await damaged.primary.bootstrap()
            try #require(damaged.primary.loadFailed)
            #expect(throws: BackupFailure.self) { try damaged.exportBackup() }
            let marker = base.stateDirectory.appending(path: "client.pid")
            try FileManager.default.createDirectory(at: base.stateDirectory, withIntermediateDirectories: true)
            try Data("123\n".utf8).write(to: marker)
            #expect(throws: BackupFailure.self) { try damaged.restore(backup) }
            try FileManager.default.removeItem(at: marker)
            try damaged.restore(backup)
            #expect(!open(base).primary.loadFailed)
            #expect(try Data(contentsOf: file) == broken)
            #expect(!damaged.hasBackground)
        }
    }

    @Test func staleWindowCannotHideAnotherWindowsNewEntryByRestoring() async throws {
        try await withStore { base, collection in
            let second = pair().items[1]
            let otherStore = base.child(id: UUID())
            let saved = try otherStore.save(ConfigRecord(current: second.config, entryName: second.name))
            let backup = try ConfigurationBackup.read(pair().encoded())
            #expect(throws: ConfigStoreError.conflict) { try collection.restore(backup) }
            #expect(try otherStore.load() == saved)
            let reopened = open(base)
            #expect(!reopened.canUndoRestore)
            #expect(reopened.entries.count == 2)
            #expect(reopened.entries.last?.model.record == saved)
        }
    }

    @Test func restoreAndUndoRetainInactiveWorkspaceAndRefuseUnobservedListener() async throws {
        try await withStore { base, collection in
            let original = try base.load()
            let backup = try ConfigurationBackup.read(pair().encoded())
            let pid = base.stateDirectory.appending(path: "client.pid")
            try FileManager.default.createDirectory(at: base.stateDirectory, withIntermediateDirectories: true)
            let marker = Data("987654\n".utf8)
            try marker.write(to: pid)
            #expect(throws: BackupFailure.self) { try collection.restore(backup) }
            #expect(try Data(contentsOf: pid) == marker)
            #expect(open(base).primary.record == original)
            try FileManager.default.removeItem(at: pid)
            try collection.restore(backup)
            let migrated = open(base)
            try #require(migrated.entries.count == 2)
            for entry in migrated.entries { await entry.model.bootstrap() }
            let newDirectory = migrated.primary.store.directory
            #expect(newDirectory != base.directory)
            try marker.write(to: pid)
            #expect(throws: BackupFailure.self) { try migrated.undoRestore() }
            #expect(try Data(contentsOf: pid) == marker)
            #expect(open(base).primary.store.directory == newDirectory)
            try FileManager.default.removeItem(at: pid)
            try migrated.undoRestore()
            #expect(migrated.entries.count == 1)
            #expect(migrated.primary.record == original)
            #expect(open(base).primary.record == original)
            #expect(!migrated.hasBackground)
        }
    }
}
