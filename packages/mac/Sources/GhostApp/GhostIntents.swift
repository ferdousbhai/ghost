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

public struct RunDailyReviewIntent: AppIntent {
    public static let title: LocalizedStringResource = "Run Daily Review"
    public static let description = IntentDescription("Run Ghost's daily cross-app review in an aside turn.")
    public static let openAppWhenRun: Bool = false

    public init() {}

    public func perform() async throws -> some IntentResult & ReturnsValue<String> & ProvidesDialog {
        let client = try GhostClient()
        var summary = ""
        for try await event in client.sendMessage(prompt: "Run daily review (ghost help review)", aside: true) {
            switch event {
            case .textDelta(_, let delta):
                summary += delta
            case .textEnd(_, let content):
                if summary.isEmpty && !content.isEmpty {
                    summary = content
                }
            case .error(_, let message):
                throw GhostClientError.protocolError(message)
            default:
                break
            }
        }
        let cleaned = summary.trimmingCharacters(in: .whitespacesAndNewlines)
        let finalText = cleaned.isEmpty ? "Daily review complete." : cleaned
        return .result(value: finalText, dialog: IntentDialog("\(finalText)"))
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
        AppShortcut(
            intent: RunDailyReviewIntent(),
            phrases: [
                "Run daily review in \(.applicationName)",
                "Daily review with \(.applicationName)",
            ],
            shortTitle: "Run Daily Review",
            systemImageName: "checklist"
        )
    }
}
