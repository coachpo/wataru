import Foundation
import SwiftUI

struct RawLog: Sendable {
    let lines: [String]
    let clipped: Bool

    // client.log 持续追加且没有内建轮转；预览只从文件尾部读取。
    static func read(_ file: URL) throws -> RawLog {
        let handle: FileHandle
        do {
            handle = try FileHandle(forReadingFrom: file)
        } catch {
            // FileHandle 打开目录也可能报 fileNoSuchFile。只把确实不存在的日志视为空快照。
            do {
                _ = try FileManager.default.attributesOfItem(atPath: file.path)
            } catch CocoaError.fileReadNoSuchFile {
                return RawLog(lines: [], clipped: false)
            }
            throw error
        }
        defer { try? handle.close() }
        let length = try handle.seekToEnd()
        let count = min(length, 256 * 1_024)
        try handle.seek(toOffset: length - count)
        let bytes = try handle.read(upToCount: Int(count)) ?? Data()
        let body = String(decoding: bytes, as: UTF8.self)
        let lines = body.split(separator: "\n", omittingEmptySubsequences: false)
        let visible = body.hasSuffix("\n") || body.isEmpty ? lines.dropLast() : lines[...]
        return RawLog(lines: visible.map(String.init), clipped: length > count)
    }
}

struct RawLogView: View {
    @Environment(\.dismiss) private var dismiss
    let file: URL
    @State private var content: RawLog?
    @State private var error: String?
    @State private var revision = 0

    var body: some View {
        VStack(alignment: .leading, spacing: 12) {
            HStack {
                Text("原始日志").font(.title2.bold())
                Spacer()
                Button("刷新", systemImage: "arrow.clockwise") { revision += 1 }
            }
            Text("client.log · 保留原始时间和地址，仅供本机查看。")
                .foregroundStyle(Palette.secondary)
            if let error {
                Label(error, systemImage: "exclamationmark.triangle")
                    .foregroundStyle(Palette.failure)
                Spacer()
            } else if let content {
                if content.clipped {
                    Text("仅预览末尾 256 KiB，首行可能不完整。").foregroundStyle(Palette.warning)
                }
                if content.lines.isEmpty {
                    Text("暂无记录").foregroundStyle(Palette.secondary)
                    Spacer()
                } else {
                    ScrollView {
                        LazyVStack(alignment: .leading, spacing: 6) {
                            ForEach(content.lines.indices, id: \.self) { i in
                                Text(verbatim: content.lines[i])
                                    .font(.system(.callout, design: .monospaced))
                                    .fixedSize(horizontal: false, vertical: true)
                            }
                        }
                        .frame(maxWidth: .infinity, alignment: .leading)
                        .padding(12)
                    }
                    .defaultScrollAnchor(.bottom)
                    .activityTable()
                }
            } else {
                ProgressView().frame(maxWidth: .infinity, maxHeight: .infinity)
            }
            HStack {
                Spacer()
                Button("关闭") { dismiss() }.keyboardShortcut(.cancelAction)
            }
        }
        .padding(20)
        .frame(width: 640, height: 420)
        .task(id: revision) {
            error = nil
            let file = file
            do {
                let snapshot = try await Task.detached { try RawLog.read(file) }.value
                if !Task.isCancelled { content = snapshot }
            } catch {
                if !Task.isCancelled { self.error = "无法读取日志，请检查访问权限或重试。" }
            }
        }
    }
}
