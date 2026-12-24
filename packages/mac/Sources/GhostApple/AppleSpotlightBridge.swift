import Foundation
import GhostCore

enum AppleSpotlightBridge {
    struct SpotlightHit: Codable {
        let path: String
        let name: String
        let modifiedAtMs: Int64?
        let url: String
    }

    static func run(subargs: [String], parsed: ParsedArgs) throws {
        let query = subargs.joined(separator: " ").trimmingCharacters(in: .whitespacesAndNewlines)
        guard !query.isEmpty else {
            throw CLIError.usage("Usage: ghost-apple spotlight <query> [--dir <path>] [--limit N] [--json]")
        }
        let limit = max(1, min(parsed.intOption("--limit", default: 25), 200))

        var args: [String] = []
        if let dir = parsed.options["--dir"], !dir.isEmpty {
            args.append(contentsOf: ["-onlyin", dir])
        }
        args.append(query)

        let result = try ProcessRunner.run("/usr/bin/mdfind", arguments: args)
        guard result.exitCode == 0 else {
            throw CLIError.executionFailed(result.stderr.trimmingCharacters(in: .whitespacesAndNewlines))
        }

        let fm = FileManager.default
        let hits: [SpotlightHit] = result.stdout
            .split(separator: "\n")
            .prefix(limit)
            .compactMap { rawLine -> SpotlightHit? in
                let path = String(rawLine).trimmingCharacters(in: .whitespacesAndNewlines)
                guard path.hasPrefix("/") else { return nil }
                let fileURL = URL(fileURLWithPath: path)
                let attrs = try? fm.attributesOfItem(atPath: path)
                let modDate = attrs?[.modificationDate] as? Date
                let modMs = modDate.map { Int64($0.timeIntervalSince1970 * 1000.0) }
                return SpotlightHit(
                    path: path,
                    name: fileURL.lastPathComponent,
                    modifiedAtMs: modMs,
                    url: fileURL.absoluteString
                )
            }

        let entries = hits.compactMap { h -> GhostSourceEntry? in
            GhostSourceEntry(
                app: "spotlight",
                id: h.url,
                how: .listed,
                title: h.name,
                from: URL(fileURLWithPath: h.path).deletingLastPathComponent().lastPathComponent,
                at: h.modifiedAtMs,
                text: h.path
            )
        }
        GhostSourcesWriter.appendFromEnvironment(entries)

        if parsed.isJSON {
            try CLIOutput.printJSON(hits)
        } else if hits.isEmpty {
            print("No Spotlight matches for \"\(query)\".")
        } else {
            for h in hits {
                print(h.path)
            }
        }
    }
}
