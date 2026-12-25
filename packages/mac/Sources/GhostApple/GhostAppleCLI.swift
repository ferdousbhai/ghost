import Darwin
import Foundation
import GhostCore

enum CLIError: Error, LocalizedError {
    case usage(String)
    case executionFailed(String)

    var errorDescription: String? {
        switch self {
        case .usage(let msg): return msg
        case .executionFailed(let msg): return msg
        }
    }
}

struct ParsedArgs {
    let positionals: [String]
    let flags: Set<String>
    let options: [String: String]

    var isJSON: Bool { flags.contains("--json") }

    func intOption(_ key: String, default fallback: Int) -> Int {
        guard let raw = options[key], let val = Int(raw) else { return fallback }
        return val
    }

    static func parse(_ rawArgs: [String], valueOptions: Set<String>) -> ParsedArgs {
        var positionals: [String] = []
        var flags: Set<String> = []
        var options: [String: String] = [:]
        var i = 0
        var afterDashDash = false

        while i < rawArgs.count {
            let arg = rawArgs[i]
            if !afterDashDash && arg == "--" {
                afterDashDash = true
                i += 1
                continue
            }
            if !afterDashDash && arg.hasPrefix("--") {
                if let eq = arg.firstIndex(of: "=") {
                    let key = String(arg[..<eq])
                    let val = String(arg[arg.index(after: eq)...])
                    options[key] = val
                } else if valueOptions.contains(arg), i + 1 < rawArgs.count {
                    options[arg] = rawArgs[i + 1]
                    i += 1
                } else {
                    flags.insert(arg)
                }
            } else if !afterDashDash && arg == "-h" {
                flags.insert("--help")
            } else {
                positionals.append(arg)
            }
            i += 1
        }
        return ParsedArgs(positionals: positionals, flags: flags, options: options)
    }
}

enum CLIOutput {
    static func printJSON<T: Encodable>(_ value: T) throws {
        let encoder = JSONEncoder()
        encoder.outputFormatting = [.prettyPrinted, .sortedKeys, .withoutEscapingSlashes]
        let data = try encoder.encode(value)
        if let str = String(data: data, encoding: .utf8) {
            print(str)
        }
    }

    static func printError(_ message: String, json: Bool) {
        if json {
            let payload: [String: String] = ["error": message]
            if let data = try? JSONSerialization.data(withJSONObject: payload, options: [.sortedKeys]),
               let text = String(data: data, encoding: .utf8) {
                try? FileHandle.standardError.write(contentsOf: Data((text + "\n").utf8))
                return
            }
        }
        try? FileHandle.standardError.write(contentsOf: Data("ghost-apple: \(message)\n".utf8))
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
            throw CLIError.executionFailed(detail.isEmpty ? "osascript exited with status \(result.exitCode)" : detail)
        }
        return result.stdout.trimmingCharacters(in: .whitespacesAndNewlines)
    }

    /// Opens a validated native macOS deep-link URL via `/usr/bin/open`.
    static func openURL(_ url: URL) throws {
        let allowedSchemes: Set<String> = [
            "message", "messages", "mobilenotes", "x-apple-reminderkit", "ical", "file", "https"
        ]
        guard let scheme = url.scheme?.lowercased(), allowedSchemes.contains(scheme) else {
            throw CLIError.usage("Refused unsupported URL scheme: \(url.absoluteString)")
        }
        let result = try run("/usr/bin/open", arguments: [url.absoluteString])
        guard result.exitCode == 0 else {
            throw CLIError.executionFailed(result.stderr.trimmingCharacters(in: .whitespacesAndNewlines))
        }
    }
}

@main
struct GhostAppleCLI {
    static let valueOptions: Set<String> = [
        "--limit", "--mailbox", "--to", "--subject", "--body",
        "--chat", "--text",
        "--days", "--title", "--start", "--end", "--calendar", "--notes",
        "--list", "--due", "--priority",
        "--folder"
    ]

    static func main() async {
        let rawArgs = Array(CommandLine.arguments.dropFirst())
        let parsed = ParsedArgs.parse(rawArgs, valueOptions: valueOptions)

        if parsed.flags.contains("--help") || parsed.positionals.isEmpty {
            printUsage()
            exit(0)
        }

        let command = parsed.positionals[0]
        let rest = Array(parsed.positionals.dropFirst())

        do {
            switch command {
            case "mail":
                try AppleMailBridge.run(subargs: rest, parsed: parsed)
            case "messages":
                try AppleMessagesBridge.run(subargs: rest, parsed: parsed)
            case "calendar":
                try await AppleCalendarBridge.run(subargs: rest, parsed: parsed)
            case "reminders":
                try await AppleRemindersBridge.run(subargs: rest, parsed: parsed)
            case "notes":
                try AppleNotesBridge.run(subargs: rest, parsed: parsed)
            case "contacts":
                try await AppleContactsBridge.run(subargs: rest, parsed: parsed)
            case "doctor":
                try AppleDoctor.run(parsed: parsed)
            default:
                throw CLIError.usage("Unknown command: \(command)")
            }
        } catch {
            CLIOutput.printError(error.localizedDescription, json: parsed.isJSON)
            exit(1)
        }
    }

    static func printUsage() {
        print("""
        ghost-apple — TCC-isolated macOS bridge for Ghost

        Usage:
          ghost-apple mail list [--limit N] [--mailbox M] [--json]
          ghost-apple mail search <query> [--limit N] [--json]
          ghost-apple mail read <row-id> [--json]
          ghost-apple mail draft --to <addr> --subject <subj> --body <text> [--json]
          ghost-apple mail archive <message-id> [--json]
          ghost-apple mail trash <message-id> [--json]
          ghost-apple mail open <message-id> [--json]

          ghost-apple messages chats [--limit N] [--json]
          ghost-apple messages history --chat <id> [--limit N] [--json]
          ghost-apple messages send --to <handle-or-chat> --text <msg> [--json]
          ghost-apple messages open <chat-id> [--json]

          ghost-apple calendar list [--days N] [--json]
          ghost-apple calendar today [--json]
          ghost-apple calendar create --title <t> --start <iso8601> [--end <iso8601>] [--calendar <name>] [--notes <text>] [--json]
          ghost-apple calendar open <event-id> [--json]

          ghost-apple reminders list [--all] [--list <name>] [--json]
          ghost-apple reminders today [--json]
          ghost-apple reminders add --title <t> [--list <name>] [--due <iso8601>] [--notes <text>] [--priority <0-9>] [--json]
          ghost-apple reminders complete <id> [--json]
          ghost-apple reminders uncomplete <id> [--json]
          ghost-apple reminders open <id> [--json]

          ghost-apple notes list [--limit N] [--folder <name>] [--json]
          ghost-apple notes search <query> [--limit N] [--json]
          ghost-apple notes read <id-or-pk> [--json]
          ghost-apple notes create --title <t> --body <text> [--folder <name>] [--json]
          ghost-apple notes open <identifier> [--json]

          ghost-apple contacts search <query> [--limit N] [--json]
          ghost-apple doctor [--json]
        """)
    }
}
