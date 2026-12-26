import SwiftUI
import Testing
@testable import TwinFerry

@MainActor
struct BackupControlsTests {
    @Test func previewRequiresStoppedEntriesAndRestoresWithoutOldFileReferences() async throws {
        let directory = FileManager.default.temporaryDirectory.appending(path: UUID().uuidString)
        defer { try? FileManager.default.removeItem(at: directory) }
        let store = ConfigStore(directory: directory)
        let endpoint = Endpoint(name: "测试出口", serverName: "exit.test",
                                caFile: "/old/test.pem", tokenFile: "/old/client.token")
        let route = Route(name: "映射", endpointID: endpoint.id, dialPort: "60311")
        var config = Configuration(proxy: ProxyConfig(listenPort: "60310"), endpoints: [endpoint],
                                   routes: [route], selectedRouteID: route.id)
        config.routePolicy = .locked
        config.policy.mode = .proxy
        _ = try store.save(ConfigRecord(current: config, entryName: "本机入口"))
        let collection = EntryCollection(store: store) { AppModel(store: $0, control: SimulatedControl()) }
        defer { collection.endMonitoring() }
        let original = collection.primary
        await original.bootstrap()

        let ui = MountedConsole(original, content: BackupControls())
        defer { ui.unmount() }
        try await ui.waitUntil { ui.enabled("导出配置…") && ui.enabled("恢复配置…") }
        #expect(ui.button("切回上次配置…") == nil)

        var backup = try ConfigurationBackup.read(collection.exportBackup())
        backup.items[0].name = "迁入的入口"
        var closed = false
        let preview = MountedConsole(original, content: BackupPreview(collection: collection, backup: backup) { closed = true })
        defer { preview.unmount() }
        try await preview.waitUntil { preview.enabled("恢复全部入口") }
        #expect(preview.button("选择测试出口的客户端凭据") != nil)
        #expect(preview.button("选择测试出口的信任证书") != nil)
        #expect(preview.labels.contains { $0.contains("通用 TCP") && $0.contains("127.0.0.1:60311") })
        #expect(!preview.labels.contains { $0.contains("外部客户端") || $0.contains("重选设备") })

        original.start()
        await original.operation?.value
        try #require(original.snapshot.state == .listening)
        try await preview.waitUntil { !preview.enabled("恢复全部入口") }
        try await ui.waitUntil { !ui.enabled("恢复配置…") }
        #expect(collection.primary === original)
        original.requestStop()
        let stop = try #require(original.confirmation)
        original.confirmation = nil
        stop.perform()
        await original.operation?.value

        try await preview.waitUntil { preview.enabled("恢复全部入口") }
        let button = try #require(preview.button("恢复全部入口"))
        try #require(button.accessibilityPerformPress?() == true)
        try await preview.waitUntil { collection.canUndoRestore }
        #expect(closed)
        #expect(collection.entries[0].name == "迁入的入口")
        let restored = try #require(collection.primary.config.selectedEndpoint)
        #expect(restored.caFile.isEmpty && restored.requiresPrivateCA == true)
        #expect(restored.tokenFile.isEmpty)
        #expect(collection.primary.config.selectedRoute == route)
        #expect(collection.primary.config.launchConfig == nil)
        #expect(!collection.hasBackground)
        #expect(try store.load().current.selectedEndpoint == endpoint)

        let restoredUI = MountedConsole(collection.primary, content: BackupControls())
        defer { restoredUI.unmount() }
        try await restoredUI.waitUntil { restoredUI.button("切回上次配置…") != nil }
    }
}
