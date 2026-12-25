import Foundation

/// Scans installed macOS application bundles for display names to feed contextual vocabulary hints
/// into `SpeechAnalyzer` (`AnalysisContext.contextualStrings`) and `SFSpeechAudioBufferRecognitionRequest`.
public enum SpeechVocabularyScanner {
    /// Apple recommends keeping total `AnalysisContext.contextualStrings` entries <= 100.
    public static let maxRecommendedHints = 100

    /// Built-in Ghost / Apple productivity terms biased ahead of scanned app names.
    public static let defaultDomainHints: [String] = [
        "Ghost",
        "For you",
        "iMessage",
        "Messages",
        "Calendar",
        "Reminders",
        "Notes",
        "Mail",
        "Shortcuts",
        "Spotlight",
        "AirDrop",
        "Tailscale",
    ]

    public static func defaultApplicationDirectories(
        homeDirectory: URL = FileManager.default.homeDirectoryForCurrentUser
    ) -> [URL] {
        [
            URL(fileURLWithPath: "/Applications", isDirectory: true),
            URL(fileURLWithPath: "/System/Applications", isDirectory: true),
            homeDirectory.appendingPathComponent("Applications", isDirectory: true),
        ]
    }

    /// Scans `directories` (including one subfolder level, e.g. `Utilities/`) for `.app` bundles,
    /// strips the `.app` suffix, deduplicates case-insensitively, and caps at `maxHints`.
    public static func scanApplicationNames(
        in directories: [URL] = defaultApplicationDirectories(),
        baseHints: [String] = defaultDomainHints,
        maxHints: Int = maxRecommendedHints,
        fileManager: FileManager = .default
    ) -> [String] {
        guard maxHints > 0 else { return [] }

        var seenLower: Set<String> = []
        var ordered: [String] = []

        func appendIfUnique(_ raw: String) {
            let trimmed = raw.trimmingCharacters(in: .whitespacesAndNewlines)
            guard !trimmed.isEmpty, !trimmed.hasPrefix(".") else { return }
            let key = trimmed.lowercased()
            if seenLower.insert(key).inserted {
                ordered.append(trimmed)
            }
        }

        for hint in baseHints {
            appendIfUnique(hint)
        }

        var discoveredApps: [String] = []
        for dir in directories {
            collectAppNames(in: dir, depth: 0, maxDepth: 1, fileManager: fileManager, into: &discoveredApps)
        }

        for appName in discoveredApps.sorted(by: { $0.localizedCaseInsensitiveCompare($1) == .orderedAscending }) {
            appendIfUnique(appName)
        }

        if ordered.count > maxHints {
            return Array(ordered.prefix(maxHints))
        }
        return ordered
    }

    private static func collectAppNames(
        in directory: URL,
        depth: Int,
        maxDepth: Int,
        fileManager: FileManager,
        into out: inout [String]
    ) {
        guard let items = try? fileManager.contentsOfDirectory(
            at: directory,
            includingPropertiesForKeys: [.isDirectoryKey],
            options: [.skipsHiddenFiles]
        ) else {
            return
        }

        for url in items {
            let fileName = url.lastPathComponent
            if fileName.lowercased().hasSuffix(".app") {
                let display = String(fileName.dropLast(4)).trimmingCharacters(in: .whitespacesAndNewlines)
                if !display.isEmpty {
                    out.append(display)
                }
                continue
            }
            if depth < maxDepth {
                let isDir = (try? url.resourceValues(forKeys: [.isDirectoryKey]).isDirectory) ?? false
                if isDir {
                    collectAppNames(
                        in: url,
                        depth: depth + 1,
                        maxDepth: maxDepth,
                        fileManager: fileManager,
                        into: &out
                    )
                }
            }
        }
    }
}

/// Thread-safe cached wrapper around `SpeechVocabularyScanner` so consecutive dictation starts
/// reuse deduplicated app-name hints without rescanning `/Applications` on every press.
public final class SpeechVocabularyCache: @unchecked Sendable {
    private let lock = NSLock()
    private let directories: [URL]
    private let baseHints: [String]
    private let maxHints: Int
    private let ttlSeconds: TimeInterval
    private var cachedHints: [String]?
    private var cachedAt: Date?

    public init(
        directories: [URL] = SpeechVocabularyScanner.defaultApplicationDirectories(),
        baseHints: [String] = SpeechVocabularyScanner.defaultDomainHints,
        maxHints: Int = SpeechVocabularyScanner.maxRecommendedHints,
        ttlSeconds: TimeInterval = 300
    ) {
        self.directories = directories
        self.baseHints = baseHints
        self.maxHints = maxHints
        self.ttlSeconds = ttlSeconds
    }

    public func hints(now: Date = Date(), fileManager: FileManager = .default) -> [String] {
        lock.lock()
        if let cachedHints, let cachedAt, now.timeIntervalSince(cachedAt) < ttlSeconds {
            lock.unlock()
            return cachedHints
        }
        lock.unlock()

        let scanned = SpeechVocabularyScanner.scanApplicationNames(
            in: directories,
            baseHints: baseHints,
            maxHints: maxHints,
            fileManager: fileManager
        )

        lock.lock()
        cachedHints = scanned
        cachedAt = now
        lock.unlock()
        return scanned
    }

    public func invalidate() {
        lock.lock()
        cachedHints = nil
        cachedAt = nil
        lock.unlock()
    }
}

/// Enforces fresh per-phrase dictation sessions so Apple's `SpeechAnalyzer` / `SpeechTranscriber`
/// are never reused across utterances and stale callbacks from prior phrases are discarded.
public struct DictationPhraseLifecycle: Equatable, Sendable {
    public private(set) var phraseGeneration: UInt64 = 0
    public private(set) var activePhraseID: UUID?

    public init() {}

    public mutating func beginPhrase() -> (generation: UInt64, phraseID: UUID) {
        phraseGeneration &+= 1
        let id = UUID()
        activePhraseID = id
        return (phraseGeneration, id)
    }

    public mutating func endPhrase() {
        activePhraseID = nil
    }

    public func isCurrent(_ phraseID: UUID) -> Bool {
        activePhraseID == phraseID
    }
}
