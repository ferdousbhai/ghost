import Contacts
import Darwin
import EventKit
import Foundation
import GhostCore

enum AppleDoctor {
    struct TCCStatus: Codable {
        let fullDiskAccess: String
        let mailDatabaseReadable: Bool
        let notesDatabaseReadable: Bool
        let messagesDatabaseReadable: Bool
        let whatsappDatabaseReadable: Bool
        let signalDatabaseReadable: Bool
        let calendar: String
        let reminders: String
        let contacts: String

        enum CodingKeys: String, CodingKey {
            case calendar, reminders, contacts
            case fullDiskAccess = "full_disk_access"
            case mailDatabaseReadable = "mail_database_readable"
            case notesDatabaseReadable = "notes_database_readable"
            case messagesDatabaseReadable = "messages_database_readable"
            case whatsappDatabaseReadable = "whatsapp_database_readable"
            case signalDatabaseReadable = "signal_database_readable"
        }
    }

    struct ToolStatus: Codable {
        let name: String
        let found: Bool
        let path: String?
    }

    struct ModelsDoctorSummary: Codable {
        let lockPath: String?
        let pinnedCount: Int
        let installedCount: Int
        let models: [LocalModelStatus]

        enum CodingKeys: String, CodingKey {
            case models
            case lockPath = "lock_path"
            case pinnedCount = "pinned_count"
            case installedCount = "installed_count"
        }
    }

    struct DoctorReport: Codable {
        let macOSVersion: String
        let tcc: TCCStatus
        let tools: [ToolStatus]
        let runtime: LiteRTRuntimeProbe
        let models: ModelsDoctorSummary

        enum CodingKeys: String, CodingKey {
            case tcc, tools, runtime, models
            case macOSVersion = "macos_version"
        }
    }

    static func runAuth(subargs: [String], parsed: ICloudParsedArgs) throws {
        try parsed.validateAllowed(command: "auth status", helpCommand: "icloud auth --help")
        guard subargs.first == "status" else {
            throw ICloudCLIError.usage(
                message: "On macOS, icloud uses local Apple apps and macOS TCC permissions (no iCloud web sign-in required).",
                hint: "Try: icloud auth status  or  icloud doctor"
            )
        }
        let tcc = probeTCC()
        let anyReady = tcc.mailDatabaseReadable
            || tcc.notesDatabaseReadable
            || tcc.messagesDatabaseReadable
            || tcc.calendar == "full_access"
            || tcc.reminders == "full_access"
            || tcc.contacts == "authorized"

        let status = ICloudAuthStatus(
            signedIn: anyReady,
            mode: "macos_local",
            fullDiskAccess: tcc.fullDiskAccess,
            mailDatabaseReadable: tcc.mailDatabaseReadable,
            notesDatabaseReadable: tcc.notesDatabaseReadable,
            messagesDatabaseReadable: tcc.messagesDatabaseReadable,
            whatsappDatabaseReadable: tcc.whatsappDatabaseReadable,
            signalDatabaseReadable: tcc.signalDatabaseReadable,
            calendar: tcc.calendar,
            reminders: tcc.reminders,
            contacts: tcc.contacts
        )

        let summary = anyReady
            ? "macOS local Apple access ready (FDA=\(tcc.fullDiskAccess), Calendar=\(tcc.calendar), Reminders=\(tcc.reminders), Contacts=\(tcc.contacts))"
            : "No macOS Apple permissions granted yet (grant TCC/FDA to Ghost.app/Contents/Helpers/icloud)"
        try CLIOutput.emit(data: status, summary: summary, parsed: parsed) {
            """
            mode: macos_local
            ready: \(anyReady)
            full_disk_access: \(tcc.fullDiskAccess) (Mail=\(tcc.mailDatabaseReadable), Notes=\(tcc.notesDatabaseReadable), Messages=\(tcc.messagesDatabaseReadable), WhatsApp=\(tcc.whatsappDatabaseReadable), Signal=\(tcc.signalDatabaseReadable))
            calendar: \(tcc.calendar)
            reminders: \(tcc.reminders)
            contacts: \(tcc.contacts)
            """
        }
        if !anyReady {
            exit(1)
        }
    }

    static func run(parsed: ICloudParsedArgs) throws {
        try parsed.validateAllowed(command: "doctor", helpCommand: "icloud doctor --help")
        let home = FileManager.default.homeDirectoryForCurrentUser
        let tcc = probeTCC(home: home)

        let tools = AppleDoctorCatalog.checkedTools.map { name -> ToolStatus in
            let resolved = findExecutable(named: name)
            return ToolStatus(name: name, found: resolved != nil, path: resolved)
        }

        let userRuntimeLock = home.appendingPathComponent(".config/ghost/runtime.lock")
        let runtimeLockURL = FileManager.default.fileExists(atPath: userRuntimeLock.path)
            ? userRuntimeLock
            : LiteRTRuntimeResolver.defaultResourceFile(named: "runtime.lock")
        let runtimeConfig = runtimeLockURL.flatMap { try? RuntimeLockParser.parse(fileURL: $0) }
        let runtimeProbe = LiteRTDynamicHandle.probe(lockConfig: runtimeConfig)

        let userModelsLock = home.appendingPathComponent(".config/ghost/models.lock")
        let modelsLockURL = FileManager.default.fileExists(atPath: userModelsLock.path)
            ? userModelsLock
            : LiteRTRuntimeResolver.defaultResourceFile(named: "models.lock")
        let modelManager = ModelDownloadManager(modelsDirectory: ModelDownloadManager.defaultModelsDirectory(homeDirectory: home))
        let parsedModels = modelsLockURL.flatMap { try? ModelsLockParser.parse(fileURL: $0) } ?? []
        let modelStatuses = modelManager.statuses(for: parsedModels)
        let modelsSummary = ModelsDoctorSummary(
            lockPath: modelsLockURL?.path,
            pinnedCount: parsedModels.count,
            installedCount: modelStatuses.filter(\.installed).count,
            models: modelStatuses
        )

        let version = ProcessInfo.processInfo.operatingSystemVersion
        let versionString = "\(version.majorVersion).\(version.minorVersion).\(version.patchVersion)"

        let report = DoctorReport(
            macOSVersion: versionString,
            tcc: tcc,
            tools: tools,
            runtime: runtimeProbe,
            models: modelsSummary
        )

        let summary = "macOS \(versionString): FDA=\(tcc.fullDiskAccess), Calendar=\(tcc.calendar), Reminders=\(tcc.reminders), Contacts=\(tcc.contacts)"
        try CLIOutput.emit(data: report, summary: summary, parsed: parsed) {
            var lines = [
                "macOS: \(report.macOSVersion)",
                "TCC Permissions (Ghost.app/Contents/Helpers/icloud):",
                "  Full Disk Access: \(report.tcc.fullDiskAccess) (Mail=\(report.tcc.mailDatabaseReadable), Notes=\(report.tcc.notesDatabaseReadable), Messages=\(report.tcc.messagesDatabaseReadable), WhatsApp=\(report.tcc.whatsappDatabaseReadable), Signal=\(report.tcc.signalDatabaseReadable))",
                "  Calendar:  \(report.tcc.calendar)",
                "  Reminders: \(report.tcc.reminders)",
                "  Contacts:  \(report.tcc.contacts)",
                "On-Device Runtime:",
                "  LiteRT-LM mode: \(report.runtime.mode) (CoreAI=\(report.runtime.coreAIDispatchAvailable), fallback=\(report.runtime.fallbackBaseURL))",
            ]
            if let litertPin = report.runtime.litertNightlyVersion, let corePin = report.runtime.coreAINightlyVersion {
                lines.append("  Pins: litert-lm=\(litertPin), apple-coreai=\(corePin)")
            }
            lines.append("Models (models.lock):")
            lines.append("  Pinned: \(report.models.pinnedCount), Installed: \(report.models.installedCount)")
            lines.append("CLI Tools:")
            for tool in report.tools {
                lines.append("  \(tool.name): \(tool.path ?? "missing")")
            }
            return lines.joined(separator: "\n")
        }
    }

    private static func probeTCC(home: URL = FileManager.default.homeDirectoryForCurrentUser) -> TCCStatus {
        let mailReadable: Bool = {
            if let store = try? AppleMailStore.discoverDefault(homeDirectory: home) {
                return canOpenReadOnly(store.databaseURL.path)
            }
            return false
        }()
        let notesReadable = canOpenReadOnly(AppleNotesStore.defaultDatabaseURL(homeDirectory: home).path)
        let messagesReadable = canOpenReadOnly(AppleMessagesStore.defaultDatabaseURL(homeDirectory: home).path)
        let fdaState = (mailReadable || notesReadable || messagesReadable) ? "granted" : "missing_or_no_data"

        let calStatus = describeEventKitStatus(EKEventStore.authorizationStatus(for: .event))
        let remStatus = describeEventKitStatus(EKEventStore.authorizationStatus(for: .reminder))
        let contactsStatus = describeContactsStatus(CNContactStore.authorizationStatus(for: .contacts))

        return TCCStatus(
            fullDiskAccess: fdaState,
            mailDatabaseReadable: mailReadable,
            notesDatabaseReadable: notesReadable,
            messagesDatabaseReadable: messagesReadable,
            // Whether the files are there and open; the Keychain is not asked for Signal's key here.
            whatsappDatabaseReadable: canOpenReadOnly(MacChatApp.whatsapp.databaseURL(homeDirectory: home).path),
            signalDatabaseReadable: canOpenReadOnly(MacChatApp.signal.databaseURL(homeDirectory: home).path),
            calendar: calStatus,
            reminders: remStatus,
            contacts: contactsStatus
        )
    }

    private static func canOpenReadOnly(_ path: String) -> Bool {
        let fd = Darwin.open(path, O_RDONLY | O_NONBLOCK)
        if fd >= 0 {
            Darwin.close(fd)
            return true
        }
        return false
    }

    private static func describeEventKitStatus(_ status: EKAuthorizationStatus) -> String {
        switch status {
        case .fullAccess: return "full_access"
        case .writeOnly: return "write_only"
        case .notDetermined: return "not_determined"
        case .denied: return "denied"
        case .restricted: return "restricted"
        @unknown default: return "unknown"
        }
    }

    private static func describeContactsStatus(_ status: CNAuthorizationStatus) -> String {
        switch status {
        case .authorized: return "authorized"
        case .notDetermined: return "not_determined"
        case .denied: return "denied"
        case .restricted: return "restricted"
        @unknown default: return "unknown"
        }
    }

    private static func findExecutable(named name: String) -> String? {
        let envPath = ProcessInfo.processInfo.environment["PATH"] ?? ""
        var dirs = envPath.split(separator: ":").map(String.init)
        for standard in ["/opt/homebrew/bin", "/usr/local/bin", "/usr/bin", "/bin"] where !dirs.contains(standard) {
            dirs.append(standard)
        }
        let fm = FileManager.default
        for dir in dirs where !dir.isEmpty {
            let candidate = URL(fileURLWithPath: dir).appendingPathComponent(name).path
            if fm.isExecutableFile(atPath: candidate) {
                return candidate
            }
        }
        return nil
    }
}
