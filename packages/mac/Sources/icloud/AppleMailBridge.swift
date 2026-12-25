import Darwin
import Foundation
import GhostCore

enum AppleMailBridge {
    static func run(subargs: [String], parsed: ICloudParsedArgs) throws {
        guard let sub = subargs.first else {
            throw ICloudCLIError.usage(
                message: "Missing mail verb.",
                hint: "Try: icloud mail list --limit 15"
            )
        }
        let args = Array(subargs.dropFirst())
        let limit = parsed.intOption("--limit", default: ICloudFormatter.defaultListLimit)

        switch sub {
        case "list":
            try parsed.validateAllowed(flags: ["--unread"], options: ["--mailbox", "--limit"], command: "mail list", helpCommand: "icloud mail --help")
            let mailbox = parsed.options["--mailbox"] ?? "inbox"
            let unreadOnly = parsed.flags.contains("--unread")
            let raw: [AppleMailMessage]
            do {
                let store = try AppleMailStore.discoverDefault()
                raw = try store.listMessages(limit: limit, mailboxFilter: mailbox, unreadOnly: unreadOnly)
            } catch let err as AppleStoreError {
                throw ICloudCLIError.fromStoreError(err, app: "Mail", listCommand: "icloud mail list --limit 15")
            }
            let items = raw.map(ICloudMailSummary.from)
            emitSources(items, how: .listed)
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
                    let fromText = formatAddress(m.from)
                    let unreadMark = m.unread ? "* " : ""
                    return "[\(m.id)] \(unreadMark)\(fromText) — \(m.subject)"
                }
                lines.append(summary)
                return lines.joined(separator: "\n")
            }

        case "search":
            try parsed.validateAllowed(options: ["--limit"], command: "mail search", helpCommand: "icloud mail --help")
            let query = args.joined(separator: " ").trimmingCharacters(in: .whitespacesAndNewlines)
            guard !query.isEmpty else {
                throw ICloudCLIError.usage(
                    message: "Missing search query for 'mail search'.",
                    hint: "Try: icloud mail search \"<query>\" --limit 15"
                )
            }
            let raw: [AppleMailMessage]
            do {
                let store = try AppleMailStore.discoverDefault()
                raw = try store.searchMessages(query: query, limit: limit)
            } catch let err as AppleStoreError {
                throw ICloudCLIError.fromStoreError(err, app: "Mail", listCommand: "icloud mail list --limit 15")
            }
            let items = raw.map(ICloudMailSummary.from)
            emitSources(items, how: .listed)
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
                    "[\(m.id)] \(formatAddress(m.from)) — \(m.subject)"
                }
                lines.append(summary)
                return lines.joined(separator: "\n")
            }

        case "show":
            try parsed.validateAllowed(command: "mail show", helpCommand: "icloud mail --help")
            guard let id = args.first?.trimmingCharacters(in: .whitespacesAndNewlines), !id.isEmpty else {
                throw ICloudCLIError.usage(
                    message: "Missing message id for 'mail show'.",
                    hint: "Try: icloud mail show <id>  (list ids with: icloud mail list --limit 15)"
                )
            }
            let detail: AppleMailMessageDetail
            do {
                let store = try AppleMailStore.discoverDefault()
                detail = try store.readMessage(id: id)
            } catch let err as AppleStoreError {
                throw ICloudCLIError.fromStoreError(err, app: "Mail", listCommand: "icloud mail list --limit 15")
            }
            let shown = ICloudMailShow.from(detail)
            emitSources([shown.thread], how: .read, overrideText: shown.messages.first?.text)
            try CLIOutput.emit(
                data: shown,
                summary: shown.thread.subject,
                ids: [shown.thread.id],
                count: 1,
                parsed: parsed
            ) {
                var lines = [
                    "Subject: \(shown.thread.subject)",
                    "From: \(formatAddress(shown.thread.from))",
                ]
                if let link = shown.thread.deepLink {
                    lines.append("Link: \(link)")
                }
                lines.append("")
                lines.append(shown.messages.first?.text ?? "")
                return lines.joined(separator: "\n")
            }

        case "draft":
            try parsed.validateAllowed(
                flags: ["--dry-run"],
                options: ["--to", "--subject", "--message", "-m", "--body", "--text"],
                command: "mail draft add",
                helpCommand: "icloud mail --help"
            )
            guard args.first == "add" else {
                throw ICloudCLIError.usage(
                    message: "Expected 'mail draft add'. Nothing was changed.",
                    hint: "Try: icloud mail draft add --to <addr> --subject <subj> -m \"<text>\""
                )
            }
            guard let to = parsed.options["--to"]?.trimmingCharacters(in: .whitespacesAndNewlines), !to.isEmpty,
                  let subject = parsed.options["--subject"]?.trimmingCharacters(in: .whitespacesAndNewlines), !subject.isEmpty,
                  let body = parsed.messageText
            else {
                throw ICloudCLIError.usage(
                    message: "Missing required --to, --subject, or -m/--body for 'mail draft add'. Nothing was created.",
                    hint: "Try: icloud mail draft add --to <addr> --subject <subj> -m \"<text>\""
                )
            }
            if parsed.isDryRun {
                let preview = ICloudDryRunMailDraft(to: to, subject: subject, text: body)
                try CLIOutput.emit(data: preview, summary: "Dry run: would save draft to \(to) (nothing created)", parsed: parsed) {
                    "Dry run: would save draft to \(to) (subject: \(subject)). Nothing was created."
                }
                return
            }
            // Creates an unsent draft in Apple Mail (never sends automatically).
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
            let rawID = try ProcessRunner.runAppleScript(script, arguments: [to, subject, body])
            let draftID = rawID.hasPrefix("draft:") ? rawID : "draft:\(rawID)"
            let nowMs = Int64(Date().timeIntervalSince1970 * 1000.0)
            let result = ICloudMailDraftResult(
                id: draftID,
                to: [ICloudMailAddress(name: "", email: to)],
                subject: subject,
                text: body,
                updatedAt: nowMs
            )
            try CLIOutput.emit(data: result, summary: "Saved draft \(draftID) to \(to)", ids: [draftID], count: 1, parsed: parsed) {
                "Draft saved for \(to) (\(draftID))"
            }

        case "edit":
            try parsed.validateAllowed(
                flags: ["--read", "--unread", "--dry-run"],
                options: ["--mailbox"],
                command: "mail edit",
                helpCommand: "icloud mail --help"
            )
            let ids = args.map { $0.trimmingCharacters(in: .whitespacesAndNewlines) }.filter { !$0.isEmpty }
            guard !ids.isEmpty else {
                throw ICloudCLIError.usage(
                    message: "Missing message id for 'mail edit'. Nothing was changed.",
                    hint: "Try: icloud mail edit <id> --mailbox archive|inbox [--read|--unread]"
                )
            }
            let mailbox = parsed.options["--mailbox"]?.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
            let markRead = parsed.flags.contains("--read")
            let markUnread = parsed.flags.contains("--unread")
            if markRead && markUnread {
                throw ICloudCLIError.usage(
                    message: "Cannot pass both --read and --unread. Nothing was changed.",
                    hint: "Try: icloud mail edit \(ids[0]) --read"
                )
            }
            if let mailbox, mailbox != "archive" && mailbox != "inbox" {
                throw ICloudCLIError.usage(
                    message: "Unsupported --mailbox '\(mailbox)'. Nothing was changed.",
                    hint: "Try: icloud mail edit \(ids[0]) --mailbox archive  or  --mailbox inbox"
                )
            }
            let readValue: Bool? = markRead ? true : (markUnread ? false : nil)
            guard mailbox != nil || readValue != nil else {
                throw ICloudCLIError.usage(
                    message: "Specify --mailbox archive|inbox, --read, or --unread for 'mail edit'. Nothing was changed.",
                    hint: "Try: icloud mail edit \(ids[0]) --mailbox archive"
                )
            }
            if parsed.isDryRun {
                let preview = ICloudDryRunMailEdit(ids: ids, mailbox: mailbox, read: readValue)
                try CLIOutput.emit(data: preview, summary: "Dry run: would update \(ids.count) message(s) (nothing changed)", parsed: parsed) {
                    "Dry run: would edit \(ids.count) message(s). Nothing was changed."
                }
                return
            }

            let store = try? AppleMailStore.discoverDefault()
            var done: [String] = []
            var failed: [ICloudBatchFailure] = []
            for rawID in ids {
                let resolved = store?.resolveRFCMessageID(id: rawID) ?? ICloudMailSummary.stripAngleBrackets(rawID)
                do {
                    try applyMailEdit(targetID: resolved, mailbox: mailbox, read: readValue)
                    done.append(rawID)
                } catch let err as ICloudCLIError {
                    failed.append(ICloudBatchFailure(
                        id: rawID,
                        error: ICloudErrorPayload(code: err.code, message: err.message, hint: err.hint)
                    ))
                }
            }

            let batch = ICloudBatchResult(done: done, failed: failed)
            let summary = failed.isEmpty
                ? "Updated \(done.count) message(s)"
                : "Updated \(done.count) message(s), \(failed.count) failed"
            try CLIOutput.emit(data: batch, summary: summary, ids: done, count: done.count, parsed: parsed) {
                summary
            }
            if !failed.isEmpty {
                exit(1)
            }

        case "delete":
            try parsed.validateAllowed(
                flags: ["--yes", "--dry-run"],
                command: "mail delete",
                helpCommand: "icloud mail --help"
            )
            let ids = args.map { $0.trimmingCharacters(in: .whitespacesAndNewlines) }.filter { !$0.isEmpty }
            guard !ids.isEmpty else {
                throw ICloudCLIError.usage(
                    message: "Missing message id for 'mail delete'. Nothing was deleted.",
                    hint: "Try: icloud mail delete <id> --yes (or --dry-run to preview)"
                )
            }
            if parsed.isDryRun {
                let preview = ICloudDryRunMailDelete(ids: ids)
                try CLIOutput.emit(data: preview, summary: "Dry run: would move \(ids.count) message(s) to Trash (nothing deleted)", parsed: parsed) {
                    "Dry run: would move \(ids.count) message(s) to Trash. Nothing was deleted."
                }
                return
            }
            guard parsed.hasYes else {
                throw ICloudCLIError.confirmationRequired(
                    message: "Nothing was moved to Trash. Confirm target message(s) with the owner via ask_question before deleting.",
                    hint: "Try: icloud mail delete \(ids.joined(separator: " ")) --yes (or --dry-run to preview)"
                )
            }

            let store = try? AppleMailStore.discoverDefault()
            var done: [String] = []
            var failed: [ICloudBatchFailure] = []
            for rawID in ids {
                let resolved = store?.resolveRFCMessageID(id: rawID) ?? ICloudMailSummary.stripAngleBrackets(rawID)
                do {
                    try moveMailToTrash(targetID: resolved)
                    done.append(rawID)
                } catch let err as ICloudCLIError {
                    failed.append(ICloudBatchFailure(
                        id: rawID,
                        error: ICloudErrorPayload(code: err.code, message: err.message, hint: err.hint)
                    ))
                }
            }

            let batch = ICloudBatchResult(done: done, failed: failed)
            let summary = failed.isEmpty
                ? "Moved \(done.count) message(s) to Trash"
                : "Moved \(done.count) message(s) to Trash, \(failed.count) failed"
            try CLIOutput.emit(data: batch, summary: summary, ids: done, count: done.count, parsed: parsed) {
                summary
            }
            if !failed.isEmpty {
                exit(1)
            }

        case "open":
            try parsed.validateAllowed(command: "mail open", helpCommand: "icloud mail --help")
            guard let target = args.first?.trimmingCharacters(in: .whitespacesAndNewlines), !target.isEmpty else {
                throw ICloudCLIError.usage(
                    message: "Missing message id for 'mail open'.",
                    hint: "Try: icloud mail open <id>"
                )
            }
            try openItem(target: target, parsed: parsed)

        default:
            throw unknownVerbError(sub, args: args)
        }
    }

    static func openItem(target: String, parsed: ICloudParsedArgs) throws {
        let url: URL
        if target.hasPrefix("message://"), let direct = URL(string: target) {
            url = direct
        } else {
            let store = try? AppleMailStore.discoverDefault()
            let resolved = store?.resolveRFCMessageID(id: target) ?? target
            guard let built = MacDeepLink.mail(messageID: resolved) else {
                throw ICloudCLIError.usage(
                    message: "Invalid mail message identifier: \(target)",
                    hint: "Try: icloud mail list --limit 15"
                )
            }
            url = built
        }
        try ProcessRunner.openURL(url)
        let result = ICloudOpenResult(id: target, url: url.absoluteString, opened: true)
        try CLIOutput.emit(data: result, summary: "Opened \(url.absoluteString)", ids: [target], count: 1, parsed: parsed) {
            "Opened \(url.absoluteString)"
        }
    }

    private static func applyMailEdit(targetID: String, mailbox: String?, read: Bool?) throws {
        let bare = ICloudMailSummary.stripAngleBrackets(targetID)
        let readArg = read.map { $0 ? "read" : "unread" } ?? ""
        let boxArg = mailbox ?? ""
        let script = """
        on run argv
            set bareID to item 1 of argv
            set bracketID to "<" & bareID & ">"
            set targetBox to item 2 of argv
            set readAction to item 3 of argv
            tell application "Mail"
                set didUpdate to false
                repeat with acc in accounts
                    set candidates to {}
                    try
                        set candidates to (every message of inbox whose message id is bareID or message id is bracketID)
                    end try
                    if (count of candidates) is 0 then
                        repeat with mb in mailboxes of acc
                            if name of mb is not in {"Trash", "Deleted Messages", "Bin", "Junk", "Spam"} then
                                try
                                    set foundHere to (every message of mb whose message id is bareID or message id is bracketID)
                                    if (count of foundHere) > 0 then
                                        set candidates to foundHere
                                        exit repeat
                                    end if
                                end try
                            end if
                        end repeat
                    end if
                    if (count of candidates) > 0 then
                        if readAction is "read" then
                            repeat with m in candidates
                                set read status of m to true
                            end repeat
                            set didUpdate to true
                        else if readAction is "unread" then
                            repeat with m in candidates
                                set read status of m to false
                            end repeat
                            set didUpdate to true
                        end if
                        if targetBox is "archive" then
                            set archiveBox to missing value
                            repeat with mb in mailboxes of acc
                                if name of mb is in {"Archive", "All Mail", "Archived"} then
                                    set archiveBox to mb
                                    exit repeat
                                end if
                            end repeat
                            if archiveBox is missing value then
                                error "Archive mailbox not found for account"
                            end if
                            repeat with m in candidates
                                move m to archiveBox
                            end repeat
                            set didUpdate to true
                        else if targetBox is "inbox" then
                            repeat with m in candidates
                                move m to inbox
                            end repeat
                            set didUpdate to true
                        end if
                        if didUpdate then return "ok"
                    end if
                end repeat
            end tell
            error "Message not found: " & bareID
        end run
        """
        _ = try ProcessRunner.runAppleScript(script, arguments: [bare, boxArg, readArg])
    }

    private static func moveMailToTrash(targetID: String) throws {
        let bare = ICloudMailSummary.stripAngleBrackets(targetID)
        let script = """
        on run argv
            set bareID to item 1 of argv
            set bracketID to "<" & bareID & ">"
            tell application "Mail"
                set matchedMsgs to {}
                try
                    set matchedMsgs to (every message of inbox whose message id is bareID or message id is bracketID)
                end try
                if (count of matchedMsgs) is 0 then
                    repeat with acc in accounts
                        repeat with mb in mailboxes of acc
                            if name of mb is not in {"Trash", "Deleted Messages", "Bin"} then
                                try
                                    set foundHere to (every message of mb whose message id is bareID or message id is bracketID)
                                    if (count of foundHere) > 0 then
                                        set matchedMsgs to foundHere
                                        exit repeat
                                    end if
                                end try
                            end if
                        end repeat
                        if (count of matchedMsgs) > 0 then exit repeat
                    end repeat
                end if
                if (count of matchedMsgs) is 0 then
                    error "Message not found: " & bareID
                end if
                repeat with m in matchedMsgs
                    delete m
                end repeat
                return "trashed"
            end tell
        end run
        """
        _ = try ProcessRunner.runAppleScript(script, arguments: [bare])
    }

    private static func unknownVerbError(_ verb: String, args: [String]) -> ICloudCLIError {
        let sampleID = args.first ?? "<id>"
        let hint: String
        switch verb.lowercased() {
        case "read", "get", "view":
            hint = "Try: icloud mail show \(sampleID)"
        case "archive":
            hint = "Try: icloud mail edit \(sampleID) --mailbox archive"
        case "unarchive":
            hint = "Try: icloud mail edit \(sampleID) --mailbox inbox"
        case "trash", "remove", "rm":
            hint = "Try: icloud mail delete \(sampleID) --yes"
        case "send", "compose":
            hint = "Draft first with: icloud mail draft add --to <addr> --subject <subj> -m \"<text>\""
        default:
            hint = "Try: icloud mail --help"
        }
        return ICloudCLIError.usage(message: "Unknown mail verb '\(verb)'. Nothing was changed.", hint: hint)
    }

    private static func formatAddress(_ addr: ICloudMailAddress?) -> String {
        guard let addr else { return "Unknown" }
        if !addr.name.isEmpty && !addr.email.isEmpty && addr.name != addr.email {
            return "\(addr.name) <\(addr.email)>"
        }
        return !addr.email.isEmpty ? addr.email : (addr.name.isEmpty ? "Unknown" : addr.name)
    }

    private static func emitSources(_ messages: [ICloudMailSummary], how: GhostSourceHow, overrideText: String? = nil) {
        let entries = messages.compactMap { m -> GhostSourceEntry? in
            GhostSourceEntry(
                app: "icloud",
                id: "mail:\(m.id)",
                how: how,
                title: m.subject,
                from: formatAddress(m.from),
                at: m.lastAt,
                text: overrideText ?? m.snippet
            )
        }
        GhostSourcesWriter.appendFromEnvironment(entries)
    }
}
