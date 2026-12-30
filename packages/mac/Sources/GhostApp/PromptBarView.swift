import GhostCore
import SwiftUI

/// Applies macOS 26+ Liquid Glass (`.glassEffect`) when compiled on Xcode 26+ / macOS 26+,
/// falling back gracefully to `.ultraThinMaterial` on macOS 15.
private struct LiquidGlassModifier: ViewModifier {
    let cornerRadius: CGFloat

    @ViewBuilder
    func body(content: Content) -> some View {
        let shape = RoundedRectangle(cornerRadius: cornerRadius, style: .continuous)
        #if compiler(>=6.2)
        if #available(macOS 26.0, *) {
            content.glassEffect(.regular, in: shape)
        } else {
            content
                .background(.ultraThinMaterial, in: shape)
                .overlay(shape.strokeBorder(.white.opacity(0.14), lineWidth: 0.75))
        }
        #else
        content
            .background(.ultraThinMaterial, in: shape)
            .overlay(shape.strokeBorder(.white.opacity(0.14), lineWidth: 0.75))
        #endif
    }
}

private extension View {
    func ghostGlassSurface(cornerRadius: CGFloat = 20) -> some View {
        modifier(LiquidGlassModifier(cornerRadius: cornerRadius))
    }
}

public struct PromptBarView: View {
    @ObservedObject var viewModel: GhostViewModel
    @StateObject private var dictation = SpeechDictationController()
    @State private var selectedQuestionOptions: Set<String> = []
    @State private var customAnswerText: String = ""
    @FocusState private var isPromptFocused: Bool

    let onDismiss: () -> Void

    public init(viewModel: GhostViewModel, onDismiss: @escaping () -> Void) {
        self.viewModel = viewModel
        self.onDismiss = onDismiss
    }

    public var body: some View {
        VStack(alignment: .leading, spacing: 10) {
            if viewModel.laneChoices.count >= 2 {
                laneTabsBar
            }

            promptInputBar

            if let error = viewModel.errorMessage ?? dictation.errorMessage {
                HStack(spacing: 6) {
                    Image(systemName: "exclamationmark.triangle.fill")
                        .foregroundStyle(.orange)
                    Text(error)
                        .font(.caption)
                        .foregroundStyle(.secondary)
                        .lineLimit(2)
                    Spacer()
                }
                .padding(.horizontal, 12)
            }

            if let question = viewModel.activeQuestion {
                questionCard(question)
            }

            transcriptAndStreamArea

            if !viewModel.latestSources.isEmpty {
                sourcesBar(viewModel.latestSources)
            }
        }
        .padding(14)
        .frame(width: 640, height: 440, alignment: .top)
        .ghostGlassSurface(cornerRadius: 22)
        .onAppear {
            isPromptFocused = true
            if viewModel.availableModels.isEmpty && viewModel.isConnected {
                viewModel.loadModels()
            }
        }
        .onExitCommand {
            onDismiss()
        }
    }

    // MARK: - Parallel Lane Tabs

    private var laneTabsBar: some View {
        ScrollView(.horizontal, showsIndicators: false) {
            HStack(spacing: 6) {
                ForEach(viewModel.laneChoices, id: \.self) { lane in
                    let isSelected = viewModel.selectedLane == lane
                    let isRunning = viewModel.conversation?.activeLanes.contains(where: { $0.lane == lane }) == true
                    let isUnread = viewModel.conversation?.unreadLanes.contains(where: { $0.lane == lane }) == true

                    Button {
                        viewModel.selectLane(lane)
                    } label: {
                        HStack(spacing: 5) {
                            if isRunning {
                                Circle()
                                    .fill(Color.yellow)
                                    .frame(width: 6, height: 6)
                            } else if isUnread {
                                Circle()
                                    .fill(Color.accentColor)
                                    .frame(width: 6, height: 6)
                            }
                            Text(lane)
                                .font(.caption.weight(isSelected ? .semibold : .regular))
                        }
                        .padding(.horizontal, 10)
                        .padding(.vertical, 4)
                        .background(
                            Capsule().fill(isSelected ? Color.accentColor.opacity(0.22) : Color.primary.opacity(0.06))
                        )
                    }
                    .buttonStyle(.plain)
                }
            }
        }
    }

    // MARK: - Prompt Capsule

    private var promptInputBar: some View {
        HStack(spacing: 10) {
            Image(systemName: viewModel.isStreaming ? "sparkles" : "sparkle")
                .font(.title3)
                .foregroundStyle(viewModel.isStreaming ? Color.accentColor : Color.secondary)

            TextField("Ask Ghost anything...", text: $viewModel.promptText)
                .textFieldStyle(.plain)
                .font(.title3)
                .focused($isPromptFocused)
                .onSubmit {
                    viewModel.sendCurrentPrompt()
                }

            Button {
                dictation.toggle(
                    onPartial: { partial in
                        viewModel.promptText = partial
                    },
                    onFinal: { final in
                        viewModel.promptText = final
                    }
                )
            } label: {
                Image(systemName: dictation.isListening ? "waveform.circle.fill" : "mic.fill")
                    .font(.body)
                    .foregroundStyle(dictation.isListening ? Color.red : Color.secondary)
            }
            .buttonStyle(.plain)
            .help(dictation.isListening ? "Stop dictation (\(dictation.engineLabel))" : "Push-to-talk dictation")

            modelBadge

            if viewModel.isStreaming {
                Button {
                    viewModel.stopActiveTurn()
                } label: {
                    Image(systemName: "stop.circle.fill")
                        .font(.title3)
                        .foregroundStyle(.red)
                }
                .buttonStyle(.plain)
                .help("Stop turn")
            } else {
                Button {
                    viewModel.sendCurrentPrompt()
                } label: {
                    Image(systemName: "arrow.up.circle.fill")
                        .font(.title3)
                        .foregroundStyle(
                            viewModel.promptText.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
                                ? Color.secondary.opacity(0.4)
                                : Color.accentColor
                        )
                }
                .buttonStyle(.plain)
                .disabled(viewModel.promptText.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
            }
        }
        .padding(.horizontal, 14)
        .padding(.vertical, 10)
        .background(
            RoundedRectangle(cornerRadius: 14, style: .continuous)
                .fill(Color.primary.opacity(0.06))
        )
    }

    private var modelBadge: some View {
        Menu {
            Button {
                viewModel.selectModel("default")
            } label: {
                if viewModel.chosenTarget == nil {
                    Label("Auto", systemImage: "checkmark")
                } else {
                    Text("Auto")
                }
            }

            if viewModel.hasLocalRuntime {
                Button {
                    viewModel.selectModel("local")
                } label: {
                    if viewModel.chosenTarget == "local" {
                        Label("Local", systemImage: "checkmark")
                    } else {
                        Text("Local")
                    }
                }
            }

            if !viewModel.accounts.isEmpty {
                Divider()
                ForEach(viewModel.accounts) { account in
                    let isSelected = viewModel.chosenTarget == account.target
                        || (viewModel.chosenTarget == nil && account.active)
                    let suffix = account.isAPI
                        ? (account.statusDetail.isEmpty ? "API" : "API · \(account.statusDetail)")
                        : account.statusDetail
                    let title = suffix.isEmpty ? account.displayTitle : "\(account.displayTitle) — \(suffix)"
                    Button {
                        viewModel.selectModel(account.target)
                    } label: {
                        if isSelected {
                            Label(title, systemImage: "checkmark")
                        } else {
                            Text(title)
                        }
                    }
                }
            }

            Divider()
            if viewModel.availableModels.isEmpty {
                Button(viewModel.isLoadingModels ? "Loading models..." : "Load models...") {
                    viewModel.loadModels()
                }
                .disabled(viewModel.isLoadingModels)
            } else {
                Menu("Models") {
                    ForEach(viewModel.availableModels.prefix(40)) { item in
                        let isSelected = viewModel.chosenTarget == item.id
                        let label = item.auth == "api" ? "\(item.name) (API)" : item.name
                        Button {
                            viewModel.selectModel(item.id)
                        } label: {
                            if isSelected {
                                Label(label, systemImage: "checkmark")
                            } else {
                                Text(label)
                            }
                        }
                    }
                }
            }
        } label: {
            HStack(spacing: 4) {
                Text(viewModel.modelBadgeText)
                    .font(.caption2.weight(.medium))
                    .lineLimit(1)
                Image(systemName: "chevron.up.chevron.down")
                    .font(.system(size: 8, weight: .semibold))
            }
            .padding(.horizontal, 8)
            .padding(.vertical, 3)
            .background(
                Capsule().fill(
                    viewModel.isANEModel
                        ? Color.green.opacity(0.18)
                        : (viewModel.isLocalModel ? Color.blue.opacity(0.16) : Color.secondary.opacity(0.14))
                )
            )
            .foregroundStyle(viewModel.isANEModel ? Color.green : Color.secondary)
        }
        .menuStyle(.borderlessButton)
        .fixedSize()
        .help("Switch provider, account, or API key")
    }

    // MARK: - Interactive ask_question Card

    private func questionCard(_ question: GhostQuestion) -> some View {
        VStack(alignment: .leading, spacing: 8) {
            HStack {
                Label("Needs your decision", systemImage: "questionmark.circle.fill")
                    .font(.caption.weight(.semibold))
                    .foregroundStyle(.orange)
                Spacer()
                Button("Cancel") {
                    selectedQuestionOptions.removeAll()
                    customAnswerText = ""
                    viewModel.answerQuestion(cancel: true)
                }
                .buttonStyle(.plain)
                .font(.caption)
                .foregroundStyle(.secondary)
            }

            Text(question.text)
                .font(.callout.weight(.semibold))

            if !question.options.isEmpty {
                ScrollView(.horizontal, showsIndicators: false) {
                    HStack(spacing: 6) {
                        ForEach(question.options) { opt in
                            let chosen = selectedQuestionOptions.contains(opt.value)
                            Button {
                                if question.multiSelect {
                                    if chosen {
                                        selectedQuestionOptions.remove(opt.value)
                                    } else {
                                        selectedQuestionOptions.insert(opt.value)
                                    }
                                } else {
                                    selectedQuestionOptions.removeAll()
                                    customAnswerText = ""
                                    viewModel.answerQuestion(selected: [opt.value])
                                }
                            } label: {
                                Text(opt.label)
                                    .font(.caption.weight(.medium))
                                    .padding(.horizontal, 10)
                                    .padding(.vertical, 6)
                                    .background(
                                        Capsule().fill(chosen ? Color.accentColor.opacity(0.28) : Color.primary.opacity(0.08))
                                    )
                            }
                            .buttonStyle(.plain)
                        }
                    }
                }
            }

            if question.allowOther || question.multiSelect {
                HStack(spacing: 8) {
                    if question.allowOther {
                        TextField("Or type a custom answer...", text: $customAnswerText)
                            .textFieldStyle(.roundedBorder)
                            .font(.caption)
                            .onSubmit {
                                submitQuestionAnswer(question)
                            }
                    }
                    Button("Answer") {
                        submitQuestionAnswer(question)
                    }
                    .buttonStyle(.borderedProminent)
                    .controlSize(.small)
                    .disabled(selectedQuestionOptions.isEmpty && customAnswerText.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
                }
            }
        }
        .padding(10)
        .background(
            RoundedRectangle(cornerRadius: 12, style: .continuous)
                .fill(Color.orange.opacity(0.09))
                .overlay(
                    RoundedRectangle(cornerRadius: 12, style: .continuous)
                        .strokeBorder(Color.orange.opacity(0.32), lineWidth: 1)
                )
        )
    }

    private func submitQuestionAnswer(_ question: GhostQuestion) {
        let trimmed = customAnswerText.trimmingCharacters(in: .whitespacesAndNewlines)
        if !selectedQuestionOptions.isEmpty {
            viewModel.answerQuestion(
                selected: Array(selectedQuestionOptions),
                other: trimmed.isEmpty ? nil : trimmed
            )
        } else if !trimmed.isEmpty {
            viewModel.answerQuestion(text: trimmed)
        }
        selectedQuestionOptions.removeAll()
        customAnswerText = ""
    }

    // MARK: - Streaming & Transcript View

    private var transcriptAndStreamArea: some View {
        ScrollView {
            LazyVStack(alignment: .leading, spacing: 10) {
                ForEach(viewModel.messages.suffix(8)) { msg in
                    if !msg.plainText.isEmpty || msg.errorMessage != nil {
                        VStack(alignment: .leading, spacing: 4) {
                            Text(msg.role == "user" ? "You" : "Ghost")
                                .font(.caption2.weight(.semibold))
                                .foregroundStyle(.secondary)
                            if !msg.plainText.isEmpty {
                                Text(msg.plainText)
                                    .font(.callout)
                                    .textSelection(.enabled)
                                    .frame(maxWidth: .infinity, alignment: .leading)
                            }
                            if let err = msg.errorMessage {
                                Text(err)
                                    .font(.caption)
                                    .foregroundStyle(.red)
                            }
                        }
                        .padding(10)
                        .background(
                            RoundedRectangle(cornerRadius: 10, style: .continuous)
                                .fill(msg.role == "user" ? Color.accentColor.opacity(0.10) : Color.primary.opacity(0.04))
                        )
                    }
                }

                if viewModel.isStreaming {
                    VStack(alignment: .leading, spacing: 6) {
                        HStack(spacing: 6) {
                            ProgressView()
                                .controlSize(.small)
                            Text(viewModel.activeToolLabel ?? "Thinking...")
                                .font(.caption)
                                .foregroundStyle(.secondary)
                        }
                        if !viewModel.streamingText.isEmpty {
                            Text(viewModel.streamingText)
                                .font(.callout)
                                .textSelection(.enabled)
                                .frame(maxWidth: .infinity, alignment: .leading)
                        }
                    }
                    .padding(10)
                    .background(
                        RoundedRectangle(cornerRadius: 10, style: .continuous)
                            .fill(Color.primary.opacity(0.05))
                    )
                }
            }
            .padding(.horizontal, 2)
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity)
    }

    // MARK: - Clickable GHOST_SOURCES Cards

    private func sourcesBar(_ cards: [GhostSourceCard]) -> some View {
        ScrollView(.horizontal, showsIndicators: false) {
            HStack(spacing: 6) {
                ForEach(cards.prefix(6)) { card in
                    Button {
                        viewModel.openSource(card)
                    } label: {
                        HStack(spacing: 5) {
                            Image(systemName: iconName(for: card))
                                .font(.caption2)
                                .foregroundStyle(Color.accentColor)
                            VStack(alignment: .leading, spacing: 1) {
                                Text(card.title)
                                    .font(.caption2.weight(.medium))
                                    .lineLimit(1)
                                if let from = card.from, !from.isEmpty {
                                    Text(from)
                                        .font(.system(size: 9))
                                        .foregroundStyle(.secondary)
                                        .lineLimit(1)
                                }
                            }
                        }
                        .padding(.horizontal, 8)
                        .padding(.vertical, 5)
                        .background(
                            RoundedRectangle(cornerRadius: 8, style: .continuous)
                                .fill(Color.primary.opacity(0.06))
                        )
                    }
                    .buttonStyle(.plain)
                    .help(MacDeepLink.url(for: card)?.absoluteString ?? card.id)
                }
            }
        }
    }

    private func iconName(for card: GhostSourceCard) -> String {
        let app = card.app.lowercased()
        if app == "icloud" {
            if card.id.hasPrefix("messages:") { return "message" }
            if card.id.hasPrefix("notes:") { return "note.text" }
            if card.id.hasPrefix("calendar:") { return "calendar" }
            if card.id.hasPrefix("reminders:") { return "checklist" }
            if card.id.hasPrefix("contacts:") { return "person" }
            return "envelope"
        }
        switch app {
        case "apple-mail", "mail", "cloudmail", "hey", "gwscli": return "envelope"
        case "apple-messages", "messages", "wacli", "tgcli", "sigcli", "gmsgcli", "imsgcli": return "message"
        case "apple-notes", "notes": return "note.text"
        case "apple-calendar", "calendar": return "calendar"
        case "apple-reminders", "reminders": return "checklist"
        case "mdfind", "files": return "doc"
        default: return "link"
        }
    }
}
