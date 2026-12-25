import Foundation
import GhostCore
import ServiceManagement
import UserNotifications

public extension Notification.Name {
    static let ghostOpenBarRequested = Notification.Name("com.ferdousbhai.ghost.openBarRequested")
    static let ghostForYouActionRequested = Notification.Name("com.ferdousbhai.ghost.forYouActionRequested")
}

/// Manages interactive macOS UserNotifications for Ghost questions and For you triage.
/// Guards against unbundled CLI invocations (`swift run GhostApp`) where `UNUserNotificationCenter.current()` is unsupported.
public final class NotificationService: NSObject, UNUserNotificationCenterDelegate, @unchecked Sendable {
    public static let shared = NotificationService()

    public static let questionCategoryID = "GHOST_QUESTION"
    public static let forYouCategoryID = "GHOST_FOR_YOU"
    public static let actionOpenBar = "OPEN_BAR"
    public static let actionDone = "DONE"
    public static let actionSnooze = "SNOOZE"

    private var isBundledApp: Bool {
        Bundle.main.bundleURL.pathExtension == "app" && Bundle.main.bundleIdentifier != nil
    }

    public func configure() {
        guard isBundledApp else { return }
        let center = UNUserNotificationCenter.current()
        center.delegate = self

        let openAction = UNNotificationAction(
            identifier: Self.actionOpenBar,
            title: "Open Ghost",
            options: [.foreground]
        )
        let doneAction = UNNotificationAction(
            identifier: Self.actionDone,
            title: "Done",
            options: []
        )
        let snoozeAction = UNNotificationAction(
            identifier: Self.actionSnooze,
            title: "Snooze 4h",
            options: []
        )

        let questionCategory = UNNotificationCategory(
            identifier: Self.questionCategoryID,
            actions: [openAction],
            intentIdentifiers: [],
            options: []
        )
        let forYouCategory = UNNotificationCategory(
            identifier: Self.forYouCategoryID,
            actions: [doneAction, snoozeAction, openAction],
            intentIdentifiers: [],
            options: []
        )
        center.setNotificationCategories([questionCategory, forYouCategory])
        center.requestAuthorization(options: [.alert, .sound, .badge]) { _, _ in }
    }

    public func postQuestionNotification(_ question: GhostQuestion) {
        guard isBundledApp else { return }
        let content = UNMutableNotificationContent()
        content.title = "Ghost needs your decision"
        content.body = question.text
        content.sound = .default
        content.categoryIdentifier = Self.questionCategoryID
        content.userInfo = ["questionId": question.id]

        let request = UNNotificationRequest(
            identifier: "ghost-question-\(question.id)",
            content: content,
            trigger: nil
        )
        UNUserNotificationCenter.current().add(request)
    }

    public func postForYouNotification(_ item: ForYouItem) {
        guard isBundledApp else { return }
        let content = UNMutableNotificationContent()
        content.title = item.from.isEmpty ? "For you · \(item.source)" : "\(item.from) · \(item.source)"
        content.body = item.title
        content.categoryIdentifier = Self.forYouCategoryID
        content.userInfo = ["forYouId": item.id]

        let request = UNNotificationRequest(
            identifier: "ghost-foryou-\(item.id)",
            content: content,
            trigger: nil
        )
        UNUserNotificationCenter.current().add(request)
    }

    public func userNotificationCenter(
        _ center: UNUserNotificationCenter,
        didReceive response: UNNotificationResponse,
        withCompletionHandler completionHandler: @escaping () -> Void
    ) {
        let userInfo = response.notification.request.content.userInfo
        let actionID = response.actionIdentifier
        let forYouID = userInfo["forYouId"] as? String

        Task { @MainActor in
            if actionID == Self.actionDone || actionID == Self.actionSnooze, let forYouID {
                NotificationCenter.default.post(
                    name: .ghostForYouActionRequested,
                    object: nil,
                    userInfo: ["itemID": forYouID, "action": actionID]
                )
            } else {
                NotificationCenter.default.post(name: .ghostOpenBarRequested, object: nil)
            }
            completionHandler()
        }
    }
}

/// Supervises bundled macOS LaunchAgents via `ServiceManagement.SMAppService`.
public enum LaunchAgentService {
    public struct AgentDescriptor: Identifiable, Sendable {
        public var id: String { plistName }
        public let title: String
        public let plistName: String
        public let summary: String
    }

    public static let agents: [AgentDescriptor] = [
        AgentDescriptor(
            title: "Ghost Daemon (ghostd)",
            plistName: "\(LaunchdPlists.ghostdLabel).plist",
            summary: "Loopback API server on 127.0.0.1:7717"
        ),
        AgentDescriptor(
            title: "LiteRT-LM ANE Server",
            plistName: "\(LaunchdPlists.litertLMLabel).plist",
            summary: "Loopback 127.0.0.1:9379 (~/.litert-lm/config.json)"
        ),
        AgentDescriptor(
            title: "Daily Review (09:00)",
            plistName: "\(LaunchdPlists.ghostReviewLabel).plist",
            summary: "Scheduled daily aside review at 09:00"
        ),
    ]

    public static func statusDescription(plistName: String) -> String {
        let service = SMAppService.agent(plistName: plistName)
        switch service.status {
        case .enabled: return "Enabled"
        case .requiresApproval: return "Requires Approval"
        case .notRegistered: return "Not Registered"
        case .notFound: return "Plist Not Bundled"
        @unknown default: return "Unknown"
        }
    }

    public static func register(plistName: String) throws {
        try SMAppService.agent(plistName: plistName).register()
    }

    public static func unregister(plistName: String) throws {
        try SMAppService.agent(plistName: plistName).unregister()
    }
}
