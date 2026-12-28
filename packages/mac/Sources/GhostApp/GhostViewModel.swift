import AppKit
import Combine
import Foundation
import GhostCore

@MainActor
public final class GhostViewModel: ObservableObject {
    @Published public var ghostSummary: GhostSummary?
    @Published public var conversation: GhostConversation?
    @Published public var messages: [GhostTranscriptMessage] = []
    @Published public var forYou: ForYouSnapshot = ForYouSnapshot()

    @Published public var promptText: String = ""
    @Published public var selectedLane: String = "main"
    @Published public var isStreaming: Bool = false
    @Published public var streamingText: String = ""
    @Published public var activeToolLabel: String?
    @Published public var activeQuestion: GhostQuestion?
    @Published public var latestSources: [GhostSourceCard] = []
    @Published public var errorMessage: String?
    @Published public var isConnected: Bool = false
    @Published public var isUpdatingAccount: Bool = false
    @Published public var availableModels: [GhostListedModel] = []
    @Published public var isLoadingModels: Bool = false
    @Published public var localModels: [LocalModelStatus] = []
    @Published public var modelDownloadProgress: [String: Double] = [:]
    @Published public var activeModelDownloadID: String?
    @Published public var runtimeProbe: LiteRTRuntimeProbe?

    private var client: GhostClient?
    private let modelManager = ModelDownloadManager()
    private var eventsTask: Task<Void, Never>?
    private var turnTask: Task<Void, Never>?
    private var modelDownloadTask: Task<Void, Never>?

    public init() {
        self.client = try? GhostClient()
        loadCachedState()
    }

    public var modelBadgeText: String {
        if let summary = ghostSummary, let info = summary.model.info {
            let label = info.account.flatMap { acctId in
                summary.accounts.first(where: { $0.accountId == acctId && (info.auth == nil || $0.auth == info.auth) })?.label
            }
            return info.badgeLabel(accountLabel: label)
        }
        if let state = client?.readCachedStateFile(), let info = state.model?.info {
            return info.badgeLabel
        }
        return isConnected ? "No model" : "Offline"
    }

    public var isANEModel: Bool {
        ghostSummary?.model.info?.isANE ?? false
    }

    public var isLocalModel: Bool {
        ghostSummary?.model.info?.isLocal ?? false
    }

    public var accounts: [GhostAccountSummary] {
        ghostSummary?.accounts ?? []
    }

    public var chosenTarget: String? {
        ghostSummary?.model.info?.chosen
    }

    public var hasLocalRuntime: Bool {
        ghostSummary?.runtimes.contains(where: { $0.id == "local" && $0.available == true }) == true
    }

    public var modelOrder: [String] {
        ghostSummary?.modelOrder ?? []
    }

    public var menuBarSymbolName: String {
        if activeQuestion != nil || conversation?.question != nil {
            return "questionmark.circle.fill"
        }
        if isStreaming || conversation?.running == true {
            return "sparkles"
        }
        if !forYou.items.isEmpty || (conversation?.unread == true) {
            return "bubble.left.and.exclamationmark.bubble.right.fill"
        }
        return isConnected ? "sparkle" : "sparkle.magnifyingglass"
    }

    public var laneChoices: [String] {
        var lanes: [String] = ["main"]
        if let conv = conversation {
            for active in conv.activeLanes where !lanes.contains(active.lane) {
                lanes.append(active.lane)
            }
            for open in conv.openLanes where !lanes.contains(open.lane) {
                lanes.append(open.lane)
            }
        }
        return lanes
    }

    public func start() {
        if client == nil {
            client = try? GhostClient()
        }
        refreshLocalModels()
        Task { await refreshAll() }
        startEventSubscription()
    }

    public func stopSubscriptions() {
        eventsTask?.cancel()
        eventsTask = nil
        turnTask?.cancel()
        turnTask = nil
        modelDownloadTask?.cancel()
        modelDownloadTask = nil
    }

    public func refreshAll() async {
        if client == nil {
            client = try? GhostClient()
        }
        guard let client else {
            isConnected = false
            return
        }

        async let ghostReq: GhostSummary? = try? client.fetchGhost()
        async let convReq: GhostConversation? = try? client.fetchConversation()
        async let txReq: GhostTranscriptPage? = try? client.fetchTranscript(
            limit: 40,
            tail: true,
            lane: selectedLane == "main" ? nil : selectedLane
        )
        async let fyReq: ForYouSnapshot? = try? client.fetchForYou()

        let (summary, conv, transcript, fy) = await (ghostReq, convReq, txReq, fyReq)
        if let summary {
            self.ghostSummary = summary
            self.isConnected = true
        }
        if let conv {
            self.conversation = conv
            self.isConnected = true
            if let q = conv.question {
                self.activeQuestion = q
            } else if !self.isStreaming {
                self.activeQuestion = nil
            }
        }
        if let transcript {
            self.messages = transcript.messages
            if let lastSources = transcript.messages.reversed().first(where: { !$0.sources.isEmpty })?.sources,
               !isStreaming {
                self.latestSources = lastSources
            }
        }
        if let fy {
            self.forYou = fy
        }
    }

    public func selectLane(_ lane: String) {
        selectedLane = lane
        Task { await refreshAll() }
    }

    public func sendCurrentPrompt() {
        let trimmed = promptText.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else { return }
        promptText = ""
        sendPrompt(trimmed)
    }

    public func sendPrompt(_ prompt: String, aside: Bool = false) {
        if client == nil {
            client = try? GhostClient()
        }
        guard let client else {
            errorMessage = "Cannot resolve ghostd configuration."
            return
        }

        turnTask?.cancel()
        isStreaming = true
        streamingText = ""
        activeToolLabel = nil
        errorMessage = nil
        latestSources = []

        let laneArg: String? = (selectedLane == "main") ? nil : selectedLane

        turnTask = Task { [weak self] in
            guard let self else { return }
            do {
                let stream = client.sendMessage(
                    prompt: prompt,
                    lane: laneArg,
                    viewingLane: self.selectedLane,
                    aside: aside
                )
                for try await event in stream {
                    self.handleTurnEvent(event)
                }
            } catch {
                if !Task.isCancelled {
                    self.errorMessage = error.localizedDescription
                }
            }
            self.isStreaming = false
            self.activeToolLabel = nil
            await self.refreshAll()
        }
    }

    public func stopActiveTurn() {
        guard let client else { return }
        let laneArg: String? = (selectedLane == "main") ? nil : selectedLane
        Task {
            try? await client.stopTurn(lane: laneArg, all: false)
            turnTask?.cancel()
            isStreaming = false
            activeToolLabel = nil
            await refreshAll()
        }
    }

    public func answerQuestion(selected: [String]? = nil, text: String? = nil, other: String? = nil, cancel: Bool = false) {
        guard let client else { return }
        Task {
            do {
                try await client.answerQuestion(text: text, selected: selected, other: other, cancel: cancel)
                self.activeQuestion = nil
                await refreshAll()
            } catch {
                self.errorMessage = error.localizedDescription
            }
        }
    }

    public func openSource(_ card: GhostSourceCard) {
        if let url = MacDeepLink.url(for: card) {
            NSWorkspace.shared.open(url)
        }
    }

    // MARK: - Provider, Account & API Key Switching

    public func selectModel(_ target: String) {
        if client == nil {
            client = try? GhostClient()
        }
        guard let client, !isUpdatingAccount else { return }
        isUpdatingAccount = true
        errorMessage = nil
        Task {
            defer { self.isUpdatingAccount = false }
            do {
                _ = try await client.setModel(target)
                await refreshAll()
            } catch {
                self.errorMessage = error.localizedDescription
            }
        }
    }

    public func saveApiAccount(
        provider: String,
        apiKey: String,
        label: String? = nil,
        baseURL: String? = nil,
        apiProtocol: String? = nil,
        defaultModel: String? = nil,
        onSaved: @escaping () -> Void = {}
    ) {
        if client == nil {
            client = try? GhostClient()
        }
        let trimmedKey = apiKey.trimmingCharacters(in: .whitespacesAndNewlines)
        guard let client, !trimmedKey.isEmpty, !isUpdatingAccount else { return }
        isUpdatingAccount = true
        errorMessage = nil
        Task {
            defer { self.isUpdatingAccount = false }
            do {
                let saved = try await client.saveApiAccount(
                    provider: provider,
                    apiKey: trimmedKey,
                    label: label?.trimmingCharacters(in: .whitespacesAndNewlines),
                    baseURL: baseURL?.trimmingCharacters(in: .whitespacesAndNewlines),
                    apiProtocol: apiProtocol,
                    defaultModel: defaultModel?.trimmingCharacters(in: .whitespacesAndNewlines),
                    verify: true
                )
                _ = try? await client.setModel(saved.target)
                self.availableModels = []
                await refreshAll()
                onSaved()
            } catch {
                self.errorMessage = error.localizedDescription
            }
        }
    }

    public func removeApiAccount(id: String) {
        if client == nil {
            client = try? GhostClient()
        }
        guard let client, !isUpdatingAccount else { return }
        isUpdatingAccount = true
        errorMessage = nil
        Task {
            defer { self.isUpdatingAccount = false }
            do {
                try await client.removeApiAccount(id: id)
                self.availableModels = []
                await refreshAll()
            } catch {
                self.errorMessage = error.localizedDescription
            }
        }
    }

    public func removeSubAccount(target: String) {
        if client == nil {
            client = try? GhostClient()
        }
        guard let client, !isUpdatingAccount else { return }
        isUpdatingAccount = true
        errorMessage = nil
        Task {
            defer { self.isUpdatingAccount = false }
            do {
                try await client.removeSubAccount(target: target)
                await refreshAll()
            } catch {
                self.errorMessage = error.localizedDescription
            }
        }
    }

    public func loadModels() {
        if client == nil {
            client = try? GhostClient()
        }
        guard let client, !isLoadingModels else { return }
        isLoadingModels = true
        Task {
            defer { self.isLoadingModels = false }
            if let models = try? await client.fetchModels() {
                self.availableModels = models
            }
        }
    }

    public func moveModelOrder(from index: Int, delta: Int) {
        if client == nil {
            client = try? GhostClient()
        }
        var order = modelOrder
        let dest = index + delta
        guard let client, !isUpdatingAccount, index >= 0, index < order.count, dest >= 0, dest < order.count else {
            return
        }
        order.swapAt(index, dest)
        isUpdatingAccount = true
        errorMessage = nil
        Task {
            defer { self.isUpdatingAccount = false }
            do {
                try await client.setModelOrder(order)
                await refreshAll()
            } catch {
                self.errorMessage = error.localizedDescription
            }
        }
    }

    public func resetModelOrder() {
        if client == nil {
            client = try? GhostClient()
        }
        guard let client, !isUpdatingAccount else { return }
        isUpdatingAccount = true
        errorMessage = nil
        Task {
            defer { self.isUpdatingAccount = false }
            do {
                try await client.resetModelOrder()
                await refreshAll()
            } catch {
                self.errorMessage = error.localizedDescription
            }
        }
    }

    /// Opens Terminal.app cleanly via a mode-0700 self-deleting `.command` script so the user can
    /// complete interactive OAuth login for a Claude, Codex, or Gemini subscription without AppleScript prompts.
    public func launchAddSubscriptionAccount(provider: String) {
        guard ["claude", "codex", "agy"].contains(provider) else { return }
        let scriptURL = FileManager.default.temporaryDirectory
            .appendingPathComponent("ghost-account-add-\(provider)-\(UUID().uuidString).command")
        let script = """
        #!/bin/sh
        export PATH="/opt/homebrew/bin:/usr/local/bin:$HOME/.local/bin:$PATH"
        rm -f -- "$0"
        exec ghost account add \(provider)
        """
        do {
            try Data(script.utf8).write(to: scriptURL, options: .atomic)
            try FileManager.default.setAttributes([.posixPermissions: 0o700], ofItemAtPath: scriptURL.path)
            NSWorkspace.shared.open(scriptURL)
        } catch {
            errorMessage = "Run `ghost account add \(provider)` in Terminal."
        }
    }

    // MARK: - For You Actions

    public func refreshForYou(force: Bool = true) {
        guard let client else { return }
        Task {
            if let snapshot = try? await client.fetchForYou(refresh: force) {
                self.forYou = snapshot
            }
        }
    }

    public func markForYouDone(_ item: ForYouItem) {
        guard let client else { return }
        Task {
            do {
                try await client.markForYouDone(id: item.id)
                await refreshAll()
            } catch {
                self.errorMessage = error.localizedDescription
            }
        }
    }

    public func snoozeForYou(_ item: ForYouItem, hours: Double = 24) {
        guard let client else { return }
        Task {
            do {
                try await client.snoozeForYou(id: item.id, hours: hours)
                await refreshAll()
            } catch {
                self.errorMessage = error.localizedDescription
            }
        }
    }

    public func dismissForYou(_ item: ForYouItem) {
        guard let client else { return }
        Task {
            do {
                try await client.dismissForYou(id: item.id)
                await refreshAll()
            } catch {
                self.errorMessage = error.localizedDescription
            }
        }
    }

    public func actOnForYou(_ item: ForYouItem, action: String) {
        guard let client else { return }
        Task {
            do {
                _ = try await client.actOnForYou(id: item.id, action: action)
                await refreshAll()
            } catch {
                self.errorMessage = error.localizedDescription
            }
        }
    }

    public func undoForYouAction(_ entry: ForYouActionEntry) {
        guard let client else { return }
        Task {
            do {
                try await client.undoForYouAction(actionID: entry.id)
                await refreshAll()
            } catch {
                self.errorMessage = error.localizedDescription
            }
        }
    }

    public func handleNotificationAction(itemID: String, action: String) {
        guard let client else { return }
        Task {
            switch action {
            case "DONE":
                try? await client.markForYouDone(id: itemID)
            case "SNOOZE":
                try? await client.snoozeForYou(id: itemID, hours: 4)
            default:
                break
            }
            await refreshAll()
        }
    }

    // MARK: - Pinned Local Models & Runtime Probe

    public func refreshLocalModels() {
        let home = FileManager.default.homeDirectoryForCurrentUser
        let userModelsLock = home.appendingPathComponent(".config/ghost/models.lock")
        let modelsLockURL: URL? = FileManager.default.fileExists(atPath: userModelsLock.path)
            ? userModelsLock
            : LiteRTRuntimeResolver.defaultResourceFile(named: "models.lock")

        if let modelsLockURL, let entries = try? ModelsLockParser.parse(fileURL: modelsLockURL) {
            self.localModels = modelManager.statuses(for: entries)
        } else {
            self.localModels = []
        }

        let userRuntimeLock = home.appendingPathComponent(".config/ghost/runtime.lock")
        let runtimeLockURL: URL? = FileManager.default.fileExists(atPath: userRuntimeLock.path)
            ? userRuntimeLock
            : LiteRTRuntimeResolver.defaultResourceFile(named: "runtime.lock")
        let lockConfig = runtimeLockURL.flatMap { try? RuntimeLockParser.parse(fileURL: $0) }
        self.runtimeProbe = LiteRTDynamicHandle.probe(lockConfig: lockConfig)
    }

    public func downloadLocalModel(_ entry: ModelsLockEntry, bearerToken: String? = nil) {
        guard activeModelDownloadID == nil else { return }
        activeModelDownloadID = entry.id
        modelDownloadProgress[entry.id] = 0.0
        errorMessage = nil

        let manager = modelManager
        modelDownloadTask?.cancel()
        modelDownloadTask = Task { [weak self] in
            guard let viewModel = self else { return }
            do {
                _ = try await manager.download(entry, bearerToken: bearerToken) { [weak viewModel] written, total in
                    let fraction = total > 0 ? min(1.0, max(0.0, Double(written) / Double(total))) : 0.0
                    Task { @MainActor in
                        viewModel?.modelDownloadProgress[entry.id] = fraction
                    }
                }
                viewModel.modelDownloadProgress[entry.id] = 1.0
                viewModel.activeModelDownloadID = nil
                viewModel.refreshLocalModels()
            } catch {
                if !Task.isCancelled {
                    viewModel.errorMessage = error.localizedDescription
                }
                viewModel.modelDownloadProgress.removeValue(forKey: entry.id)
                viewModel.activeModelDownloadID = nil
                viewModel.refreshLocalModels()
            }
        }
    }

    public func removeLocalModel(_ entry: ModelsLockEntry) {
        do {
            try modelManager.removeModel(entry)
            modelDownloadProgress.removeValue(forKey: entry.id)
            refreshLocalModels()
        } catch {
            errorMessage = error.localizedDescription
        }
    }

    // MARK: - Private

    private func loadCachedState() {
        guard let state = client?.readCachedStateFile() else { return }
        if let q = state.question {
            self.activeQuestion = q
        }
    }

    private func handleTurnEvent(_ event: GhostTurnEvent) {
        switch event {
        case .start(let lane, _, _):
            if let lane, !lane.isEmpty {
                selectedLane = lane
            }
        case .textDelta(_, let delta):
            streamingText += delta
        case .textEnd(_, let content):
            if streamingText.isEmpty && !content.isEmpty {
                streamingText = content
            }
        case .toolStart(_, let toolName, let command):
            if let command, !command.isEmpty {
                let firstLine = command.split(separator: "\n").first.map(String.init) ?? command
                activeToolLabel = "\(toolName): \(String(firstLine.prefix(64)))"
            } else {
                activeToolLabel = "Running \(toolName)..."
            }
        case .toolEnd(_, _, _, _):
            activeToolLabel = nil
        case .question(let question):
            activeQuestion = question
            NotificationService.shared.postQuestionNotification(question)
        case .sources(let cited, _):
            latestSources = cited
        case .error(_, let message):
            errorMessage = message
        case .done:
            break
        case .textStart, .queued, .chooseLane, .unknown:
            break
        }
    }

    private func startEventSubscription() {
        eventsTask?.cancel()
        eventsTask = Task { [weak self] in
            var backoffNs: UInt64 = 250_000_000
            let maxBackoffNs: UInt64 = 5_000_000_000

            while !Task.isCancelled {
                guard let self else { return }
                let activeClient = self.client ?? (try? GhostClient())
                self.client = activeClient
                if let activeClient {
                    do {
                        for try await event in activeClient.subscribeEvents() {
                            backoffNs = 250_000_000
                            self.isConnected = true
                            switch event {
                            case .ping:
                                break
                            case .changed, .other:
                                await self.refreshAll()
                            }
                        }
                    } catch {
                        self.isConnected = false
                    }
                }
                if Task.isCancelled { break }
                try? await Task.sleep(nanoseconds: backoffNs)
                backoffNs = min(backoffNs * 2, maxBackoffNs)
            }
        }
    }
}
