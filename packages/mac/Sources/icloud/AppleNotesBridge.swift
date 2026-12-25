import Foundation
import GhostCore

enum AppleNotesBridge {
    static func run(subargs: [String], parsed: ICloudParsedArgs) throws {
        guard let sub = subargs.first else {
            throw ICloudCLIError.usage(
                message: "Missing notes verb.",
                hint: "Try: icloud notes list --limit 15"
            )
        }
        let args = Array(subargs.dropFirst())
        let limit = parsed.intOption("--limit", default: ICloudFormatter.defaultListLimit)

        switch sub {
        case "list":
            try parsed.validateAllowed(options: ["--folder", "--limit"], command: "notes list", helpCommand: "icloud notes --help")
            let raw: [AppleNoteSummary]
            do {
                let store = AppleNotesStore.discoverDefault()
                raw = try store.listNotes(limit: limit, folder: parsed.options["--folder"])
            } catch let err as AppleStoreError {
                throw ICloudCLIError.fromStoreError(err, app: "Notes", listCommand: "icloud notes list --limit 15")
            }
            let items = raw.map(ICloudNoteItem.from)
            emitSources(items, how: .listed)
            let summary = ICloudFormatter.listSummary(count: items.count, singular: "note", limit: limit)
            try CLIOutput.emit(
                data: items,
                summary: summary,
                ids: items.map(\.id),
                count: items.count,
                parsed: parsed
            ) {
                guard !items.isEmpty else { return "No matches (0)." }
                var lines = items.map { n in
                    let folder = n.folder.map { " [\($0)]" } ?? ""
                    return "[\(n.id)] \(n.title)\(folder)"
                }
                lines.append(summary)
                return lines.joined(separator: "\n")
            }

        case "search":
            try parsed.validateAllowed(options: ["--limit"], command: "notes search", helpCommand: "icloud notes --help")
            let query = args.joined(separator: " ").trimmingCharacters(in: .whitespacesAndNewlines)
            guard !query.isEmpty else {
                throw ICloudCLIError.usage(
                    message: "Missing search query for 'notes search'.",
                    hint: "Try: icloud notes search \"<query>\" --limit 15"
                )
            }
            let raw: [AppleNoteSummary]
            do {
                let store = AppleNotesStore.discoverDefault()
                raw = try store.searchNotes(query: query, limit: limit)
            } catch let err as AppleStoreError {
                throw ICloudCLIError.fromStoreError(err, app: "Notes", listCommand: "icloud notes list --limit 15")
            }
            let items = raw.map(ICloudNoteItem.from)
            emitSources(items, how: .listed)
            let summary = ICloudFormatter.listSummary(count: items.count, singular: "note", limit: limit)
            try CLIOutput.emit(
                data: items,
                summary: summary,
                ids: items.map(\.id),
                count: items.count,
                parsed: parsed
            ) {
                guard !items.isEmpty else { return "No matches (0)." }
                var lines = items.map { n in
                    let folder = n.folder.map { " [\($0)]" } ?? ""
                    return "[\(n.id)] \(n.title)\(folder)"
                }
                lines.append(summary)
                return lines.joined(separator: "\n")
            }

        case "show":
            try parsed.validateAllowed(command: "notes show", helpCommand: "icloud notes --help")
            let id = args.joined(separator: " ").trimmingCharacters(in: .whitespacesAndNewlines)
            guard !id.isEmpty else {
                throw ICloudCLIError.usage(
                    message: "Missing note id or title for 'notes show'.",
                    hint: "Try: icloud notes show <id>  (list notes with: icloud notes list --limit 15)"
                )
            }
            let detail: AppleNoteDetail
            do {
                let store = AppleNotesStore.discoverDefault()
                detail = try store.readNote(identifierOrPK: id)
            } catch let err as AppleStoreError {
                throw ICloudCLIError.fromStoreError(err, app: "Notes", listCommand: "icloud notes list --limit 15")
            }
            let shown = ICloudNoteShow.from(detail)
            emitSources([ICloudNoteItem.from(detail.summary)], how: .read, overrideText: shown.body)
            try CLIOutput.emit(
                data: shown,
                summary: shown.title,
                ids: [shown.id],
                count: 1,
                parsed: parsed
            ) {
                var lines = ["# \(shown.title)"]
                if let link = shown.deepLink {
                    lines.append("Link: \(link)")
                }
                lines.append("")
                lines.append(shown.body)
                return lines.joined(separator: "\n")
            }

        case "add":
            try parsed.validateAllowed(
                flags: ["--dry-run"],
                options: ["--title", "--folder", "--body", "--message", "-m", "--text"],
                command: "notes add",
                helpCommand: "icloud notes --help"
            )
            let positionalTitle = args.joined(separator: " ").trimmingCharacters(in: .whitespacesAndNewlines)
            let optTitle = parsed.options["--title"]?.trimmingCharacters(in: .whitespacesAndNewlines) ?? ""
            let title = !optTitle.isEmpty ? optTitle : positionalTitle
            guard !title.isEmpty else {
                throw ICloudCLIError.usage(
                    message: "Missing note title for 'notes add'. Nothing was created.",
                    hint: "Try: icloud notes add \"<title>\" --body \"<text>\" [--folder <name>]"
                )
            }
            let folder = parsed.options["--folder"]?.trimmingCharacters(in: .whitespacesAndNewlines) ?? "Notes"
            let body = parsed.messageText ?? ""

            if parsed.isDryRun {
                let preview = ICloudDryRunNoteAdd(title: title, folder: folder, bodyLength: body.count)
                try CLIOutput.emit(data: preview, summary: "Dry run: would add note '\(title)' in \(folder) (nothing created)", parsed: parsed) {
                    "Dry run: would add note '\(title)' in \(folder). Nothing was created."
                }
                return
            }

            // Never writes NoteStore.sqlite directly — uses Apple Notes Automation API so CloudKit stays consistent.
            let htmlBody: String
            if body.isEmpty {
                htmlBody = "<h1>\(escapeHTML(title))</h1>"
            } else {
                htmlBody = "<h1>\(escapeHTML(title))</h1><p>\(escapeHTML(body).replacingOccurrences(of: "\n", with: "<br>"))</p>"
            }
            let script = """
            on run argv
                set folderName to item 1 of argv
                set noteHTML to item 2 of argv
                tell application "Notes"
                    set targetFolder to missing value
                    repeat with f in folders
                        if name of f is folderName then
                            set targetFolder to f
                            exit repeat
                        end if
                    end repeat
                    if targetFolder is missing value then
                        set targetFolder to default folder of default account
                    end if
                    set createdNote to make new note at targetFolder with properties {body:noteHTML}
                    return id of createdNote as string
                end tell
            end run
            """
            let noteID = try ProcessRunner.runAppleScript(script, arguments: [folder, htmlBody])
            let result = ICloudNoteAddResult(action: "new", id: noteID, title: title, folder: folder)
            try CLIOutput.emit(data: result, summary: "Added note '\(title)' in \(folder)", ids: [noteID], count: 1, parsed: parsed) {
                "Added note \"\(title)\" in \(folder) (\(noteID))"
            }

        case "open":
            try parsed.validateAllowed(command: "notes open", helpCommand: "icloud notes --help")
            guard let id = args.first?.trimmingCharacters(in: .whitespacesAndNewlines), !id.isEmpty else {
                throw ICloudCLIError.usage(
                    message: "Missing note identifier for 'notes open'.",
                    hint: "Try: icloud notes open <id>"
                )
            }
            try openItem(id: id, parsed: parsed)

        default:
            let sample = args.first ?? "<id>"
            let hint: String
            switch sub.lowercased() {
            case "read", "get", "view":
                hint = "Try: icloud notes show \(sample)"
            case "create", "new":
                hint = "Try: icloud notes add \"<title>\" --body \"<text>\""
            default:
                hint = "Try: icloud notes --help"
            }
            throw ICloudCLIError.usage(message: "Unknown notes verb '\(sub)'. Nothing was changed.", hint: hint)
        }
    }

    static func openItem(id: String, parsed: ICloudParsedArgs) throws {
        let url: URL
        if id.hasPrefix("mobilenotes://"), let direct = URL(string: id) {
            url = direct
        } else if let built = MacDeepLink.note(identifier: id) {
            url = built
        } else {
            throw ICloudCLIError.usage(
                message: "Invalid note identifier: \(id)",
                hint: "Try: icloud notes list --limit 15"
            )
        }
        try ProcessRunner.openURL(url)
        let result = ICloudOpenResult(id: id, url: url.absoluteString, opened: true)
        try CLIOutput.emit(data: result, summary: "Opened \(url.absoluteString)", ids: [id], count: 1, parsed: parsed) {
            "Opened \(url.absoluteString)"
        }
    }

    private static func escapeHTML(_ text: String) -> String {
        text
            .replacingOccurrences(of: "&", with: "&amp;")
            .replacingOccurrences(of: "<", with: "&lt;")
            .replacingOccurrences(of: ">", with: "&gt;")
            .replacingOccurrences(of: "\"", with: "&quot;")
    }

    private static func emitSources(_ notes: [ICloudNoteItem], how: GhostSourceHow, overrideText: String? = nil) {
        let entries = notes.compactMap { n -> GhostSourceEntry? in
            GhostSourceEntry(
                app: "icloud",
                id: "notes:\(n.id)",
                how: how,
                title: n.title,
                from: n.folder,
                at: n.modifiedMs,
                text: overrideText ?? n.snippet
            )
        }
        GhostSourcesWriter.appendFromEnvironment(entries)
    }
}
