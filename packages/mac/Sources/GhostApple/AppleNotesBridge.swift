import Foundation
import GhostCore

enum AppleNotesBridge {
    struct CreateResult: Codable {
        let ok: Bool
        let title: String
        let folder: String
        let noteID: String
    }

    static func run(subargs: [String], parsed: ParsedArgs) throws {
        guard let sub = subargs.first else {
            throw CLIError.usage("Usage: ghost-apple notes <list|search|read|create|open> ...")
        }
        let args = Array(subargs.dropFirst())
        let limit = parsed.intOption("--limit", default: 25)

        switch sub {
        case "list":
            let store = AppleNotesStore.discoverDefault()
            let notes = try store.listNotes(limit: limit, folder: parsed.options["--folder"])
            emitSources(notes, how: .listed)
            if parsed.isJSON {
                try CLIOutput.printJSON(notes)
            } else {
                for n in notes {
                    let folder = n.folder.map { " [\($0)]" } ?? ""
                    print("[\(n.identifier)] \(n.title)\(folder)")
                }
            }

        case "search":
            guard !args.isEmpty else {
                throw CLIError.usage("Usage: ghost-apple notes search <query> [--limit N] [--json]")
            }
            let store = AppleNotesStore.discoverDefault()
            let notes = try store.searchNotes(query: args.joined(separator: " "), limit: limit)
            emitSources(notes, how: .listed)
            if parsed.isJSON {
                try CLIOutput.printJSON(notes)
            } else {
                for n in notes {
                    print("[\(n.identifier)] \(n.title)")
                }
            }

        case "read":
            guard let id = args.first, !id.isEmpty else {
                throw CLIError.usage("Usage: ghost-apple notes read <id-or-pk> [--json]")
            }
            let store = AppleNotesStore.discoverDefault()
            let detail = try store.readNote(identifierOrPK: id)
            emitSources([detail.summary], how: .read, overrideText: detail.body)
            if parsed.isJSON {
                try CLIOutput.printJSON(detail)
            } else {
                print("# \(detail.summary.title)")
                if let link = detail.summary.deepLink {
                    print("Link: \(link)")
                }
                print("")
                print(detail.body)
            }

        case "create":
            guard let title = parsed.options["--title"], !title.isEmpty,
                  let body = parsed.options["--body"]
            else {
                throw CLIError.usage("Usage: ghost-apple notes create --title <t> --body <text> [--folder <name>] [--json]")
            }
            let folder = parsed.options["--folder"] ?? "Notes"
            // Never writes NoteStore.sqlite directly — uses Apple Notes Automation API so CloudKit stays consistent.
            let htmlBody = "<h1>\(escapeHTML(title))</h1><p>\(escapeHTML(body).replacingOccurrences(of: "\n", with: "<br>"))</p>"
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
            let result = CreateResult(ok: true, title: title, folder: folder, noteID: noteID)
            if parsed.isJSON {
                try CLIOutput.printJSON(result)
            } else {
                print("Created note \"\(title)\" in \(folder) (\(noteID))")
            }

        case "open":
            guard let id = args.first, !id.isEmpty else {
                throw CLIError.usage("Usage: ghost-apple notes open <identifier> [--json]")
            }
            let url: URL
            if id.hasPrefix("mobilenotes://"), let direct = URL(string: id) {
                url = direct
            } else if let built = MacDeepLink.note(identifier: id) {
                url = built
            } else {
                throw CLIError.usage("Invalid note identifier: \(id)")
            }
            try ProcessRunner.openURL(url)
            if parsed.isJSON {
                try CLIOutput.printJSON(["ok": "true", "url": url.absoluteString])
            } else {
                print("Opened \(url.absoluteString)")
            }

        default:
            throw CLIError.usage("Unknown notes subcommand: \(sub)")
        }
    }

    private static func escapeHTML(_ text: String) -> String {
        text
            .replacingOccurrences(of: "&", with: "&amp;")
            .replacingOccurrences(of: "<", with: "&lt;")
            .replacingOccurrences(of: ">", with: "&gt;")
            .replacingOccurrences(of: "\"", with: "&quot;")
    }

    private static func emitSources(_ notes: [AppleNoteSummary], how: GhostSourceHow, overrideText: String? = nil) {
        let entries = notes.compactMap { n -> GhostSourceEntry? in
            GhostSourceEntry(
                app: "apple-notes",
                id: n.deepLink ?? "note:\(n.identifier)",
                how: how,
                title: n.title,
                from: n.folder,
                at: n.modifiedAtMs,
                text: overrideText ?? n.snippet
            )
        }
        GhostSourcesWriter.appendFromEnvironment(entries)
    }
}
