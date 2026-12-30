import Darwin
import Foundation
import GhostCore

enum CLIOutput {
    static var isTTY: Bool {
        isatty(STDOUT_FILENO) != 0
    }

    static func emit<T: Encodable>(
        data: T,
        summary: String,
        ids: [String]? = nil,
        count: Int? = nil,
        parsed: ICloudParsedArgs,
        styled: () -> String
    ) throws {
        let mode = parsed.outputMode(isTTY: isTTY)
        let text = try ICloudFormatter.formatSuccess(
            data: data,
            summary: summary,
            ids: ids,
            count: count,
            mode: mode,
            styled: styled
        )
        print(text)
    }

    static func emitError(_ error: ICloudCLIError, parsed: ICloudParsedArgs) {
        let mode = parsed.outputMode(isTTY: isTTY)
        let text = ICloudFormatter.formatError(error, machine: mode.isMachine)
        try? FileHandle.standardError.write(contentsOf: Data((text + "\n").utf8))
    }
}

enum ProcessRunner {
    struct Output {
        let exitCode: Int32
        let stdout: String
        let stderr: String
    }

    /// Runs an executable directly with explicit argument array (never invokes a shell).
    static func run(_ executablePath: String, arguments: [String]) throws -> Output {
        let process = Process()
        process.executableURL = URL(fileURLWithPath: executablePath)
        process.arguments = arguments

        let stdoutPipe = Pipe()
        let stderrPipe = Pipe()
        process.standardOutput = stdoutPipe
        process.standardError = stderrPipe

        try process.run()
        var outData = Data()
        var errData = Data()
        let group = DispatchGroup()
        group.enter()
        DispatchQueue.global(qos: .userInitiated).async {
            errData = (try? stderrPipe.fileHandleForReading.readToEnd()) ?? Data()
            group.leave()
        }
        outData = (try? stdoutPipe.fileHandleForReading.readToEnd()) ?? Data()
        group.wait()
        process.waitUntilExit()

        return Output(
            exitCode: process.terminationStatus,
            stdout: String(decoding: outData, as: UTF8.self),
            stderr: String(decoding: errData, as: UTF8.self)
        )
    }

    /// Runs bounded AppleScript passing all dynamic values via `argv` (`on run argv`), eliminating script injection.
    static func runAppleScript(_ script: String, arguments: [String] = []) throws -> String {
        var args = ["-e", script]
        if !arguments.isEmpty {
            args.append("--")
            args.append(contentsOf: arguments)
        }
        let result = try run("/usr/bin/osascript", arguments: args)
        guard result.exitCode == 0 else {
            let detail = result.stderr.trimmingCharacters(in: .whitespacesAndNewlines)
            if detail.contains("-1743") || detail.lowercased().contains("not authorized to send apple events") {
                throw ICloudCLIError.tccDenied(app: "Automation")
            }
            throw ICloudCLIError.executionFailed(
                message: detail.isEmpty ? "osascript exited with status \(result.exitCode)" : detail,
                hint: "Try: icloud doctor"
            )
        }
        return result.stdout.trimmingCharacters(in: .whitespacesAndNewlines)
    }

    /// Opens a validated native macOS deep-link URL via `/usr/bin/open`.
    static func openURL(_ url: URL) throws {
        let allowedSchemes: Set<String> = [
            "message", "messages", "mobilenotes", "x-apple-reminderkit", "ical", "file", "https", "whatsapp", "sgnl"
        ]
        guard let scheme = url.scheme?.lowercased(), allowedSchemes.contains(scheme) else {
            throw ICloudCLIError.usage(
                message: "Refused unsupported URL scheme: \(url.absoluteString)",
                hint: "Try: icloud open <mail|messages|calendar|reminders|notes>:<id>"
            )
        }
        let result = try run("/usr/bin/open", arguments: [url.absoluteString])
        guard result.exitCode == 0 else {
            throw ICloudCLIError.executionFailed(
                message: result.stderr.trimmingCharacters(in: .whitespacesAndNewlines),
                hint: nil
            )
        }
    }
}

@main
struct ICloudCLI {
    static let cliVersion = "0.30.4"

    static func main() async {
        let rawArgs = Array(CommandLine.arguments.dropFirst())
        let parsed = ICloudParsedArgs.parse(rawArgs)

        if parsed.flags.contains("--version") {
            print("icloud \(cliVersion) (macos)")
            exit(0)
        }

        if parsed.positionals.isEmpty {
            printUsage()
            exit(0)
        }

        let command = parsed.positionals[0]
        let rest = Array(parsed.positionals.dropFirst())

        if parsed.isHelp {
            printUsage(for: command)
            exit(0)
        }

        do {
            switch command {
            case "mail":
                try AppleMailBridge.run(subargs: rest, parsed: parsed)
            case "messages":
                try AppleMessagesBridge.run(subargs: rest, parsed: parsed)
            case "whatsapp":
                try AppleMessagesBridge.run(app: .whatsapp, subargs: rest, parsed: parsed)
            case "signal":
                try AppleMessagesBridge.run(app: .signal, subargs: rest, parsed: parsed)
            case "calendar":
                try await AppleCalendarBridge.run(subargs: rest, parsed: parsed)
            case "reminders":
                try await AppleRemindersBridge.run(subargs: rest, parsed: parsed)
            case "notes":
                try AppleNotesBridge.run(subargs: rest, parsed: parsed)
            case "contacts":
                try await AppleContactsBridge.run(subargs: rest, parsed: parsed)
            case "open":
                try runTopLevelOpen(subargs: rest, parsed: parsed)
            case "auth":
                try AppleDoctor.runAuth(subargs: rest, parsed: parsed)
            case "doctor":
                try AppleDoctor.run(parsed: parsed)
            default:
                throw unknownCommandError(command)
            }
        } catch let err as ICloudCLIError {
            CLIOutput.emitError(err, parsed: parsed)
            exit(err.exitCode)
        } catch {
            let wrapped = ICloudCLIError.executionFailed(message: error.localizedDescription, hint: "Try: icloud doctor")
            CLIOutput.emitError(wrapped, parsed: parsed)
            exit(1)
        }
    }

    private static func runTopLevelOpen(subargs: [String], parsed: ICloudParsedArgs) throws {
        try parsed.validateAllowed(command: "open", helpCommand: "icloud --help")
        guard let target = subargs.first?.trimmingCharacters(in: .whitespacesAndNewlines),
              let colon = target.firstIndex(of: ":")
        else {
            throw ICloudCLIError.usage(
                message: "Expected <app>:<id> target for 'open'.",
                hint: "Try: icloud open mail:<id> | messages:<id> | calendar:<id> | reminders:<id> | notes:<id>"
            )
        }
        let app = String(target[..<colon]).lowercased()
        let itemID = String(target[target.index(after: colon)...])
        guard !itemID.isEmpty else {
            throw ICloudCLIError.usage(
                message: "Missing item id after '\(app):'.",
                hint: "Try: icloud \(app) list --limit 15"
            )
        }
        switch app {
        case "mail":
            try AppleMailBridge.openItem(target: itemID, parsed: parsed)
        case "messages":
            try AppleMessagesBridge.openItem(target: itemID, parsed: parsed)
        case "whatsapp":
            try AppleMessagesBridge.openItem(app: .whatsapp, target: itemID, parsed: parsed)
        case "signal":
            try AppleMessagesBridge.openItem(app: .signal, target: itemID, parsed: parsed)
        case "calendar":
            try AppleCalendarBridge.openItem(id: itemID, parsed: parsed)
        case "reminders":
            try AppleRemindersBridge.openItem(id: itemID, parsed: parsed)
        case "notes":
            try AppleNotesBridge.openItem(id: itemID, parsed: parsed)
        default:
            throw ICloudCLIError.usage(
                message: "Unknown app '\(app)' in 'icloud open \(target)'.",
                hint: "Try: icloud open mail:<id> | messages:<id> | calendar:<id> | reminders:<id> | notes:<id>"
            )
        }
    }

    private static func unknownCommandError(_ command: String) -> ICloudCLIError {
        let hint: String
        switch command.lowercased() {
        case "search", "find":
            hint = "Try: icloud mail search \"<q>\" | icloud messages search \"<q>\" | icloud notes search \"<q>\" | icloud contacts search \"<q>\""
        case "status":
            hint = "Try: icloud auth status  or  icloud doctor"
        case "imessage", "sms", "chat", "chats":
            hint = "Try: icloud messages chats --limit 15"
        case "cal", "events":
            hint = "Try: icloud calendar list --range week"
        case "todo", "todos", "tasks":
            hint = "Try: icloud reminders list"
        case "note":
            hint = "Try: icloud notes list --limit 15"
        case "contact", "people":
            hint = "Try: icloud contacts list"
        default:
            hint = "Try: icloud --help"
        }
        return ICloudCLIError.usage(message: "Unknown command '\(command)'.", hint: hint)
    }

    static func printUsage(for topic: String? = nil) {
        switch topic {
        case "mail":
            print("""
            Usage:
              icloud mail list [--mailbox inbox|archive|sent|all] [--unread] [--limit N] [--quiet|--json]
              icloud mail search "<q>" [--limit N] [--quiet|--json]
              icloud mail show <id> [--quiet|--json]
              icloud mail draft add --to <a> --subject <s> (-m|--body) <b> [--dry-run] [--quiet|--json]
              icloud mail edit <id>... [--mailbox archive|inbox] [--read|--unread] [--dry-run] [--quiet|--json]
              icloud mail delete <id>... --yes [--dry-run] [--quiet|--json]
              icloud mail open <id> [--quiet|--json]
            """)
        case "messages":
            print("""
            Usage:
              icloud messages chats [--limit N] [--quiet|--json]
              icloud messages history --chat <id> [--limit N] [--before <message id>] [--quiet|--json]
              icloud messages search "<q>" [--chat <id>] [--limit N] [--quiet|--json]
              icloud messages send --to <id> (-m|--text) "<msg>" --yes [--dry-run] [--quiet|--json]
              icloud messages open <id> [--quiet|--json]
            """)
        case "whatsapp", "signal":
            print("""
            Usage (read-only; nothing is sent or marked read):
              icloud \(topic ?? "") chats [--limit N] [--quiet|--json]
              icloud \(topic ?? "") history --chat <id|+number> [--limit N] [--before <message id>] [--quiet|--json]
              icloud \(topic ?? "") search "<q>" [--chat <id|+number>] [--limit N] [--quiet|--json]
              icloud \(topic ?? "") open <id> [--quiet|--json]
            """)
        case "calendar":
            print("""
            Usage:
              icloud calendar list [--range today|week] [--days N] [--from DAY] [--limit N] [--quiet|--json]
              icloud calendar add --title <t> --start <when> [--end <when>] [--calendar <name>] [--location <l>] [--notes <n>] [--dry-run] [--quiet|--json]
              icloud calendar open <id> [--quiet|--json]
            """)
        case "reminders":
            print("""
            Usage:
              icloud reminders list [--list <name>] [--done|--include-done|--all] [--due-before <when>] [--due-after <when>] [--limit N] [--quiet|--json]
              icloud reminders add <title> [--list <name>] [--due <when>] [--notes <n>] [--priority high|medium|low] [--dry-run] [--quiet|--json]
              icloud reminders edit <id> [--done|--undone] [--title <t>] [--due <when>|--no-due] [--notes <n>] [--dry-run] [--quiet|--json]
              icloud reminders open <id> [--quiet|--json]
            """)
        case "notes":
            print("""
            Usage:
              icloud notes list [--folder <f>] [--limit N] [--quiet|--json]
              icloud notes search "<q>" [--limit N] [--quiet|--json]
              icloud notes show <id> [--quiet|--json]
              icloud notes add <title> [--folder <f>] [--body <b>] [--dry-run] [--quiet|--json]
              icloud notes open <id> [--quiet|--json]
            """)
        case "contacts":
            print("""
            Usage:
              icloud contacts list [query] [--limit N] [--quiet|--json]
              icloud contacts search "<q>" [--limit N] [--quiet|--json]
            """)
        case "auth", "doctor":
            print("""
            Usage:
              icloud auth status [--quiet|--json]
              icloud doctor [--quiet|--json]
            """)
        default:
            print("""
            icloud — unified macOS Apple-app CLI for Ghost (TCC/FDA-isolated)

            Output flags (any position): --quiet (bare JSON data), --json (envelope, default when piped), --styled, --ids-only, --count

            Commands:
              icloud mail list|search|show|draft add|edit|delete --yes|open
              icloud messages chats|history|search|send --yes|open
              icloud whatsapp chats|history|search|open
              icloud signal chats|history|search|open
              icloud calendar list|add|open
              icloud reminders list|add|edit|open
              icloud notes list|search|show|add|open
              icloud contacts list|search
              icloud open <mail|messages|whatsapp|signal|calendar|reminders|notes>:<id>
              icloud auth status
              icloud doctor

            Run `icloud <app> --help` for exact flags.
            """)
        }
    }
}
