import SwiftUI

/// 显示名不影响校验结果。同路径重新选择可能意味着文件内容已更新。
private struct FileInputs: Equatable {
    let runtime: RuntimeConfig
    let endpointID: String?
    let serverName: String?
    let caFile: String?
    let tokenFile: String?
    let revision: Int

    init(_ runtime: RuntimeConfig, _ endpoint: Endpoint?, _ revision: Int) {
        self.runtime = runtime
        endpointID = endpoint?.id
        serverName = endpoint?.serverName
        caFile = endpoint?.caFile
        tokenFile = endpoint?.tokenFile
        self.revision = revision
    }
}

struct FileCheck {
    fileprivate var verified: FileInputs?
    var checking = false
    var version: String?
    var errors = [String: String]()

    func ready(runtime: RuntimeConfig, endpoint: Endpoint? = nil, revision: Int) -> Bool {
        verified == FileInputs(runtime, endpoint, revision)
    }
}

private struct FileCheckModifier: ViewModifier {
    private struct CheckRequest: Equatable {
        let inputs: FileInputs
        let reviewID: UUID?
    }

    @Environment(AppModel.self) private var model
    let runtime: RuntimeConfig
    let endpoint: Endpoint?
    let revision: Int
    @Binding var state: FileCheck

    func body(content: Content) -> some View {
        let inputs = FileInputs(runtime, endpoint, revision)
        // 启动命令验证的是提交值。独立草稿仍以自己的输入和本次文件复核为准。
        let reviewID = model.fileReviewID(for: runtime)
        content.task(id: CheckRequest(inputs: inputs, reviewID: reviewID)) {
            let observed = model.rejectedField
            state = FileCheck()
            guard runtime.errors.isEmpty else { return }
            if let endpoint, endpoint.errors.keys.contains(where: { $0 != "name" }) { return }

            state.checking = true
            do {
                let version: String?
                if let endpoint {
                    try await Task.sleep(for: .milliseconds(250))
                    try await model.checkEndpoint(endpoint, runtime: runtime)
                    version = nil
                } else {
                    version = try await model.checkRuntime(runtime)
                }
                guard !Task.isCancelled, reviewID == model.fileReviewID(for: runtime) else { return }
                state = FileCheck(verified: inputs, version: version)
                model.acceptFileCheck(observed, runtime: runtime, endpoint: endpoint)
            } catch {
                guard !Task.isCancelled, reviewID == model.fileReviewID(for: runtime) else { return }
                let field = (error as? DesktopError)?.field ?? (endpoint == nil ? "nodePath" : "tokenFile")
                state = FileCheck(errors: [field: error.localizedDescription])
            }
        }
    }
}

extension View {
    func checkFiles(
        runtime: RuntimeConfig, endpoint: Endpoint? = nil,
        revision: Int, state: Binding<FileCheck>
    ) -> some View {
        modifier(FileCheckModifier(runtime: runtime, endpoint: endpoint, revision: revision, state: state))
    }
}

extension WizardDraft {
    var hasCheckTarget: Bool { proxy.isFixed || !probes.connect.url.isEmpty }

    /// 固定模式不使用代理检查选项。代理模式检查目标留空表示只保存配置。
    var routeErrors: [String: String] {
        let candidate = Configuration(proxy: proxy, endpoints: [endpoint], routes: [route],
                                      selectedRouteID: route.id, capture: capture)
        var result = candidate.errors(for: route)
        result.merge(proxy.errors, uniquingKeysWith: { first, _ in first })
        if proxy.isFixed { return result }
        result["capture"] = capture.validationError ?? candidate.tunnelDNSRequirement
        let target = probes.connect
        if !target.url.isEmpty { result["url"] = target.urlError(for: .connect) }
        result["expectedStatus"] = target.statusError
        return result
    }
}
