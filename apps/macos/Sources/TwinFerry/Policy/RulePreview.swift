import SwiftUI

struct RulePreview: View {
    private struct Input: Equatable {
        var host = ""
        var app = ""
        var port = "443"

        var valid: Bool {
            !host.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty &&
                (1...65535).contains(Int(port) ?? 0)
        }
    }

    @Environment(AppModel.self) private var model
    @State private var draft = Input()
    @State private var request: Input?
    @State private var attempt = 0
    @State private var result: PolicyPreview?
    @State private var error: String?
    let profile: PolicyProfile
    let version: String?

    private var waiting: Bool { request != nil && result == nil && error == nil }

    var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 14) {
                FormCaption("使用当前草稿预览")
                GroupCard {
                    TextSetting("域名或 IP", field: "previewHost", value: $draft.host,
                                placeholder: "example.com 或 2001:db8::1", errors: [:])
                    Divider()
                    TextSetting("目标端口", field: "previewPort", value: $draft.port, placeholder: "443",
                                errors: (1...65535).contains(Int(draft.port) ?? 0) ? [:] : ["previewPort": "端口应为 1–65535。"],
                                inputWidth: 120)
                    Divider()
                    TextSetting("来源应用（可选）", field: "previewApp", value: $draft.app,
                                placeholder: "应用签名标识", errors: [:])
                }
                HStack {
                    FieldNote("预览不拨号，不检查线路或临时学习结果。实际命中取决于接管时可见的信息。")
                    Spacer()
                    Button("预览结果", action: run)
                        .controlSize(.large)
                        .disabled(!draft.valid || waiting)
                }
                if waiting { ProgressView().controlSize(.small) }
                if let error { FieldNote(error, warning: true) }
                if let result, let decision = result.decision { outcome(decision, version: result.version) }
            }
            .padding(3)
            .onSubmit { run() }
        }
        .scrollBounceBehavior(.basedOnSize)
        .onChange(of: draft) { invalidate() }
        .onChange(of: profile) { invalidate() }
        .onChange(of: version) { if let result, result.version != version { invalidate() } }
        .task(id: attempt) {
            guard let request else { return }
            do {
                let app = request.app.trimmingCharacters(in: .whitespacesAndNewlines)
                let preview = try await model.preview(
                    profile, host: request.host.trimmingCharacters(in: .whitespacesAndNewlines),
                    app: app.isEmpty ? nil : app, port: Int(request.port)
                )
                guard !Task.isCancelled, self.request == request else { return }
                if preview.decision != nil { result = preview }
                else { error = "未取得策略结果。" }
            } catch {
                guard !Task.isCancelled, self.request == request else { return }
                self.error = error.localizedDescription
            }
        }
    }

    private func outcome(_ decision: PolicyPreview.Decision, version: String) -> some View {
        VStack(alignment: .leading, spacing: 8) {
            Text(decision.action.title).font(.title3.bold())
            Text(decision.reason)
            if let ruleID = decision.ruleID, let index = profile.rules.firstIndex(where: { $0.id == ruleID }) {
                let rule = profile.rules[index]
                Text("命中第 \(index + 1) 条 · \(rule.type.title) · \(rule.value)")
            }
            if decision.action != .direct {
                let route = model.config.routes.first { $0.id == decision.routeID }
                let endpointID = decision.endpointID ?? route?.endpointID ?? model.config.selectedRoute?.endpointID
                let endpoint = model.config.endpoints.first { $0.id == endpointID }
                Text("代理出口：\(endpoint?.name ?? "未知")")
                let selection = model.snapshot.metrics?.routingTitle ?? model.config.routePolicy.title
                Text("线路：\(route?.name ?? (decision.routeID == nil ? selection : "未知"))")
            }
            Text("数据库 \(version)").font(.callout).foregroundStyle(Palette.secondary)
        }
        .frame(maxWidth: .infinity, alignment: .leading)
        .textSelection(.enabled)
        .padding(14)
        .background(Palette.hint, in: .rect(cornerRadius: 10))
    }

    private func invalidate() {
        request = nil
        result = nil
        error = nil
    }

    private func run() {
        guard draft.valid, !waiting else { return }
        invalidate()
        request = draft
        attempt += 1
    }
}
