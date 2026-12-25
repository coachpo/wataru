import Foundation
import Testing
@testable import TwinFerry

@MainActor
struct IdentityLibraryTests {
    private let fs = FileManager.default

    private func fixture(_ body: (ConfigStore, Endpoint) async throws -> Void) async throws {
        let env = ProcessInfo.processInfo.environment
        let node = try #require(env["SIMPLE_TUNNEL_TEST_NODE"])
        let project = try #require(env["SIMPLE_TUNNEL_FIXTURE_ROOT"])
        let root = fs.temporaryDirectory.appending(path: "Identity Test \(UUID())", directoryHint: .isDirectory)
        try fs.createDirectory(at: root, withIntermediateDirectories: false)
        defer { try? fs.removeItem(at: root) }
        let store = ConfigStore(directory: root.appending(path: "app", directoryHint: .isDirectory),
                                runtime: RuntimeConfig(nodePath: node, projectPath: project))
        let ca = root.appending(path: "trust.pem")
        let token = root.appending(path: "private.token")
        try fs.copyItem(at: URL(filePath: project + "/test/fixtures/tls-ca.pem"), to: ca)
        try Data((String(repeating: "A", count: 43) + "\n").utf8).write(to: token)
        try await body(store, Endpoint(name: "测试", serverName: "localhost", caFile: ca.path, tokenFile: token.path))
    }

    @Test func managedIdentitySurvivesRelocationAndIndependentReplacement() async throws {
        try await fixture { store, source in
            let library = IdentityLibrary(store: store)
            let model = AppModel(store: store)
            let imported = try await library.importFiles(for: source, using: model)
            #expect(imported.id == source.id)
            #expect(!library.isManaged(source.caFile))
            #expect(library.isManaged(imported.caFile) && library.isManaged(imported.tokenFile))
            for path in [imported.caFile, imported.tokenFile] {
                let info = try fs.attributesOfItem(atPath: path)
                #expect(info[.posixPermissions] as? Int == 0o600)
            }
            let version = URL(filePath: imported.caFile).deletingLastPathComponent()
            let attributes = try fs.attributesOfItem(atPath: version.path)
            #expect(attributes[.posixPermissions] as? Int == 0o700)
            let record = ConfigRecord(current: Configuration(endpoints: [imported]))
            _ = try store.save(record)
            let nextStore = ConfigStore(directory: store.directory.appending(path: "entries/\(UUID())"),
                                        runtime: store.runtime, isAdditional: true)
            let other = IdentityLibrary(store: nextStore)
            #expect(other.isManaged(imported.tokenFile))
            var replacement = source
            replacement.caFile = ""
            let newBytes = Data(String(repeating: "B", count: 42).appending("A").utf8)
            try newBytes.write(to: URL(filePath: source.tokenFile))
            let separate = try await other.importFiles(for: replacement, using: AppModel(store: nextStore))
            #expect(separate.caFile.isEmpty)
            #expect(library.isManaged(separate.tokenFile))
            #expect(separate.tokenFile != imported.tokenFile)
            let firstBytes = try Data(contentsOf: URL(filePath: imported.tokenFile))
            #expect(firstBytes == Data((String(repeating: "A", count: 43) + "\n").utf8))
            let secondBytes = try Data(contentsOf: URL(filePath: separate.tokenFile))
            #expect(secondBytes == newBytes)
            try fs.removeItem(atPath: source.caFile)
            try fs.removeItem(atPath: source.tokenFile)
            let reopened = AppModel(store: store)
            let endpoint = try #require(reopened.config.endpoints.first)
            try await reopened.checkEndpoint(endpoint, runtime: store.runtime)
        }
    }

    @Test func missingPrivateCAAndMixedKeyAreNotImported() async throws {
        try await fixture { store, source in
            let model = AppModel(store: store)
            let library = IdentityLibrary(store: store)
            var missing = source
            missing.caFile = ""
            missing.requiresPrivateCA = true
            do {
                _ = try await library.importFiles(for: missing, using: model)
                Issue.record("缺少所需 CA 时不应切换到默认信任")
            } catch IdentityImportError.missingCA {}
            let url = URL(filePath: source.caFile)
            var bytes = try Data(contentsOf: url)
            bytes.append(Data("\n-----BEGIN PRIVATE KEY-----\ninvalid\n-----END PRIVATE KEY-----\n".utf8))
            try bytes.write(to: url)
            do {
                _ = try await library.importFiles(for: source, using: model)
                Issue.record("不应导入附带私钥区块的证书文件")
            } catch IdentityImportError.privateKey {}
            let versions = try fs.contentsOfDirectory(atPath: store.directory.appending(path: "Identities").path)
            #expect(versions.isEmpty)
        }
    }

    @Test func rejectedStagedCopyLeavesNoFiles() async throws {
        try await fixture { store, source in
            let control = SimulatedControl()
            control.fileCheck = { request in
                if request.identity != source { throw DesktopError.offline }
            }
            let model = AppModel(store: store, control: control)
            do {
                _ = try await IdentityLibrary(store: store).importFiles(for: source, using: model)
                Issue.record("未通过副本验证")
            } catch is DesktopError {}
            #expect(control.actions == [.identity, .identity])
            let versions = try fs.contentsOfDirectory(atPath: store.directory.appending(path: "Identities").path)
            #expect(versions.isEmpty)
            #expect(fs.fileExists(atPath: source.tokenFile))
        }
    }
}
