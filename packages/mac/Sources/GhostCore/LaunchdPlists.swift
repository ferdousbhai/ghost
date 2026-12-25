import Foundation

public enum LaunchdValidationError: Error, LocalizedError, Equatable, Sendable {
    case invalidPlist(String)
    case missingKey(String)
    case insecureBindAddress(String)
    case invalidSchedule(String)

    public var errorDescription: String? {
        switch self {
        case .invalidPlist(let msg): return "Invalid launchd plist: \(msg)"
        case .missingKey(let key): return "LaunchAgent plist missing required key: \(key)"
        case .insecureBindAddress(let msg): return msg
        case .invalidSchedule(let msg): return msg
        }
    }
}

public struct LaunchdPlistReport: Equatable, Sendable {
    public let label: String
    public let bundleProgram: String?
    public let programArguments: [String]
    public let keepAlive: Bool
    public let runAtLoad: Bool
    public let calendarHour: Int?
    public let calendarMinute: Int?
}

/// Generates and validates LaunchAgent property lists for Ghost on macOS.
public enum LaunchdPlists {
    public static let ghostdLabel = "com.ferdousbhai.ghostd"
    public static let litertLMLabel = "com.ferdousbhai.litert-lm"
    public static let ghostReviewLabel = "com.ferdousbhai.ghost-review"

    public static func ghostdPlist(
        binaryPath: String = "/opt/homebrew/bin/ghostd",
        logDirectory: String = "/tmp"
    ) throws -> Data {
        let dict: [String: Any] = [
            "Label": ghostdLabel,
            "ProgramArguments": [binaryPath],
            "RunAtLoad": true,
            "KeepAlive": true,
            "ProcessType": "Background",
            "EnvironmentVariables": [
                "PATH": "/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin",
                "LITERT_LM_BASE_URL": "http://127.0.0.1:9379",
            ],
            "StandardOutPath": "\(logDirectory)/ghostd.out.log",
            "StandardErrorPath": "\(logDirectory)/ghostd.err.log",
        ]
        return try serializeXML(dict)
    }

    /// Generates `com.ferdousbhai.litert-lm.plist`, strictly binding loopback (`127.0.0.1:9379`).
    /// Backend selection (`npu`, `gpu`, or `cpu`) is configured in `~/.litert-lm/config.json` (or `--config <path>`),
    /// because `litert-lm serve` (0.21+) takes `--config` rather than a `--backend` CLI flag.
    public static func litertLMPlist(
        binaryPath: String = "/opt/homebrew/bin/litert-lm",
        port: UInt16 = 9379,
        configPath: String? = nil,
        logDirectory: String = "/tmp"
    ) throws -> Data {
        var args = [
            binaryPath,
            "serve",
            "--host", "127.0.0.1",
            "--port", String(port),
        ]
        if let configPath, !configPath.isEmpty {
            args.append(contentsOf: ["--config", configPath])
        }
        let dict: [String: Any] = [
            "Label": litertLMLabel,
            "ProgramArguments": args,
            "RunAtLoad": true,
            "KeepAlive": true,
            "ProcessType": "Background",
            "StandardOutPath": "\(logDirectory)/litert-lm.out.log",
            "StandardErrorPath": "\(logDirectory)/litert-lm.err.log",
        ]
        return try serializeXML(dict)
    }

    /// Generates a `~/.litert-lm/config.json` payload matching `litert-lm` 0.21+ `config_schema.json`.
    /// Defaults `thinking` to `true` (disabling thinking causes safety regressions and tool loops on Gemma 4 E2B).
    public static func litertLMConfigJSON(
        backend: String = "npu",
        maxNumTokens: Int = 16384,
        thinking: Bool = true,
        enableMetalResidencySet: Bool? = nil
    ) throws -> Data {
        let normalized = backend.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        guard ["npu", "gpu", "cpu"].contains(normalized) else {
            throw LaunchdValidationError.invalidPlist("Unsupported litert-lm backend: \(backend)")
        }
        guard maxNumTokens > 0 else {
            throw LaunchdValidationError.invalidPlist("max_num_tokens must be positive: \(maxNumTokens)")
        }
        var defaults: [String: Any] = [
            "backend": normalized,
            "max_num_tokens": maxNumTokens,
            "thinking": thinking,
        ]
        if let enableMetalResidencySet {
            defaults["gpu_enable_metal_residency_set"] = enableMetalResidencySet
        }
        return try JSONSerialization.data(
            withJSONObject: ["default": defaults],
            options: [.prettyPrinted, .sortedKeys]
        )
    }

    /// Generates `com.ferdousbhai.ghost-review.plist` scheduled daily at 09:00 local time.
    public static func ghostReviewPlist(
        ghostBinaryPath: String = "/opt/homebrew/bin/ghost",
        hour: Int = 9,
        minute: Int = 0,
        logDirectory: String = "/tmp"
    ) throws -> Data {
        let dict: [String: Any] = [
            "Label": ghostReviewLabel,
            "ProgramArguments": [
                ghostBinaryPath,
                "say",
                "--aside",
                "Run daily review (ghost help review)",
            ],
            "StartCalendarInterval": [
                "Hour": hour,
                "Minute": minute,
            ],
            "RunAtLoad": false,
            "KeepAlive": false,
            "ProcessType": "Background",
            "StandardOutPath": "\(logDirectory)/ghost-review.out.log",
            "StandardErrorPath": "\(logDirectory)/ghost-review.err.log",
        ]
        return try serializeXML(dict)
    }

    public static func validate(data: Data) throws -> LaunchdPlistReport {
        let raw: Any
        do {
            raw = try PropertyListSerialization.propertyList(from: data, options: [], format: nil)
        } catch {
            throw LaunchdValidationError.invalidPlist(error.localizedDescription)
        }
        guard let dict = raw as? [String: Any] else {
            throw LaunchdValidationError.invalidPlist("Top-level plist object must be a dictionary.")
        }
        guard let label = dict["Label"] as? String, !label.isEmpty else {
            throw LaunchdValidationError.missingKey("Label")
        }

        let bundleProgram: String?
        if let rawBundleProgram = dict["BundleProgram"] {
            guard let path = rawBundleProgram as? String else {
                throw LaunchdValidationError.invalidPlist("BundleProgram must be a string.")
            }
            let trimmed = path.trimmingCharacters(in: .whitespacesAndNewlines)
            guard !trimmed.isEmpty,
                  !trimmed.hasPrefix("/"),
                  !trimmed.split(separator: "/").contains(".."),
                  trimmed.hasPrefix("Contents/")
            else {
                throw LaunchdValidationError.invalidPlist("Invalid BundleProgram relative path: \(path)")
            }
            bundleProgram = trimmed
        } else {
            bundleProgram = nil
        }

        let args = (dict["ProgramArguments"] as? [String]) ?? []
        guard !args.isEmpty || bundleProgram != nil else {
            throw LaunchdValidationError.missingKey("ProgramArguments")
        }

        let keepAlive = (dict["KeepAlive"] as? Bool) ?? false
        let runAtLoad = (dict["RunAtLoad"] as? Bool) ?? false

        // Security & CLI invariants for litert-lm serve:
        // 1. Always explicitly pass loopback `--host 127.0.0.1`.
        // 2. Reject invalid `--backend` flag (litert-lm 0.21+ configures backend via config.json).
        let isLiteRTLM = label.contains("litert-lm")
            || args.first?.lowercased().hasSuffix("litert-lm") == true
            || bundleProgram?.lowercased().hasSuffix("litert-lm") == true
        if isLiteRTLM {
            try validateLoopbackHost(in: args)
            if args.contains(where: { $0 == "--backend" || $0.hasPrefix("--backend=") }) {
                throw LaunchdValidationError.invalidPlist(
                    "litert-lm serve does not accept --backend; configure backend in ~/.litert-lm/config.json or pass --config."
                )
            }
        }

        var calHour: Int?
        var calMinute: Int?
        if let schedule = dict["StartCalendarInterval"] as? [String: Any] {
            if let h = schedule["Hour"] as? Int {
                guard (0...23).contains(h) else {
                    throw LaunchdValidationError.invalidSchedule("StartCalendarInterval Hour out of range: \(h)")
                }
                calHour = h
            }
            if let m = schedule["Minute"] as? Int {
                guard (0...59).contains(m) else {
                    throw LaunchdValidationError.invalidSchedule("StartCalendarInterval Minute out of range: \(m)")
                }
                calMinute = m
            }
        }

        if label.contains("ghost-review") {
            guard calHour != nil, calMinute != nil else {
                throw LaunchdValidationError.invalidSchedule("ghost-review plist must specify StartCalendarInterval Hour and Minute.")
            }
            if keepAlive {
                throw LaunchdValidationError.invalidSchedule("ghost-review scheduled job must not set KeepAlive = true.")
            }
        }

        return LaunchdPlistReport(
            label: label,
            bundleProgram: bundleProgram,
            programArguments: args,
            keepAlive: keepAlive,
            runAtLoad: runAtLoad,
            calendarHour: calHour,
            calendarMinute: calMinute
        )
    }

    private static func validateLoopbackHost(in args: [String]) throws {
        var hostValue: String?
        for (i, arg) in args.enumerated() {
            if arg == "--host" && i + 1 < args.count {
                hostValue = args[i + 1]
                break
            }
            if arg.hasPrefix("--host=") {
                hostValue = String(arg.dropFirst("--host=".count))
                break
            }
        }
        guard let host = hostValue?.trimmingCharacters(in: .whitespacesAndNewlines).lowercased(),
              !host.isEmpty
        else {
            throw LaunchdValidationError.insecureBindAddress(
                "litert-lm plist MUST explicitly pass `--host 127.0.0.1` (default binds 0.0.0.0)."
            )
        }
        let allowedLoopback: Set<String> = ["127.0.0.1", "localhost", "::1"]
        guard allowedLoopback.contains(host) else {
            throw LaunchdValidationError.insecureBindAddress(
                "litert-lm plist binds non-loopback host \"\(host)\"; must be 127.0.0.1."
            )
        }
    }

    private static func serializeXML(_ dict: [String: Any]) throws -> Data {
        try PropertyListSerialization.data(fromPropertyList: dict, format: .xml, options: 0)
    }
}
