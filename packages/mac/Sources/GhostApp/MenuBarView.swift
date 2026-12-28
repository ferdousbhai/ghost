import AppKit
import GhostCore
import SwiftUI

public struct MenuBarLabelView: View {
    @ObservedObject var viewModel: GhostViewModel

    public init(viewModel: GhostViewModel) {
        self.viewModel = viewModel
    }

    public var body: some View {
        HStack(spacing: 3) {
            Image(systemName: viewModel.menuBarSymbolName)
            if !viewModel.forYou.items.isEmpty {
                Text("\(viewModel.forYou.items.count)")
                    .font(.caption2.monospacedDigit())
            }
        }
    }
}

public struct MenuBarView: View {
    @ObservedObject var viewModel: GhostViewModel
    let onOpenBar: () -> Void

    @State private var showAddApiKey: Bool = false
    @State private var apiProvider: String = "anthropic"
    @State private var apiBaseURL: String = ""
    @State private var apiProtocol: String = "openai"
    @State private var apiLabel: String = ""
    @State private var apiDefaultModel: String = ""
    @State private var apiKeyInput: String = ""

    public init(viewModel: GhostViewModel, onOpenBar: @escaping () -> Void) {
        self.viewModel = viewModel
        self.onOpenBar = onOpenBar
    }

    public var body: some View {
        VStack(alignment: .leading, spacing: 10) {
            headerSection

            Divider()

            accountsSection

            Divider()

            lanesSection

            Divider()

            forYouSection

            if !viewModel.localModels.isEmpty {
                Divider()
                localModelsSection
            }

            if !undoableActions.isEmpty {
                Divider()
                undoSection
            }

            Divider()

            footerSection
        }
        .padding(12)
        .frame(width: 380)
    }

    private var undoableActions: [ForYouActionEntry] {
        viewModel.forYou.recentActions.filter { $0.canUndo && !$0.undone }
    }

    // MARK: - Header

    private var headerSection: some View {
        HStack(spacing: 8) {
            VStack(alignment: .leading, spacing: 2) {
                HStack(spacing: 6) {
                    Circle()
                        .fill(viewModel.isConnected ? Color.green : Color.secondary)
                        .frame(width: 7, height: 7)
                    Text("Ghost")
                        .font(.headline)
                }
                Text(viewModel.modelBadgeText)
                    .font(.caption)
                    .foregroundStyle(viewModel.isANEModel ? Color.green : Color.secondary)
                    .lineLimit(1)
            }

            Spacer()

            Button {
                viewModel.refreshForYou(force: true)
                Task { await viewModel.refreshAll() }
            } label: {
                Image(systemName: "arrow.clockwise")
            }
            .buttonStyle(.borderless)
            .help("Refresh Ghost & For you")

            Button("Open Bar ⌥Space") {
                onOpenBar()
            }
            .buttonStyle(.borderedProminent)
            .controlSize(.small)
        }
    }

    // MARK: - Providers, Accounts & API Keys

    private var accountsSection: some View {
        VStack(alignment: .leading, spacing: 6) {
            HStack(spacing: 6) {
                Text("Providers & accounts")
                    .font(.caption.weight(.semibold))
                    .foregroundStyle(.secondary)
                Spacer()
                Button("Auto") {
                    viewModel.selectModel("default")
                }
                .buttonStyle(.bordered)
                .controlSize(.mini)
                .disabled(viewModel.isUpdatingAccount || viewModel.chosenTarget == nil)

                Button(showAddApiKey ? "Close" : "+ API key") {
                    if showAddApiKey {
                        clearApiForm()
                    }
                    showAddApiKey.toggle()
                }
                .buttonStyle(.bordered)
                .controlSize(.mini)
            }

            if let err = viewModel.errorMessage, !err.isEmpty {
                Text(err)
                    .font(.caption2)
                    .foregroundStyle(.red)
                    .lineLimit(2)
            }

            if viewModel.hasLocalRuntime || !viewModel.accounts.isEmpty {
                VStack(alignment: .leading, spacing: 4) {
                    if viewModel.hasLocalRuntime {
                        accountRow(
                            title: "Local",
                            badge: nil,
                            detail: "On this Mac",
                            active: viewModel.chosenTarget == "local"
                                || (viewModel.chosenTarget == nil && viewModel.isLocalModel),
                            onSelect: { viewModel.selectModel("local") },
                            onRemove: nil
                        )
                    }
                    ForEach(viewModel.accounts) { account in
                        let isActive = viewModel.chosenTarget == account.target
                            || (viewModel.chosenTarget == nil && account.active)
                        accountRow(
                            title: account.displayTitle,
                            badge: account.isAPI ? "API" : nil,
                            detail: account.statusDetail,
                            active: isActive,
                            onSelect: { viewModel.selectModel(account.target) },
                            onRemove: account.canRemoveInApp
                                ? {
                                    if account.isAPI {
                                        viewModel.removeApiAccount(id: account.accountId)
                                    } else {
                                        viewModel.removeSubAccount(target: account.target)
                                    }
                                }
                                : nil
                        )
                    }
                }
            }

            HStack(spacing: 6) {
                Button("+ Claude") {
                    viewModel.launchAddSubscriptionAccount(provider: "claude")
                }
                .buttonStyle(.bordered)
                .controlSize(.mini)

                Button("+ Codex") {
                    viewModel.launchAddSubscriptionAccount(provider: "codex")
                }
                .buttonStyle(.bordered)
                .controlSize(.mini)

                Button("+ Gemini") {
                    viewModel.launchAddSubscriptionAccount(provider: "agy")
                }
                .buttonStyle(.bordered)
                .controlSize(.mini)

                Spacer()
            }

            if showAddApiKey {
                addApiKeyForm
            }
        }
    }

    private func accountRow(
        title: String,
        badge: String?,
        detail: String,
        active: Bool,
        onSelect: @escaping () -> Void,
        onRemove: (() -> Void)?
    ) -> some View {
        HStack(spacing: 6) {
            Button(action: onSelect) {
                HStack(spacing: 6) {
                    Circle()
                        .fill(active ? Color.accentColor : Color.secondary.opacity(0.3))
                        .frame(width: 6, height: 6)
                    Text(title)
                        .font(.caption.weight(active ? .semibold : .regular))
                        .lineLimit(1)
                    if let badge {
                        Text(badge)
                            .font(.system(size: 9, weight: .bold))
                            .padding(.horizontal, 5)
                            .padding(.vertical, 1)
                            .background(Capsule().fill(Color.accentColor.opacity(0.16)))
                            .foregroundStyle(Color.accentColor)
                    }
                    Spacer()
                    if !detail.isEmpty {
                        Text(detail)
                            .font(.caption2)
                            .foregroundStyle(.secondary)
                            .lineLimit(1)
                    }
                }
                .padding(.horizontal, 8)
                .padding(.vertical, 5)
                .background(
                    RoundedRectangle(cornerRadius: 7, style: .continuous)
                        .fill(active ? Color.accentColor.opacity(0.12) : Color.primary.opacity(0.04))
                )
            }
            .buttonStyle(.plain)
            .disabled(viewModel.isUpdatingAccount)

            if let onRemove {
                Button {
                    onRemove()
                } label: {
                    Image(systemName: "xmark")
                        .font(.system(size: 9, weight: .semibold))
                        .foregroundStyle(.secondary)
                }
                .buttonStyle(.borderless)
                .help("Remove API key")
                .disabled(viewModel.isUpdatingAccount)
            }
        }
    }

    private var addApiKeyForm: some View {
        VStack(alignment: .leading, spacing: 6) {
            Picker("Provider", selection: $apiProvider) {
                Text("Anthropic").tag("anthropic")
                Text("OpenAI").tag("openai")
                Text("Gemini").tag("gemini")
                Text("OpenRouter").tag("openrouter")
                Text("DeepSeek").tag("deepseek")
                Text("Fireworks").tag("fireworks")
                Text("Custom").tag("custom")
            }
            .pickerStyle(.menu)
            .controlSize(.small)

            if apiProvider == "custom" {
                HStack(spacing: 6) {
                    TextField("Base URL (https://...)", text: $apiBaseURL)
                        .textFieldStyle(.roundedBorder)
                        .font(.caption)
                    Picker("", selection: $apiProtocol) {
                        Text("OpenAI").tag("openai")
                        Text("Anthropic").tag("anthropic")
                    }
                    .labelsHidden()
                    .frame(width: 92)
                    .controlSize(.small)
                }
            }

            HStack(spacing: 6) {
                TextField("Label (optional)", text: $apiLabel)
                    .textFieldStyle(.roundedBorder)
                    .font(.caption)
                TextField("Default model (optional)", text: $apiDefaultModel)
                    .textFieldStyle(.roundedBorder)
                    .font(.caption)
            }

            SecureField("API key", text: $apiKeyInput)
                .textFieldStyle(.roundedBorder)
                .font(.caption)

            HStack {
                Spacer()
                Button("Cancel") {
                    clearApiForm()
                    showAddApiKey = false
                }
                .buttonStyle(.bordered)
                .controlSize(.mini)

                Button("Save key") {
                    let key = apiKeyInput
                    let prov = apiProvider
                    let url = prov == "custom" ? apiBaseURL : nil
                    let proto = prov == "custom" ? apiProtocol : nil
                    let lbl = apiLabel
                    let model = apiDefaultModel
                    viewModel.saveApiAccount(
                        provider: prov,
                        apiKey: key,
                        label: lbl.isEmpty ? nil : lbl,
                        baseURL: url,
                        apiProtocol: proto,
                        defaultModel: model.isEmpty ? nil : model
                    ) {
                        clearApiForm()
                        showAddApiKey = false
                    }
                }
                .buttonStyle(.borderedProminent)
                .controlSize(.mini)
                .disabled(
                    viewModel.isUpdatingAccount
                        || apiKeyInput.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
                        || (apiProvider == "custom" && apiBaseURL.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
                )
            }
        }
        .padding(8)
        .background(
            RoundedRectangle(cornerRadius: 8, style: .continuous)
                .fill(Color.primary.opacity(0.05))
        )
    }

    private func clearApiForm() {
        apiKeyInput = ""
        apiLabel = ""
        apiDefaultModel = ""
        apiBaseURL = ""
    }

    // MARK: - Active & Open Lanes

    private var lanesSection: some View {
        VStack(alignment: .leading, spacing: 6) {
            HStack {
                Text("Lanes")
                    .font(.caption.weight(.semibold))
                    .foregroundStyle(.secondary)
                Spacer()
                if let count = viewModel.conversation?.runningCount, count > 0 {
                    Text("\(count) running")
                        .font(.caption2)
                        .foregroundStyle(.orange)
                }
            }

            let active = viewModel.conversation?.activeLanes ?? []
            let open = viewModel.conversation?.openLanes ?? []

            if active.isEmpty && open.isEmpty {
                Text("No active lanes")
                    .font(.caption)
                    .foregroundStyle(.tertiary)
            } else {
                ForEach(active) { lane in
                    HStack(spacing: 8) {
                        ProgressView()
                            .controlSize(.mini)
                        VStack(alignment: .leading, spacing: 1) {
                            Text(lane.lane)
                                .font(.caption.weight(.medium))
                            Text(lane.doing ?? lane.asked ?? "Working...")
                                .font(.caption2)
                                .foregroundStyle(.secondary)
                                .lineLimit(1)
                        }
                        Spacer()
                        Button("Open") {
                            viewModel.selectLane(lane.lane)
                            onOpenBar()
                        }
                        .buttonStyle(.bordered)
                        .controlSize(.mini)
                    }
                }

                ForEach(open.prefix(4)) { lane in
                    HStack(spacing: 8) {
                        Circle()
                            .fill(lane.failed ? Color.red : (lane.unread ? Color.accentColor : Color.secondary.opacity(0.35)))
                            .frame(width: 6, height: 6)
                        VStack(alignment: .leading, spacing: 1) {
                            Text(lane.title)
                                .font(.caption.weight(lane.unread ? .semibold : .regular))
                                .lineLimit(1)
                            if !lane.preview.isEmpty {
                                Text(lane.preview)
                                    .font(.caption2)
                                    .foregroundStyle(.secondary)
                                    .lineLimit(1)
                            }
                        }
                        Spacer()
                        Button("Focus") {
                            viewModel.selectLane(lane.lane)
                            onOpenBar()
                        }
                        .buttonStyle(.borderless)
                        .font(.caption2)
                    }
                }
            }
        }
    }

    // MARK: - Ranked For You Inbox

    private var forYouSection: some View {
        VStack(alignment: .leading, spacing: 6) {
            HStack {
                Text("For you")
                    .font(.caption.weight(.semibold))
                    .foregroundStyle(.secondary)
                Spacer()
                if viewModel.forYou.unavailable {
                    Text("for-youd offline")
                        .font(.caption2)
                        .foregroundStyle(.tertiary)
                } else {
                    Text("\(viewModel.forYou.items.count) open")
                        .font(.caption2)
                        .foregroundStyle(.secondary)
                }
            }

            if viewModel.forYou.items.isEmpty {
                Text(viewModel.forYou.unavailable ? "Start for-youd to triage mail, messages, and calendar items." : "All caught up.")
                    .font(.caption)
                    .foregroundStyle(.tertiary)
                    .padding(.vertical, 4)
            } else {
                ScrollView {
                    LazyVStack(alignment: .leading, spacing: 8) {
                        ForEach(viewModel.forYou.items.prefix(8)) { item in
                            forYouRow(item)
                        }
                    }
                }
                .frame(maxHeight: 230)
            }
        }
    }

    private func forYouRow(_ item: ForYouItem) -> some View {
        VStack(alignment: .leading, spacing: 4) {
            HStack(spacing: 6) {
                Text(item.source.uppercased())
                    .font(.system(size: 9, weight: .bold))
                    .padding(.horizontal, 5)
                    .padding(.vertical, 2)
                    .background(Capsule().fill(Color.accentColor.opacity(0.15)))
                    .foregroundStyle(Color.accentColor)
                if !item.from.isEmpty {
                    Text(item.from)
                        .font(.caption2)
                        .foregroundStyle(.secondary)
                        .lineLimit(1)
                }
                Spacer()
            }

            Text(item.title)
                .font(.caption.weight(.semibold))
                .lineLimit(2)

            if !item.snippet.isEmpty {
                Text(item.snippet)
                    .font(.caption2)
                    .foregroundStyle(.secondary)
                    .lineLimit(2)
            }

            HStack(spacing: 6) {
                Button("Done") {
                    viewModel.markForYouDone(item)
                }
                .buttonStyle(.bordered)
                .controlSize(.mini)

                Button("Snooze") {
                    viewModel.snoozeForYou(item, hours: 24)
                }
                .buttonStyle(.bordered)
                .controlSize(.mini)

                if item.actions.contains("archive") || item.kind == "mail" {
                    Button("Archive") {
                        viewModel.actOnForYou(item, action: "archive")
                    }
                    .buttonStyle(.bordered)
                    .controlSize(.mini)
                }

                if item.actions.contains("trash") || item.kind == "mail" {
                    Button("Trash") {
                        viewModel.actOnForYou(item, action: "trash")
                    }
                    .buttonStyle(.bordered)
                    .controlSize(.mini)
                }

                Spacer()
            }
        }
        .padding(8)
        .background(
            RoundedRectangle(cornerRadius: 8, style: .continuous)
                .fill(Color.primary.opacity(0.05))
        )
    }

    // MARK: - Pinned Local Models (models.lock)

    private var localModelsSection: some View {
        VStack(alignment: .leading, spacing: 6) {
            HStack {
                Text("Local models")
                    .font(.caption.weight(.semibold))
                    .foregroundStyle(.secondary)
                Spacer()
                if let mode = viewModel.runtimeProbe?.mode {
                    Text(mode == "in_process_coreai" ? "Core AI" : (mode == "in_process_cpu" ? "In-process CPU" : "HTTP loopback"))
                        .font(.caption2)
                        .foregroundStyle(mode == "in_process_coreai" ? Color.green : Color.secondary)
                }
            }

            ForEach(viewModel.localModels) { status in
                VStack(alignment: .leading, spacing: 4) {
                    HStack(spacing: 8) {
                        VStack(alignment: .leading, spacing: 1) {
                            Text(status.entry.name)
                                .font(.caption.weight(.medium))
                                .lineLimit(1)
                            Text(status.installed ? (status.cacheWarm ? "Installed · Warm cache" : "Installed") : ByteCountFormatter.string(fromByteCount: status.entry.bytes, countStyle: .file))
                                .font(.caption2)
                                .foregroundStyle(.secondary)
                        }
                        Spacer()
                        if viewModel.activeModelDownloadID == status.entry.id {
                            let pct = Int((viewModel.modelDownloadProgress[status.entry.id] ?? 0) * 100)
                            Text("\(pct)%")
                                .font(.caption2.monospacedDigit())
                                .foregroundStyle(.secondary)
                        } else if status.installed {
                            Button("Remove") {
                                viewModel.removeLocalModel(status.entry)
                            }
                            .buttonStyle(.bordered)
                            .controlSize(.mini)
                        } else {
                            Button(status.partialBytes > 0 ? "Resume" : "Download") {
                                viewModel.downloadLocalModel(status.entry)
                            }
                            .buttonStyle(.borderedProminent)
                            .controlSize(.mini)
                            .disabled(viewModel.activeModelDownloadID != nil)
                        }
                    }
                    if viewModel.activeModelDownloadID == status.entry.id {
                        ProgressView(value: viewModel.modelDownloadProgress[status.entry.id] ?? 0)
                            .controlSize(.mini)
                    }
                }
            }
        }
    }

    // MARK: - Undo Bar

    private var undoSection: some View {
        VStack(alignment: .leading, spacing: 4) {
            Text("Recent actions")
                .font(.caption2.weight(.semibold))
                .foregroundStyle(.secondary)
            ForEach(undoableActions.prefix(2)) { entry in
                HStack {
                    Text("\(entry.action.capitalized): \(entry.title)")
                        .font(.caption2)
                        .lineLimit(1)
                    Spacer()
                    Button("Undo") {
                        viewModel.undoForYouAction(entry)
                    }
                    .buttonStyle(.bordered)
                    .controlSize(.mini)
                }
            }
        }
    }

    // MARK: - Footer

    private var footerSection: some View {
        HStack {
            SettingsLink {
                Text("Settings...")
                    .font(.caption)
            }
            .buttonStyle(.plain)

            Spacer()

            Button("Quit Ghost") {
                NSApplication.shared.terminate(nil)
            }
            .buttonStyle(.plain)
            .font(.caption)
            .foregroundStyle(.secondary)
        }
    }
}
