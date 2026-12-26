import AppKit
import SwiftUI
import UniformTypeIdentifiers

struct SubscriptionEditor: View {
    @Environment(SubscriptionStore.self) private var store
    let original: SubscriptionDraft
    let checkNow: Bool
    let settings: LocalTunSettings
    let collection: EntryCollection
    let close: () -> Void

    @State private var input: SubscriptionInput
    @State private var review = SubscriptionReview()
    @State private var pending = false
    @State private var confirmDiscard = false
    @State private var requested = false

    init(original: SubscriptionDraft, checkNow: Bool, settings: LocalTunSettings,
         collection: EntryCollection, close: @escaping () -> Void) {
        self.original = original
        self.checkNow = checkNow
        self.settings = settings
        self.collection = collection
        self.close = close
        _input = State(initialValue: SubscriptionInput(original))
    }

    private var preview: SubscriptionPreview? { store.preview.flatMap { $0.draft.id == original.id ? $0 : nil } }
    private var busy: Bool { pending || store.busy || collection.localTun.busy }
    private var edited: Bool { input != SubscriptionInput(original) || preview != nil }

    private var canContinue: Bool {
        guard !busy else { return false }
        guard let preview else { return input.candidate != nil && input.downloadIssue(in: collection) == nil }
        guard preview.ready else { return review.approvedAll(preview.providers) }
        return !preview.policies.isEmpty && preview.policies.allSatisfy {
            review.valid($0, in: collection, settings: settings)
        }
    }

    private var title: String {
        if let preview { return preview.ready ? "预览规则变更" : "确认关联规则集" }
        return store.sources.contains(where: { $0.id == original.id }) ? "编辑规则源" : "添加规则源"
    }

    private var action: String {
        guard let preview else { return "读取并预览" }
        return preview.ready ? "确认并保存" : "读取已确认的规则集"
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 14) {
            HStack {
                Text(title).font(.title2.bold())
                Spacer()
                if busy { ProgressView().controlSize(.small) }
            }
            ScrollView {
                VStack(alignment: .leading, spacing: 12) {
                    if let preview {
                        if preview.ready {
                            summary(preview)
                            SubscriptionMappingList(preview: preview, review: $review, settings: settings,
                                                    collection: collection)
                        }
                        if !preview.providers.isEmpty {
                            SubscriptionProviderList(providers: preview.providers, review: $review) {
                                chooseFile(for: $0)
                            }
                        }
                    } else {
                        SubscriptionInputFields(input: $input, collection: collection, choose: { chooseFile() })
                    }
                }
                .disabled(busy)
                .padding(3)
            }
            .scrollBounceBehavior(.basedOnSize)
            .id(preview?.ready)
            if requested, let issue = store.issue { FieldNote(issue, warning: true) }
            FormFooter(saveTitle: action, canSave: canContinue, action: next) {
                Button("取消") {
                    if edited { confirmDiscard = true } else { close() }
                }
                .disabled(busy)
                .keyboardShortcut(.cancelAction)
                if preview != nil {
                    Button("返回编辑") {
                        store.cancelPreview()
                        review = SubscriptionReview()
                        requested = false
                    }
                    .disabled(busy)
                }
                Spacer()
            }
        }
        .padding(20)
        .frame(width: 638, height: 508)
        .background(Palette.canvas)
        .interactiveDismissDisabled(busy || edited)
        .task {
            if checkNow && !requested && !busy {
                await request { await store.refresh(original.id) }
            }
        }
        .onDisappear {
            if preview != nil { store.cancelPreview() }
        }
        .confirmationDialog("放弃本次编辑和预览？", isPresented: $confirmDiscard, titleVisibility: .visible) {
            Button("继续编辑", role: .cancel) {}
            Button("放弃更改", role: .destructive, action: close)
        }
    }

    private func summary(_ preview: SubscriptionPreview) -> some View {
        VStack(alignment: .leading, spacing: 8) {
            Text(preview.draft.name).font(.headline)
            HStack(spacing: 16) {
                Text("\(preview.oldCount) → \(preview.newCount) 条规则").fontWeight(.medium)
                Label("新增 \(preview.added)", systemImage: "plus.circle").foregroundStyle(Palette.positive)
                Label("移除 \(preview.removed)", systemImage: "minus.circle").foregroundStyle(Palette.warning)
            }
            .monospacedDigit()
            if preview.orderChanged {
                FieldNote("匹配顺序发生变化。即使规则数量不变，也可能改变首条命中。", warning: true)
            }
            if collection.localTun.isRunning {
                FieldNote("保存后仅影响新连接。使用新入口前，请先停止本地 TUN。")
            }
        }
    }

    private func chooseFile(for provider: String? = nil) {
        guard let window = NSApp.keyWindow else { return }
        let panel = NSOpenPanel()
        panel.title = provider.map { "选择「\($0)」的规则集" } ?? "选择配置或规则集"
        panel.allowedContentTypes = [.data]
        panel.canChooseDirectories = false
        panel.allowsMultipleSelection = false
        panel.resolvesAliases = false
        panel.beginSheetModal(for: window) { response in
            guard response == .OK, let url = panel.url, url.isFileURL else { return }
            if let provider { review.files[provider] = url }
            else { input.select(url) }
        }
    }

    private func next() {
        guard canContinue else { return }
        if let preview {
            if preview.ready {
                let mapping = review.mapping
                Task {
                    guard !busy else { return }
                    pending = true
                    await store.apply(mapping: mapping)
                    pending = false
                    if store.issue == nil, store.preview == nil { close() }
                }
            } else {
                let approval = review
                Task {
                    await request {
                        await store.resolveProviders(approved: approval.approved, files: approval.files)
                    }
                }
            }
        } else if let draft = input.candidate {
            Task { await request { await store.prepare(draft) } }
        }
    }

    private func request(_ update: () async -> Void) async {
        guard !busy else { return }
        pending = true
        requested = true
        await update()
        if let preview, store.issue == nil { review = SubscriptionReview(preview) }
        pending = false
    }
}
