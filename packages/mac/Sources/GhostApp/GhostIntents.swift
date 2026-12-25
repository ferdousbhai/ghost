import AppIntents
import Foundation
import GhostCore

public struct AskGhostIntent: AppIntent {
    public static let title: LocalizedStringResource = "Ask Ghost"
    public static let description = IntentDescription("Send a prompt to Ghost and return its answer.")
    public static let openAppWhenRun: Bool = false

    @Parameter(title: "Prompt")
    public var prompt: String

    public init() {}

    public init(prompt: String) {
        self.prompt = prompt
    }

    public func perform() async throws -> some IntentResult & ReturnsValue<String> & ProvidesDialog {
        let client = try GhostClient()
        var reply = ""
        for try await event in client.sendMessage(prompt: prompt) {
            switch event {
            case .textDelta(_, let delta):
                reply += delta
            case .textEnd(_, let content):
                if reply.isEmpty && !content.isEmpty {
                    reply = content
                }
            case .error(_, let message):
                throw GhostClientError.protocolError(message)
            default:
                break
            }
        }
        let cleaned = reply.trimmingCharacters(in: .whitespacesAndNewlines)
        let finalReply = cleaned.isEmpty ? "Done." : cleaned
        return .result(value: finalReply, dialog: IntentDialog("\(finalReply)"))
    }
}

public struct OpenGhostBarIntent: AppIntent {
    public static let title: LocalizedStringResource = "Open Ghost Bar"
    public static let description = IntentDescription("Summon Ghost's floating prompt bar.")
    public static let openAppWhenRun: Bool = true

    public init() {}

    public func perform() async throws -> some IntentResult {
        await MainActor.run {
            NotificationCenter.default.post(name: .ghostOpenBarRequested, object: nil)
        }
        return .result()
    }
}

public struct GhostShortcuts: AppShortcutsProvider {
    public static var appShortcuts: [AppShortcut] {
        AppShortcut(
            intent: AskGhostIntent(),
            phrases: [
                "Ask \(.applicationName)",
                "Ask \(.applicationName) a question",
            ],
            shortTitle: "Ask Ghost",
            systemImageName: "sparkles"
        )
        AppShortcut(
            intent: OpenGhostBarIntent(),
            phrases: [
                "Open \(.applicationName)",
                "Summon \(.applicationName)",
            ],
            shortTitle: "Open Ghost Bar",
            systemImageName: "command"
        )
    }
}
