import Foundation
import GhostCore

enum AppleMessagesBridge {
    static func run(subargs: [String], parsed: ParsedArgs) throws {
        guard let sub = subargs.first else {
            throw CLIError.usage("Usage: ghost-apple messages <chats|history|send|open> ...")
        }
        let args = Array(subargs.dropFirst())

        switch sub {
        case "chats":
            let limit = parsed.intOption("--limit", default: 25)
            let store = AppleMessagesStore.discoverDefault()
            let chats = try store.listChats(limit: limit)
            emitChatSources(chats)
            if parsed.isJSON {
                try CLIOutput.printJSON(chats)
            } else if chats.isEmpty {
                print("No chats found.")
            } else {
                for c in chats {
                    let unread = c.unreadCount > 0 ? " (\(c.unreadCount) unread)" : ""
                    let snippet = c.lastMessageText.map { " — \($0)" } ?? ""
                    print("[\(c.rowID)] \(c.displayName)\(unread) [\(c.guid)]\(snippet)")
                }
            }

        case "history":
            let chatID = (parsed.options["--chat"] ?? args.first)?
                .trimmingCharacters(in: .whitespacesAndNewlines)
            guard let chatID, !chatID.isEmpty else {
                throw CLIError.usage("Usage: ghost-apple messages history --chat <id> [--limit N] [--json]")
            }
            let limit = parsed.intOption("--limit", default: 30)
            let store = AppleMessagesStore.discoverDefault()
            let items = try store.readHistory(chat: chatID, limit: limit)
            emitMessageSources(items)
            if parsed.isJSON {
                try CLIOutput.printJSON(items)
            } else if items.isEmpty {
                print("No messages found for chat \(chatID).")
            } else {
                for m in items {
                    print("[\(m.rowID)] \(m.sender): \(m.text)")
                }
            }

        case "send":
            guard let to = parsed.options["--to"]?.trimmingCharacters(in: .whitespacesAndNewlines),
                  !to.isEmpty,
                  let text = parsed.options["--text"],
                  !text.isEmpty
            else {
                throw CLIError.usage("Usage: ghost-apple messages send --to <handle-or-chat> --text <msg> [--json]")
            }

            let out: String
            if to.contains(";+;") || to.contains(";-;") {
                let script = """
                on run argv
                    set targetChatID to item 1 of argv
                    set msgText to item 2 of argv
                    tell application "Messages"
                        set targetChat to a reference to text chat id targetChatID
                        send msgText to targetChat
                    end tell
                    return "sent"
                end run
                """
                out = try ProcessRunner.runAppleScript(script, arguments: [to, text])
            } else {
                let script = """
                on run argv
                    set targetHandle to item 1 of argv
                    set msgText to item 2 of argv
                    tell application "Messages"
                        try
                            set targetAccount to 1st account whose service type = iMessage
                            set targetParticipant to participant targetHandle of targetAccount
                            send msgText to targetParticipant
                            return "sent"
                        on error
                            set smsAccount to 1st account whose service type = SMS
                            set targetParticipant to participant targetHandle of smsAccount
                            send msgText to targetParticipant
                            return "sent"
                        end try
                    end tell
                end run
                """
                out = try ProcessRunner.runAppleScript(script, arguments: [to, text])
            }

            let result = AppleActionResult(ok: true, action: "send", target: to, detail: out)
            if parsed.isJSON {
                try CLIOutput.printJSON(result)
            } else {
                print("Sent message to \(to)")
            }

        case "open":
            guard let target = args.first, !target.isEmpty else {
                throw CLIError.usage("Usage: ghost-apple messages open <chat-id> [--json]")
            }
            let url: URL
            if target.hasPrefix("messages://"), let direct = URL(string: target) {
                url = direct
            } else if let built = MacDeepLink.messages(chatIdentifier: target) {
                url = built
            } else {
                throw CLIError.usage("Invalid Messages chat identifier: \(target)")
            }
            try ProcessRunner.openURL(url)
            let result = AppleActionResult(ok: true, action: "open", target: url.absoluteString, detail: nil)
            if parsed.isJSON {
                try CLIOutput.printJSON(result)
            } else {
                print("Opened \(url.absoluteString)")
            }

        default:
            throw CLIError.usage("Unknown messages subcommand: \(sub)")
        }
    }

    private static func emitChatSources(_ chats: [AppleMessageChat]) {
        let entries = chats.compactMap { c -> GhostSourceEntry? in
            GhostSourceEntry(
                app: "apple-messages",
                id: c.deepLink ?? "chat:\(c.guid)",
                how: .listed,
                title: c.displayName,
                from: c.chatIdentifier.isEmpty ? c.guid : c.chatIdentifier,
                at: c.lastMessageAtMs,
                text: c.lastMessageText
            )
        }
        GhostSourcesWriter.appendFromEnvironment(entries)
    }

    private static func emitMessageSources(_ items: [AppleMessageItem]) {
        let entries = items.compactMap { m -> GhostSourceEntry? in
            GhostSourceEntry(
                app: "apple-messages",
                id: m.deepLink ?? "chat:\(m.chatGUID)",
                how: .read,
                title: m.sender,
                from: m.chatIdentifier.isEmpty ? m.chatGUID : m.chatIdentifier,
                at: m.sentAtMs,
                text: m.text
            )
        }
        GhostSourcesWriter.appendFromEnvironment(entries)
    }
}
