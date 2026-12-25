import CoreFoundation
import Foundation

public enum AppBundleValidationError: Error, LocalizedError, Equatable, Sendable {
    case missingFile(String)
    case notExecutable(String)
    case invalidPlist(String)
    case missingInfoKey(String)
    case invalidInfoValue(key: String, expected: String, actual: String)
    case missingEntitlement(String)
    case forbiddenEntitlement(String)
    case invalidLaunchAgent(file: String, reason: String)
    case invalidConfig(String)

    public var errorDescription: String? {
        switch self {
        case .missingFile(let path):
            return "Missing required bundle file: \(path)"
        case .notExecutable(let path):
            return "Bundled executable is missing execute permission: \(path)"
        case .invalidPlist(let msg):
            return "Invalid property list: \(msg)"
        case .missingInfoKey(let key):
            return "Info.plist missing required key: \(key)"
        case .invalidInfoValue(let key, let expected, let actual):
            return "Info.plist key \(key) expected \(expected), got \(actual)"
        case .missingEntitlement(let key):
            return "Entitlements missing or disabled required key: \(key)"
        case .forbiddenEntitlement(let key):
            return "Entitlements must not enable insecure key: \(key)"
        case .invalidLaunchAgent(let file, let reason):
            return "Invalid bundled LaunchAgent \(file): \(reason)"
        case .invalidConfig(let msg):
            return "Invalid bundled config: \(msg)"
        }
    }
}

public struct AppBundleInfoReport: Equatable, Sendable {
    public let bundleIdentifier: String
    public let bundleName: String
    public let executableName: String
    public let shortVersion: String
    public let bundleVersion: String
    public let minimumSystemVersion: String
    public let isUIElement: Bool
    public let usageDescriptions: [String: String]
}

public struct AppBundleEntitlementsReport: Equatable, Sendable {
    public let appSandbox: Bool
    public let audioInput: Bool
    public let calendars: Bool
    public let addressBook: Bool
    public let appleEvents: Bool
}

public struct AppBundleReport: Equatable, Sendable {
    public let info: AppBundleInfoReport
    public let entitlements: AppBundleEntitlementsReport
    public let launchAgents: [String: LaunchdPlistReport]
    public let litertBackend: String
    public let litertMaxNumTokens: Int
    public let litertThinking: Bool
    public let modelsLockCount: Int
    public let runtimeLock: RuntimeLockConfig
}

/// Validates assembled `Ghost.app` bundles, `Info.plist`, entitlements, and bundled LaunchAgents.
public enum AppBundleValidator {
    public static let expectedBundleIdentifier = "com.ferdousbhai.ghost"
    public static let expectedExecutableName = "GhostApp"

    public static let requiredUsageDescriptionKeys: [String] = [
        "NSSpeechRecognitionUsageDescription",
        "NSMicrophoneUsageDescription",
        "NSCalendarsFullAccessUsageDescription",
        "NSCalendarsUsageDescription",
        "NSRemindersFullAccessUsageDescription",
        "NSRemindersUsageDescription",
        "NSContactsUsageDescription",
        "NSAppleEventsUsageDescription",
    ]

    public static let requiredLaunchAgentFiles: [String] = [
        "\(LaunchdPlists.ghostdLabel).plist",
        "\(LaunchdPlists.litertLMLabel).plist",
        "\(LaunchdPlists.ghostReviewLabel).plist",
    ]

    public static let forbiddenEntitlementKeys: [String] = [
        "com.apple.security.cs.allow-jit",
        "com.apple.security.cs.allow-unsigned-executable-memory",
        "com.apple.security.cs.disable-library-validation",
        "com.apple.security.cs.allow-dyld-environment-variables",
    ]

    public static func validateInfoPlist(data: Data) throws -> AppBundleInfoReport {
        let dict = try decodePlistDictionary(data: data)

        let bundleID = try requireNonEmptyString(key: "CFBundleIdentifier", in: dict)
        guard bundleID == expectedBundleIdentifier else {
            throw AppBundleValidationError.invalidInfoValue(
                key: "CFBundleIdentifier",
                expected: expectedBundleIdentifier,
                actual: bundleID
            )
        }

        let executable = try requireNonEmptyString(key: "CFBundleExecutable", in: dict)
        guard executable == expectedExecutableName else {
            throw AppBundleValidationError.invalidInfoValue(
                key: "CFBundleExecutable",
                expected: expectedExecutableName,
                actual: executable
            )
        }

        let packageType = try requireNonEmptyString(key: "CFBundlePackageType", in: dict)
        guard packageType == "APPL" else {
            throw AppBundleValidationError.invalidInfoValue(
                key: "CFBundlePackageType",
                expected: "APPL",
                actual: packageType
            )
        }

        let bundleName = try requireNonEmptyString(key: "CFBundleName", in: dict)
        let shortVersion = try requireNonEmptyString(key: "CFBundleShortVersionString", in: dict)
        guard isValidSemver(shortVersion) else {
            throw AppBundleValidationError.invalidInfoValue(
                key: "CFBundleShortVersionString",
                expected: "x.y.z",
                actual: shortVersion
            )
        }

        let bundleVersion = try requireNonEmptyString(key: "CFBundleVersion", in: dict)
        let minOS = try requireNonEmptyString(key: "LSMinimumSystemVersion", in: dict)

        guard let isUIElement = strictBool(forKey: "LSUIElement", in: dict) else {
            throw AppBundleValidationError.missingInfoKey("LSUIElement")
        }
        guard isUIElement else {
            throw AppBundleValidationError.invalidInfoValue(
                key: "LSUIElement",
                expected: "true",
                actual: "false"
            )
        }

        var usageDescriptions: [String: String] = [:]
        for key in requiredUsageDescriptionKeys {
            usageDescriptions[key] = try requireNonEmptyString(key: key, in: dict)
        }

        return AppBundleInfoReport(
            bundleIdentifier: bundleID,
            bundleName: bundleName,
            executableName: executable,
            shortVersion: shortVersion,
            bundleVersion: bundleVersion,
            minimumSystemVersion: minOS,
            isUIElement: isUIElement,
            usageDescriptions: usageDescriptions
        )
    }

    public static func validateEntitlements(data: Data) throws -> AppBundleEntitlementsReport {
        let dict = try decodePlistDictionary(data: data)

        for forbidden in forbiddenEntitlementKeys {
            if strictBool(forKey: forbidden, in: dict) == true {
                throw AppBundleValidationError.forbiddenEntitlement(forbidden)
            }
        }

        guard let appSandbox = strictBool(forKey: "com.apple.security.app-sandbox", in: dict) else {
            throw AppBundleValidationError.missingEntitlement("com.apple.security.app-sandbox")
        }
        guard !appSandbox else {
            throw AppBundleValidationError.forbiddenEntitlement("com.apple.security.app-sandbox")
        }

        let audioInput = try requireTrueEntitlement("com.apple.security.device.audio-input", in: dict)
        let calendars = try requireTrueEntitlement("com.apple.security.personal-information.calendars", in: dict)
        let addressBook = try requireTrueEntitlement("com.apple.security.personal-information.addressbook", in: dict)
        let appleEvents = try requireTrueEntitlement("com.apple.security.automation.apple-events", in: dict)

        return AppBundleEntitlementsReport(
            appSandbox: appSandbox,
            audioInput: audioInput,
            calendars: calendars,
            addressBook: addressBook,
            appleEvents: appleEvents
        )
    }

    public static func validateAppBundle(
        at bundleURL: URL,
        fileManager: FileManager = .default
    ) throws -> AppBundleReport {
        let requiredExecutables = [
            "Contents/MacOS/GhostApp",
            "Contents/Helpers/ghost-apple",
            "Contents/Helpers/ghostd",
            "Contents/Helpers/ghost",
        ]
        for rel in requiredExecutables {
            let fileURL = bundleURL.appendingPathComponent(rel)
            guard fileManager.fileExists(atPath: fileURL.path) else {
                throw AppBundleValidationError.missingFile(rel)
            }
            guard fileManager.isExecutableFile(atPath: fileURL.path) else {
                throw AppBundleValidationError.notExecutable(rel)
            }
        }

        let infoURL = bundleURL.appendingPathComponent("Contents/Info.plist")
        guard fileManager.fileExists(atPath: infoURL.path) else {
            throw AppBundleValidationError.missingFile("Contents/Info.plist")
        }
        let info = try validateInfoPlist(data: try Data(contentsOf: infoURL))

        let entitlementsURL = bundleURL.appendingPathComponent("Contents/Resources/GhostApp.entitlements")
        guard fileManager.fileExists(atPath: entitlementsURL.path) else {
            throw AppBundleValidationError.missingFile("Contents/Resources/GhostApp.entitlements")
        }
        let entitlements = try validateEntitlements(data: try Data(contentsOf: entitlementsURL))

        let skillURL = bundleURL.appendingPathComponent("Contents/Resources/skills/macos/SKILL.md")
        guard fileManager.fileExists(atPath: skillURL.path) else {
            throw AppBundleValidationError.missingFile("Contents/Resources/skills/macos/SKILL.md")
        }
        let skillText = try String(contentsOf: skillURL, encoding: .utf8)
        guard !skillText.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else {
            throw AppBundleValidationError.invalidConfig("Contents/Resources/skills/macos/SKILL.md is empty.")
        }

        let configURL = bundleURL.appendingPathComponent("Contents/Resources/litert-lm.config.json")
        guard fileManager.fileExists(atPath: configURL.path) else {
            throw AppBundleValidationError.missingFile("Contents/Resources/litert-lm.config.json")
        }
        let (backend, maxTokens, thinking) = try validateLiteRTConfig(data: try Data(contentsOf: configURL))

        let modelsLockURL = bundleURL.appendingPathComponent("Contents/Resources/models.lock")
        guard fileManager.fileExists(atPath: modelsLockURL.path) else {
            throw AppBundleValidationError.missingFile("Contents/Resources/models.lock")
        }
        let parsedModels: [ModelsLockEntry]
        do {
            parsedModels = try ModelsLockParser.parse(fileURL: modelsLockURL)
        } catch {
            throw AppBundleValidationError.invalidConfig("Contents/Resources/models.lock invalid: \(error.localizedDescription)")
        }

        let runtimeLockURL = bundleURL.appendingPathComponent("Contents/Resources/runtime.lock")
        guard fileManager.fileExists(atPath: runtimeLockURL.path) else {
            throw AppBundleValidationError.missingFile("Contents/Resources/runtime.lock")
        }
        let runtimeLock: RuntimeLockConfig
        do {
            runtimeLock = try RuntimeLockParser.parse(fileURL: runtimeLockURL)
        } catch {
            throw AppBundleValidationError.invalidConfig("Contents/Resources/runtime.lock invalid: \(error.localizedDescription)")
        }

        var agents: [String: LaunchdPlistReport] = [:]
        for fileName in requiredLaunchAgentFiles {
            let rel = "Contents/Library/LaunchAgents/\(fileName)"
            let plistURL = bundleURL.appendingPathComponent(rel)
            guard fileManager.fileExists(atPath: plistURL.path) else {
                throw AppBundleValidationError.missingFile(rel)
            }
            let report: LaunchdPlistReport
            do {
                report = try LaunchdPlists.validate(data: try Data(contentsOf: plistURL))
            } catch {
                throw AppBundleValidationError.invalidLaunchAgent(file: fileName, reason: error.localizedDescription)
            }
            if let bundleProgram = report.bundleProgram {
                let targetURL = bundleURL.appendingPathComponent(bundleProgram)
                guard fileManager.fileExists(atPath: targetURL.path) else {
                    throw AppBundleValidationError.invalidLaunchAgent(
                        file: fileName,
                        reason: "BundleProgram target missing: \(bundleProgram)"
                    )
                }
                guard fileManager.isExecutableFile(atPath: targetURL.path) else {
                    throw AppBundleValidationError.invalidLaunchAgent(
                        file: fileName,
                        reason: "BundleProgram target not executable: \(bundleProgram)"
                    )
                }
            }
            agents[fileName] = report
        }

        if let ghostd = agents["\(LaunchdPlists.ghostdLabel).plist"] {
            guard ghostd.bundleProgram == "Contents/Helpers/ghostd" else {
                throw AppBundleValidationError.invalidLaunchAgent(
                    file: "\(LaunchdPlists.ghostdLabel).plist",
                    reason: "Expected BundleProgram Contents/Helpers/ghostd, got \(ghostd.bundleProgram ?? "nil")"
                )
            }
            guard ghostd.keepAlive && ghostd.runAtLoad else {
                throw AppBundleValidationError.invalidLaunchAgent(
                    file: "\(LaunchdPlists.ghostdLabel).plist",
                    reason: "ghostd LaunchAgent must set KeepAlive=true and RunAtLoad=true."
                )
            }
        }

        if let review = agents["\(LaunchdPlists.ghostReviewLabel).plist"] {
            guard review.bundleProgram == "Contents/Helpers/ghost" else {
                throw AppBundleValidationError.invalidLaunchAgent(
                    file: "\(LaunchdPlists.ghostReviewLabel).plist",
                    reason: "Expected BundleProgram Contents/Helpers/ghost, got \(review.bundleProgram ?? "nil")"
                )
            }
        }

        return AppBundleReport(
            info: info,
            entitlements: entitlements,
            launchAgents: agents,
            litertBackend: backend,
            litertMaxNumTokens: maxTokens,
            litertThinking: thinking,
            modelsLockCount: parsedModels.count,
            runtimeLock: runtimeLock
        )
    }

    // MARK: - Helpers

    private static func decodePlistDictionary(data: Data) throws -> [String: Any] {
        let raw: Any
        do {
            raw = try PropertyListSerialization.propertyList(from: data, options: [], format: nil)
        } catch {
            throw AppBundleValidationError.invalidPlist(error.localizedDescription)
        }
        guard let dict = raw as? [String: Any] else {
            throw AppBundleValidationError.invalidPlist("Top-level plist object must be a dictionary.")
        }
        return dict
    }

    private static func requireNonEmptyString(key: String, in dict: [String: Any]) throws -> String {
        guard let raw = dict[key] as? String else {
            throw AppBundleValidationError.missingInfoKey(key)
        }
        let trimmed = raw.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else {
            throw AppBundleValidationError.missingInfoKey(key)
        }
        return trimmed
    }

    private static func strictBool(forKey key: String, in dict: [String: Any]) -> Bool? {
        guard let num = dict[key] as? NSNumber,
              CFGetTypeID(num) == CFBooleanGetTypeID()
        else {
            return nil
        }
        return num.boolValue
    }

    private static func requireTrueEntitlement(_ key: String, in dict: [String: Any]) throws -> Bool {
        guard strictBool(forKey: key, in: dict) == true else {
            throw AppBundleValidationError.missingEntitlement(key)
        }
        return true
    }

    private static func validateLiteRTConfig(data: Data) throws -> (String, Int, Bool) {
        let parsed: Any
        do {
            parsed = try JSONSerialization.jsonObject(with: data, options: [])
        } catch {
            throw AppBundleValidationError.invalidConfig("litert-lm.config.json is invalid JSON: \(error.localizedDescription)")
        }
        guard let root = parsed as? [String: Any],
              let defaults = root["default"] as? [String: Any],
              let backend = defaults["backend"] as? String,
              ["npu", "gpu", "cpu"].contains(backend.lowercased()),
              let maxTokensNum = defaults["max_num_tokens"] as? NSNumber,
              CFGetTypeID(maxTokensNum) != CFBooleanGetTypeID(),
              maxTokensNum.intValue > 0
        else {
            throw AppBundleValidationError.invalidConfig("litert-lm.config.json must define default.backend and positive default.max_num_tokens.")
        }
        guard strictBool(forKey: "thinking", in: defaults) == true else {
            throw AppBundleValidationError.invalidConfig("litert-lm.config.json must set default.thinking = true (disabling thinking causes safety regressions on Gemma 4 E2B).")
        }
        return (backend.lowercased(), maxTokensNum.intValue, true)
    }

    private static func isValidSemver(_ raw: String) -> Bool {
        let parts = raw.split(separator: ".", omittingEmptySubsequences: false)
        guard parts.count == 3 else { return false }
        for part in parts {
            guard !part.isEmpty, part.allSatisfy({ $0 >= "0" && $0 <= "9" }) else {
                return false
            }
            if part.count > 1 && part.hasPrefix("0") {
                return false
            }
        }
        return raw != "0.0.0"
    }
}
