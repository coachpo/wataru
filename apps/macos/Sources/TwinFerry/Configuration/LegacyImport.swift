import Foundation

/// 只解码已确认的业务配置。启动事务、引导草稿、进程归属和运行路径不属于新应用。
private struct LegacyRecord: Decodable {
    let version: String
    let current: Saved

    struct Saved: Decodable {
        let proxy: ProxyConfig
        let limits: Limits
        let endpoints: [Endpoint]
        let routes: [SavedRoute]
        let selectedRouteID: String?
        let probes: ProbeOptions
        let preferences: Preferences
    }

    // 在旧格式中 cloudflare 和 uu 是外部映射，只有 uuRemote 是内置客户端。
    // 直接解码成当前的 Transport 会把 uu 和普通 TCP 合并，无法再区分。
    struct SavedRoute: Decodable {
        enum Kind: String, Decodable { case cloudflare, uu, uuRemote, tcp }
        let id, name, endpointID, dialHost, dialPort: String
        let transport: Kind
        let uu: UUDestination?

        var migrated: Route {
            var route = Route(id: id, name: name, endpointID: endpointID,
                              dialHost: dialHost, dialPort: dialPort)
            switch transport {
            case .cloudflare: route.externalProvider = .cloudflare
            case .uu: route.externalProvider = .uu
            case .uuRemote:
                route.transport = .uu
                route.uu = uu
            case .tcp: break
            }
            return route
        }
    }
}

enum LegacyImportError: LocalizedError {
    case unavailable, running, missing, invalid

    var errorDescription: String? {
        switch self {
        case .unavailable: "只有尚未配置出口且未导入过的 TwinFerry 可以导入。"
        case .running: "旧应用仍有后台记录，请先用 Simple Tunnel 确认并停止旧服务。"
        case .missing: "未找到 Simple Tunnel 的 config.json。"
        case .invalid: "旧配置不完整或没有已保存的出口，请在旧应用中核对。"
        }
    }
}

extension ConfigRecord {
    var canImportLegacy: Bool {
        importedLegacy != true && pending == nil && current.endpoints.isEmpty && current.routes.isEmpty
    }
}

extension ConfigStore {
    /// 调用方确认后才检查同一用户的旧目录；不启动旧程序、不打开身份文件或账号数据。
    func importingLegacy(into record: ConfigRecord) throws -> ConfigRecord {
        guard record.canImportLegacy else { throw LegacyImportError.unavailable }
        let source = storageRoot.deletingLastPathComponent().appending(path: "Simple Tunnel", directoryHint: .isDirectory)
        do {
            _ = try FileManager.default.attributesOfItem(atPath: source.appending(path: "state/client.pid").path)
            throw LegacyImportError.running
        } catch CocoaError.fileReadNoSuchFile {
            // PID 文件只作为“请先停止”的依据，不能据此操作旧进程。
        }
        let legacy: LegacyRecord
        do {
            let bytes = try Data(contentsOf: source.appending(path: "config.json"))
            legacy = try JSONDecoder().decode(LegacyRecord.self, from: bytes)
        } catch CocoaError.fileReadNoSuchFile {
            throw LegacyImportError.missing
        } catch is DecodingError {
            throw LegacyImportError.invalid
        }
        let current = legacy.current
        guard !legacy.version.isEmpty, !current.endpoints.isEmpty else {
            throw LegacyImportError.invalid
        }
        var config = Configuration(runtime: runtime, proxy: current.proxy, limits: current.limits,
                                   endpoints: current.endpoints, routes: current.routes.map(\.migrated),
                                   selectedRouteID: current.selectedRouteID, probes: current.probes,
                                   preferences: current.preferences)
        // 新应用的登录项需要单独选择。迁移不能自动接管系统，也不能把原有代理目标改成直连。
        config.preferences.launchAtLogin = record.current.preferences.launchAtLogin
        config.policy.mode = .proxy
        config.routePolicy = .locked
        return ConfigRecord(version: record.version, current: config, importedLegacy: true, entryName: record.entryName)
    }
}
