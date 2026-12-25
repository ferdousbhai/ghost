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
        let calendar: String
        let reminders: String
        let contacts: String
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
    }

    struct DoctorReport: Codable {
        let macOSVersion: String
        let tcc: TCCStatus
        let tools: [ToolStatus]
        let runtime: LiteRTRuntimeProbe
        let models: ModelsDoctorSummary
    }

    static func run(parsed: ParsedArgs) throws {
        let home = FileManager.default.homeDirectoryForCurrentUser

        let mailReadable: Bool = {
            if let store = try? AppleMailStore.discoverDefault() {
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
            tcc: TCCStatus(
                fullDiskAccess: fdaState,
                mailDatabaseReadable: mailReadable,
                notesDatabaseReadable: notesReadable,
                messagesDatabaseReadable: messagesReadable,
                calendar: calStatus,
                reminders: remStatus,
                contacts: contactsStatus
            ),
            tools: tools,
            runtime: runtimeProbe,
            models: modelsSummary
        )

        if parsed.isJSON {
            try CLIOutput.printJSON(report)
        } else {
            print("macOS: \(report.macOSVersion)")
            print("TCC Permissions:")
            print("  Full Disk Access: \(report.tcc.fullDiskAccess) (Mail=\(report.tcc.mailDatabaseReadable), Notes=\(report.tcc.notesDatabaseReadable), Messages=\(report.tcc.messagesDatabaseReadable))")
            print("  Calendar:  \(report.tcc.calendar)")
            print("  Reminders: \(report.tcc.reminders)")
            print("  Contacts:  \(report.tcc.contacts)")
            print("On-Device Runtime:")
            print("  LiteRT-LM mode: \(report.runtime.mode) (CoreAI=\(report.runtime.coreAIDispatchAvailable), fallback=\(report.runtime.fallbackBaseURL))")
            if let litertPin = report.runtime.litertNightlyVersion, let corePin = report.runtime.coreAINightlyVersion {
                print("  Pins: litert-lm=\(litertPin), apple-coreai=\(corePin)")
            }
            print("Models (models.lock):")
            print("  Pinned: \(report.models.pinnedCount), Installed: \(report.models.installedCount)")
            print("CLI Tools:")
            for tool in report.tools {
                let state = tool.path ?? "missing"
                print("  \(tool.name): \(state)")
            }
        }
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
