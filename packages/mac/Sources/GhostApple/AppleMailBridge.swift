import Foundation
import GhostCore

enum AppleMailBridge {
    struct ActionResult: Codable {
        let ok: Bool
        let action: String
        let target: String
        let detail: String?
    }

    static func run(subargs: [String], parsed: ParsedArgs) throws {
        guard let sub = subargs.first else {
            throw CLIError.usage("Usage: ghost-apple mail <list|search|read|draft|archive|trash|open> ...")
        }
        let args = Array(subargs.dropFirst())
        let limit = parsed.intOption("--limit", default: 25)

        switch sub {
        case "list":
            let store = try AppleMailStore.discoverDefault()
            let messages = try store.listMessages(limit: limit, mailboxFilter: parsed.options["--mailbox"])
            emitSources(messages, how: .listed)
            if parsed.isJSON {
                try CLIOutput.printJSON(messages)
            } else {
                for m in messages {
                    print("[\(m.rowID)] \(m.displaySender) — \(m.subject)")
                }
            }

        case "search":
            guard !args.isEmpty else {
                throw CLIError.usage("Usage: ghost-apple mail search <query> [--limit N] [--json]")
            }
            let query = args.joined(separator: " ")
            let store = try AppleMailStore.discoverDefault()
            let messages = try store.searchMessages(query: query, limit: limit)
            emitSources(messages, how: .listed)
            if parsed.isJSON {
                try CLIOutput.printJSON(messages)
            } else {
                for m in messages {
                    print("[\(m.rowID)] \(m.displaySender) — \(m.subject)")
                }
            }

        case "read":
            guard let rawID = args.first, let rowID = Int64(rawID) else {
                throw CLIError.usage("Usage: ghost-apple mail read <row-id> [--json]")
            }
            let store = try AppleMailStore.discoverDefault()
            let detail = try store.readMessage(rowID: rowID)
            emitSources([detail.message], how: .read, overrideText: detail.body)
            if parsed.isJSON {
                try CLIOutput.printJSON(detail)
            } else {
                print("Subject: \(detail.message.subject)")
                print("From: \(detail.message.displaySender)")
                if let link = detail.message.deepLink {
                    print("Link: \(link)")
                }
                print("")
                print(detail.body)
            }

        case "draft":
            guard let to = parsed.options["--to"], !to.isEmpty,
                  let subject = parsed.options["--subject"], !subject.isEmpty,
                  let body = parsed.options["--body"]
            else {
                throw CLIError.usage("Usage: ghost-apple mail draft --to <addr> --subject <subj> --body <text> [--json]")
            }
            // Creates a visible unsent draft in Apple Mail (never sends automatically).
            let script = """
            on run argv
                set recipientAddr to item 1 of argv
                set msgSubject to item 2 of argv
                set msgBody to item 3 of argv
                tell application "Mail"
                    set newMsg to make new outgoing message with properties {subject:msgSubject, content:msgBody & return, visible:false}
                    tell newMsg
                        make new to recipient at end of to recipients with properties {address:recipientAddr}
                    end tell
                    save newMsg
                    return id of newMsg as string
                end tell
            end run
            """
            let draftID = try ProcessRunner.runAppleScript(script, arguments: [to, subject, body])
            let result = ActionResult(ok: true, action: "draft", target: to, detail: "Draft created (id: \(draftID))")
            if parsed.isJSON {
                try CLIOutput.printJSON(result)
            } else {
                print("Draft saved for \(to) (id: \(draftID))")
            }

        case "archive":
            guard let msgID = args.first, !msgID.isEmpty else {
                throw CLIError.usage("Usage: ghost-apple mail archive <message-id> [--json]")
            }
            let script = """
            on run argv
                set targetID to item 1 of argv
                tell application "Mail"
                    repeat with acc in accounts
                        try
                            set matchedMsgs to (every message of inbox whose message id is targetID)
                            if (count of matchedMsgs) > 0 then
                                set archiveBox to missing value
                                repeat with mb in mailboxes of acc
                                    if name of mb is in {"Archive", "All Mail", "Archived"} then
                                        set archiveBox to mb
                                        exit repeat
                                    end if
                                end repeat
                                if archiveBox is not missing value then
                                    repeat with m in matchedMsgs
                                        move m to archiveBox
                                    end repeat
                                    return "archived"
                                end if
                            end if
                        end try
                    end repeat
                end tell
                error "Message not found or Archive mailbox unavailable for id: " & targetID
            end run
            """
            let out = try ProcessRunner.runAppleScript(script, arguments: [msgID])
            let result = ActionResult(ok: true, action: "archive", target: msgID, detail: out)
            if parsed.isJSON {
                try CLIOutput.printJSON(result)
            } else {
                print("Archived message \(msgID)")
            }

        case "trash":
            guard let msgID = args.first, !msgID.isEmpty else {
                throw CLIError.usage("Usage: ghost-apple mail trash <message-id> [--json]")
            }
            let script = """
            on run argv
                set targetID to item 1 of argv
                tell application "Mail"
                    set matchedMsgs to (every message of inbox whose message id is targetID)
                    if (count of matchedMsgs) is 0 then
                        error "Message not found in Inbox for id: " & targetID
                    end if
                    repeat with m in matchedMsgs
                        delete m
                    end repeat
                    return "trashed"
                end tell
            end run
            """
            let out = try ProcessRunner.runAppleScript(script, arguments: [msgID])
            let result = ActionResult(ok: true, action: "trash", target: msgID, detail: out)
            if parsed.isJSON {
                try CLIOutput.printJSON(result)
            } else {
                print("Moved message \(msgID) to Trash")
            }

        case "open":
            guard let target = args.first, !target.isEmpty else {
                throw CLIError.usage("Usage: ghost-apple mail open <message-id> [--json]")
            }
            let url: URL
            if target.hasPrefix("message://"), let direct = URL(string: target) {
                url = direct
            } else if let built = MacDeepLink.mail(messageID: target) {
                url = built
            } else {
                throw CLIError.usage("Invalid mail message identifier: \(target)")
            }
            try ProcessRunner.openURL(url)
            let result = ActionResult(ok: true, action: "open", target: url.absoluteString, detail: nil)
            if parsed.isJSON {
                try CLIOutput.printJSON(result)
            } else {
                print("Opened \(url.absoluteString)")
            }

        default:
            throw CLIError.usage("Unknown mail subcommand: \(sub)")
        }
    }

    private static func emitSources(_ messages: [AppleMailMessage], how: GhostSourceHow, overrideText: String? = nil) {
        let entries = messages.compactMap { m -> GhostSourceEntry? in
            let id = m.deepLink ?? "mail:\(m.rowID)"
            return GhostSourceEntry(
                app: "apple-mail",
                id: id,
                how: how,
                title: m.subject,
                from: m.displaySender,
                at: m.receivedAtMs,
                text: overrideText ?? m.summary
            )
        }
        GhostSourcesWriter.appendFromEnvironment(entries)
    }
}
