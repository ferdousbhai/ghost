import Foundation
import GhostCore

enum AppleMessagesBridge {
    static func run(app: MacChatApp = .messages, subargs: [String], parsed: ICloudParsedArgs) throws {
        guard let sub = subargs.first else {
            throw ICloudCLIError.usage(
                message: "Missing \(app.rawValue) verb.",
                hint: "Try: icloud \(app.rawValue) chats --limit 15"
            )
        }
        let args = Array(subargs.dropFirst())

        switch sub {
        case "chats":
            try parsed.validateAllowed(options: ["--limit"], command: "\(app.rawValue) chats", helpCommand: "icloud \(app.rawValue) --help")
            let limit = parsed.intOption("--limit", default: ICloudFormatter.defaultListLimit)
            let rawChats: [AppleMessageChat]
            do {
                rawChats = try app.store().listChats(limit: limit)
            } catch let err as AppleStoreError {
                throw app.error(from: err)
            }
            let chats = rawChats.map(ICloudMessageChat.from)
            emitChatSources(chats, app: app)
            let summary = ICloudFormatter.listSummary(count: chats.count, singular: "chat", limit: limit)
            try CLIOutput.emit(
                data: chats,
                summary: summary,
                ids: chats.map(\.id),
                count: chats.count,
                parsed: parsed
            ) {
                guard !chats.isEmpty else { return "No matches (0)." }
                var lines = chats.map { c in
                    let unread = c.unreadCount > 0 ? " (\(c.unreadCount) unread)" : ""
                    let snippet = c.lastMessage.map { " — \($0)" } ?? ""
                    return "[\(c.id)] \(c.name)\(unread)\(snippet)"
                }
                lines.append(summary)
                return lines.joined(separator: "\n")
            }

        case "history":
            try parsed.validateAllowed(options: ["--chat", "--limit", "--before"], command: "\(app.rawValue) history", helpCommand: "icloud \(app.rawValue) --help")
            let chatID = (parsed.options["--chat"] ?? args.first)?
                .trimmingCharacters(in: .whitespacesAndNewlines)
            guard let chatID, !chatID.isEmpty else {
                throw ICloudCLIError.usage(
                    message: "Missing --chat <id> for '\(app.rawValue) history'.",
                    hint: "Try: icloud \(app.rawValue) history --chat <id> --limit 20  (list chats with: icloud \(app.rawValue) chats)"
                )
            }
            let before = parsed.options["--before"].map { Int64($0.trimmingCharacters(in: .whitespacesAndNewlines)) }
            if case .some(.none) = before {
                throw ICloudCLIError.usage(
                    message: "--before takes the id of a message in this chat.",
                    hint: "Try: icloud \(app.rawValue) history --chat <id> --before <oldest message id you have>"
                )
            }
            try emitMessages(app: app, limit: parsed.intOption("--limit", default: 20), parsed: parsed) { store, limit in
                try store.readHistory(chat: chatID, limit: limit, before: before ?? nil)
            }

        case "search":
            try parsed.validateAllowed(options: ["--chat", "--limit"], command: "\(app.rawValue) search", helpCommand: "icloud \(app.rawValue) --help")
            let query = args.joined(separator: " ").trimmingCharacters(in: .whitespacesAndNewlines)
            guard !query.isEmpty else {
                throw ICloudCLIError.usage(
                    message: "Missing search query for '\(app.rawValue) search'.",
                    hint: "Try: icloud \(app.rawValue) search \"<query>\" --limit 15"
                )
            }
            try emitMessages(app: app, limit: parsed.intOption("--limit", default: ICloudFormatter.defaultListLimit), parsed: parsed) { store, limit in
                try store.searchMessages(query: query, chat: parsed.options["--chat"], limit: limit)
            }

        case "send" where app == .messages:
            try parsed.validateAllowed(
                flags: ["--yes", "--dry-run"],
                options: ["--to", "--message", "-m", "--text", "--body"],
                command: "messages send",
                helpCommand: "icloud messages --help"
            )
            guard let to = parsed.options["--to"]?.trimmingCharacters(in: .whitespacesAndNewlines),
                  !to.isEmpty,
                  let text = parsed.messageText,
                  !text.isEmpty
            else {
                throw ICloudCLIError.usage(
                    message: "Missing --to <id> or -m/--text \"<msg>\" for 'messages send'. Nothing was sent.",
                    hint: "Try: icloud messages send --to <id> -m \"<msg>\" --yes (after owner confirmation)"
                )
            }
            if parsed.isDryRun {
                let preview = ICloudDryRunMessageSend(to: to, text: text)
                try CLIOutput.emit(data: preview, summary: "Dry run: would send message to \(to) (nothing sent)", parsed: parsed) {
                    "Dry run: would send to \(to): \(text)\nNothing was sent."
                }
                return
            }
            guard parsed.hasYes else {
                throw ICloudCLIError.confirmationRequired(
                    message: "Nothing was sent. Confirm recipient (\(to)) and verbatim message text with the owner via ask_question before sending.",
                    hint: "Try: icloud messages send --to \(to) -m \"<msg>\" --yes (or --dry-run to preview)"
                )
            }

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
                _ = try ProcessRunner.runAppleScript(script, arguments: [to, text])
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
                _ = try ProcessRunner.runAppleScript(script, arguments: [to, text])
            }

            let result = ICloudMessageSendResult(sent: true, to: to, text: text)
            try CLIOutput.emit(data: result, summary: "Sent message to \(to)", parsed: parsed) {
                "Sent message to \(to)"
            }

        case "open":
            try parsed.validateAllowed(command: "\(app.rawValue) open", helpCommand: "icloud \(app.rawValue) --help")
            guard let target = args.first?.trimmingCharacters(in: .whitespacesAndNewlines), !target.isEmpty else {
                throw ICloudCLIError.usage(
                    message: "Missing chat id for '\(app.rawValue) open'.",
                    hint: "Try: icloud \(app.rawValue) open <chat-id>"
                )
            }
            try openItem(app: app, target: target, parsed: parsed)

        default:
            let hint: String
            switch sub.lowercased() {
            case "send":
                hint = "icloud only reads \(app.title). The owner sends from the app."
            case "list", "ls":
                hint = "Try: icloud \(app.rawValue) chats --limit 15"
            case "find":
                hint = "Try: icloud \(app.rawValue) search \"<q>\""
            case "show", "read", "messages":
                hint = "Try: icloud \(app.rawValue) history --chat <id> --limit 20"
            default:
                hint = "Try: icloud \(app.rawValue) --help"
            }
            throw ICloudCLIError.usage(message: "Unknown \(app.rawValue) verb '\(sub)'. Nothing was sent.", hint: hint)
        }
    }

    private static func emitMessages(
        app: MacChatApp,
        limit: Int,
        parsed: ICloudParsedArgs,
        _ read: (any MacChatStore, Int) throws -> [AppleMessageItem]
    ) throws {
        let rawItems: [AppleMessageItem]
        do {
            rawItems = try read(app.store(), limit)
        } catch let err as AppleStoreError {
            throw app.error(from: err)
        }
        let items = rawItems.map(ICloudMessageItem.from)
        emitMessageSources(items, app: app)
        let summary = ICloudFormatter.listSummary(count: items.count, singular: "message", limit: limit)
        try CLIOutput.emit(
            data: items,
            summary: summary,
            ids: items.map(\.id),
            count: items.count,
            parsed: parsed
        ) {
            guard !items.isEmpty else { return "No matches (0)." }
            var lines = items.map { m in
                "[\(m.id)] \(m.sender): \(m.text)"
            }
            lines.append(summary)
            return lines.joined(separator: "\n")
        }
    }

    static func openItem(app: MacChatApp = .messages, target: String, parsed: ICloudParsedArgs) throws {
        let url: URL
        if app == .messages, target.hasPrefix("messages://"), let direct = URL(string: target) {
            url = direct
        } else if let built = app.deepLink(chatIdentifier: target) {
            url = built
        } else {
            throw ICloudCLIError.usage(
                message: app == .messages ? "Invalid Messages chat identifier: \(target)" : "\(app.title) has no link to this chat: only one with a phone number can be opened.",
                hint: "Try: icloud \(app.rawValue) chats --limit 15"
            )
        }
        try ProcessRunner.openURL(url)
        let result = ICloudOpenResult(id: target, url: url.absoluteString, opened: true)
        try CLIOutput.emit(data: result, summary: "Opened \(url.absoluteString)", ids: [target], count: 1, parsed: parsed) {
            "Opened \(url.absoluteString)"
        }
    }

    /// The id a source card is opened by. Signal links to a number, not to the id of a chat.
    private static func sourceID(_ app: MacChatApp, _ id: String, _ identifier: String) -> String {
        app == .signal ? identifier : id
    }

    private static func emitChatSources(_ chats: [ICloudMessageChat], app: MacChatApp) {
        let entries = chats.compactMap { c -> GhostSourceEntry? in
            GhostSourceEntry(
                app: "icloud",
                id: "\(app.rawValue):\(sourceID(app, c.id, c.chatIdentifier))",
                how: .listed,
                title: c.name,
                from: c.chatIdentifier.isEmpty ? c.id : c.chatIdentifier,
                at: c.lastAt,
                text: c.lastMessage
            )
        }
        GhostSourcesWriter.appendFromEnvironment(entries)
    }

    private static func emitMessageSources(_ items: [ICloudMessageItem], app: MacChatApp) {
        let entries = items.compactMap { m -> GhostSourceEntry? in
            GhostSourceEntry(
                app: "icloud",
                id: "\(app.rawValue):\(sourceID(app, m.chatID, m.chatIdentifier))",
                how: .read,
                title: m.sender,
                from: m.chatIdentifier.isEmpty ? m.chatID : m.chatIdentifier,
                at: m.at,
                text: m.text
            )
        }
        GhostSourcesWriter.appendFromEnvironment(entries)
    }
}
