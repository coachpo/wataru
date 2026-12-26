import Foundation

enum IdentityImportError: LocalizedError {
    case missingCA, privateKey

    var errorDescription: String? {
        switch self {
        case .missingCA: "请补选此出口的私有 CA。"
        case .privateKey: "文件含有私钥。请只选择信任证书和客户端凭据，私钥留在出口。"
        }
    }
}

/// 入口可以共享同一份材料；替换时只创建新版本，不改写其他入口或回退配置使用的文件。
struct IdentityLibrary: Sendable {
    private let directory: URL

    init(store: ConfigStore) {
        directory = store.storageRoot.appending(path: "Identities", directoryHint: .isDirectory)
    }

    func isManaged(_ path: String) -> Bool {
        guard !path.isEmpty else { return false }
        let file = URL(filePath: path)
        let version = file.deletingLastPathComponent()
        return ["ca.pem", "client.token"].contains(file.lastPathComponent)
            && UUID(uuidString: version.lastPathComponent) != nil
            && version.deletingLastPathComponent().path == directory.path
    }

    /// 仅用户明确选择导入后调用。校验实际副本，成功才交给表单；这不启动服务或提交配置。
    @MainActor
    func importFiles(for endpoint: Endpoint, using model: AppModel) async throws -> Endpoint {
        if endpoint.requiresPrivateCA == true && endpoint.caFile.isEmpty { throw IdentityImportError.missingCA }
        let runtime = model.store.runtime
        try await model.checkEndpoint(endpoint, runtime: runtime)
        try Task.checkCancellation()
        let version = directory.appending(path: UUID().uuidString, directoryHint: .isDirectory)
        let copy = try await stage(endpoint, at: version)
        do {
            try await model.checkEndpoint(copy, runtime: runtime)
            try Task.checkCancellation()
            return copy
        } catch {
            try? FileManager.default.removeItem(at: version)
            throw error
        }
    }

    private func stage(_ endpoint: Endpoint, at version: URL) async throws -> Endpoint {
        let fs = FileManager.default
        let permissions: [FileAttributeKey: Any] = [.posixPermissions: 0o700]
        try fs.createDirectory(at: directory, withIntermediateDirectories: true, attributes: permissions)
        try fs.createDirectory(at: version, withIntermediateDirectories: false, attributes: permissions)
        do {
            func copy(_ source: String, as name: String) throws -> String {
                let bytes = try Data(contentsOf: URL(filePath: source))
                // 证书解析器允许跳过 PEM 束中的其他区块，不能把混在其中的服务器私钥一起归档。
                guard bytes.range(of: Data("PRIVATE KEY-----".utf8)) == nil else {
                    throw IdentityImportError.privateKey
                }
                let destination = version.appending(path: name)
                guard fs.createFile(atPath: destination.path, contents: bytes, attributes: [.posixPermissions: 0o600]) else {
                    throw CocoaError(.fileWriteUnknown)
                }
                return destination.path
            }
            var result = endpoint
            if !endpoint.caFile.isEmpty { result.caFile = try copy(endpoint.caFile, as: "ca.pem") }
            result.tokenFile = try copy(endpoint.tokenFile, as: "client.token")
            return result
        } catch {
            try? fs.removeItem(at: version)
            throw error
        }
    }
}
