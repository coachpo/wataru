import Foundation

extension EntryCollection {
    private var backupBlocker: String? {
        if let workspaceIssue { return workspaceIssue }
        if stoppingAll { return "请等待所有入口停止。" }
        for entry in entries {
            let model = entry.model
            if model.busy || model.record.pending != nil || model.needsReload ||
                model.saveFailed || model.dirty || model.recovery != nil || model.cancellationNeedsSave {
                return "请先完成“\(entry.name)”的编辑或恢复。"
            }
        }
        return nil
    }

    var restoreBlocker: String? {
        if localTun.ownsCapture { return "恢复前请停止本地 TUN。" }
        if let backupBlocker { return backupBlocker }
        if entries.contains(where: {
            (!$0.model.loadFailed && $0.model.snapshot.state != .absent) ||
                $0.model.uu.isSigningIn || $0.model.probe.isRunning
        }) { return "恢复前请停止所有入口，结束登录或检查。" }
        return nil
    }

    var canUndoRestore: Bool { workspace.version != nil }

    func exportBackup() throws -> Data {
        if let backupBlocker { throw BackupFailure(backupBlocker) }
        guard !entries.contains(where: { $0.model.loadFailed }) else {
            throw BackupFailure("有入口配置未能载入，无法导出完整备份。")
        }
        return try ConfigurationBackup(items: entries.map { entry in
            let record = entry.model.record
            var config = record.current
            if let review = record.restoreReview {
                if config.capture.mode == .manual { config.capture = review.capture }
                if review.startOnOpen { config.preferences.startOnOpen = true }
            }
            return .init(name: entry.name, config: config)
        }).encoded()
    }

    func ensureStopped(_ items: [ProxyEntry]) throws {
        for entry in items {
            let model = entry.model
            guard try model.capture.activeLease() == nil else {
                throw BackupFailure("请先确认“\(entry.name)”的网络接管已恢复，配置未被其他窗口修改。")
            }
            do {
                _ = try FileManager.default.attributesOfItem(atPath: model.stateDir.appending(path: "client.pid").path)
                throw BackupFailure("“\(entry.name)”仍有后台记录，请核对后重试。")
            } catch CocoaError.fileReadNoSuchFile {}
            do {
                let saved = try model.store.load()
                guard !model.loadFailed, saved.version == model.record.version else { throw ConfigStoreError.conflict }
            } catch let error as ConfigStoreError where model.loadFailed && (error == .invalid || error == .newer) {
                // 只允许另建工作区，不导出、不重写损坏的原件，也不跳过上面的租约和 PID 核对。
                continue
            }
        }
    }

    func restore(_ backup: ConfigurationBackup) throws {
        if let restoreBlocker { throw BackupFailure(restoreBlocker) }
        try backup.validate()
        let next = WorkspaceIndex(current: UUID(), previous: workspace.current, version: UUID())
        do {
            try next.stage(backup.items, in: base)
            try activateWorkspace(next, expectedCount: backup.items.count)
        } catch {
            // 仅回收本次生成、未发布的目录。已有工作区不参与原地替换。
            if let id = next.current, (try? WorkspaceIndex.read(base))?.current != id {
                try? FileManager.default.removeItem(at: next.store(base).directory)
            }
            throw error
        }
    }

    func undoRestore() throws {
        if let restoreBlocker { throw BackupFailure(restoreBlocker) }
        guard canUndoRestore else { throw ConfigStoreError.invalid }
        try activateWorkspace(WorkspaceIndex(current: workspace.previous, previous: workspace.current, version: UUID()))
    }
}
