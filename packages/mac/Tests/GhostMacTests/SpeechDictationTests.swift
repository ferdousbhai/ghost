import Foundation
import GhostCore
import XCTest

final class SpeechDictationTests: XCTestCase {
    private var tempDir: URL!

    private var macRootURL: URL {
        URL(fileURLWithPath: #filePath)
            .deletingLastPathComponent() // GhostMacTests
            .deletingLastPathComponent() // Tests
            .deletingLastPathComponent() // packages/mac
    }

    override func setUpWithError() throws {
        tempDir = FileManager.default.temporaryDirectory
            .appendingPathComponent("ghost-speech-tests-\(UUID().uuidString)", isDirectory: true)
        try FileManager.default.createDirectory(at: tempDir, withIntermediateDirectories: true)
    }

    override func tearDownWithError() throws {
        if let tempDir {
            try? FileManager.default.removeItem(at: tempDir)
        }
    }

    func testVocabularyScannerDeduplicatesNestedAppsAndEnforcesCap() throws {
        let appsDir = tempDir.appendingPathComponent("Applications", isDirectory: true)
        let sysAppsDir = tempDir.appendingPathComponent("SystemApplications", isDirectory: true)
        let utilitiesDir = sysAppsDir.appendingPathComponent("Utilities", isDirectory: true)
        for dir in [
            appsDir.appendingPathComponent("Ghost.app"),
            appsDir.appendingPathComponent("Ghostty.app"),
            appsDir.appendingPathComponent("Linear.app"),
            appsDir.appendingPathComponent(".Hidden.app"),
            sysAppsDir.appendingPathComponent("Mail.app"),
            sysAppsDir.appendingPathComponent("Calendar.app"),
            sysAppsDir.appendingPathComponent("safari.app"),
            utilitiesDir.appendingPathComponent("Terminal.app"),
        ] {
            try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        }
        // Non-app file must be ignored.
        try Data("readme".utf8).write(to: appsDir.appendingPathComponent("README.txt"))

        let hints = SpeechVocabularyScanner.scanApplicationNames(
            in: [appsDir, sysAppsDir],
            baseHints: ["Ghost", "Mail"],
            maxHints: 100
        )

        XCTAssertTrue(hints.contains("Ghost"))
        XCTAssertTrue(hints.contains("Mail"))
        XCTAssertTrue(hints.contains("Ghostty"))
        XCTAssertTrue(hints.contains("Linear"))
        XCTAssertTrue(hints.contains("Calendar"))
        XCTAssertTrue(hints.contains("safari"))
        XCTAssertTrue(hints.contains("Terminal"))
        XCTAssertFalse(hints.contains(".Hidden"))
        XCTAssertFalse(hints.contains("README.txt"))

        // Case-insensitive uniqueness (Ghost & Mail from baseHints are not duplicated).
        let lowered = hints.map { $0.lowercased() }
        XCTAssertEqual(Set(lowered).count, lowered.count)

        // Cap enforcement (Apple recommends <= 100 entries).
        let capped = SpeechVocabularyScanner.scanApplicationNames(
            in: [appsDir, sysAppsDir],
            baseHints: ["Ghost", "Mail"],
            maxHints: 3
        )
        XCTAssertEqual(capped.count, 3)
        XCTAssertEqual(capped[0], "Ghost")
        XCTAssertEqual(capped[1], "Mail")
    }

    func testVocabularyCacheAndFreshPhraseLifecycleReset() throws {
        let appsDir = tempDir.appendingPathComponent("Apps", isDirectory: true)
        try FileManager.default.createDirectory(at: appsDir.appendingPathComponent("Xcode.app"), withIntermediateDirectories: true)

        let cache = SpeechVocabularyCache(
            directories: [appsDir],
            baseHints: ["Ghost"],
            maxHints: 50,
            ttlSeconds: 60
        )

        let t0 = Date(timeIntervalSince1970: 1_760_000_000)
        let first = cache.hints(now: t0)
        XCTAssertEqual(first, ["Ghost", "Xcode"])

        // Add another app while cache is warm -> still returns cached list until invalidated or expired.
        try FileManager.default.createDirectory(at: appsDir.appendingPathComponent("Zed.app"), withIntermediateDirectories: true)
        XCTAssertEqual(cache.hints(now: t0.addingTimeInterval(10)), ["Ghost", "Xcode"])

        cache.invalidate()
        XCTAssertEqual(cache.hints(now: t0.addingTimeInterval(11)), ["Ghost", "Xcode", "Zed"])

        // Fresh phrase lifecycle always increments generation and invalidates prior phrase callbacks.
        var lifecycle = DictationPhraseLifecycle()
        XCTAssertEqual(lifecycle.phraseGeneration, 0)
        XCTAssertNil(lifecycle.activePhraseID)

        let phrase1 = lifecycle.beginPhrase()
        XCTAssertEqual(phrase1.generation, 1)
        XCTAssertTrue(lifecycle.isCurrent(phrase1.phraseID))

        let phrase2 = lifecycle.beginPhrase()
        XCTAssertEqual(phrase2.generation, 2)
        XCTAssertNotEqual(phrase1.phraseID, phrase2.phraseID)
        XCTAssertFalse(lifecycle.isCurrent(phrase1.phraseID))
        XCTAssertTrue(lifecycle.isCurrent(phrase2.phraseID))

        lifecycle.endPhrase()
        XCTAssertFalse(lifecycle.isCurrent(phrase2.phraseID))
        XCTAssertNil(lifecycle.activePhraseID)
    }

    func testSpeechDictationControllerUsesFreshAnalyzerAndContextualHints() throws {
        let sourceURL = macRootURL.appendingPathComponent("Sources/GhostApp/SpeechDictation.swift")
        let source = try String(contentsOf: sourceURL, encoding: .utf8)

        // Fresh SpeechAnalyzer + SpeechTranscriber instantiated per phrase with AnalysisContext hints.
        XCTAssertTrue(source.contains("tearDownCurrentPhrase()"))
        XCTAssertTrue(source.contains("lifecycle.beginPhrase()"))
        XCTAssertTrue(source.contains("let transcriber = SpeechTranscriber("))
        XCTAssertTrue(source.contains("let analyzer = SpeechAnalyzer(modules: [transcriber])"))
        XCTAssertTrue(source.contains("let context = AnalysisContext()"))
        XCTAssertTrue(source.contains("context.contextualStrings[.general] = vocabularyHints"))
        XCTAssertTrue(source.contains("try? await analyzer.setContext(context)"))

        // Legacy macOS 15 fallback also applies contextualStrings vocabulary hints.
        XCTAssertTrue(source.contains("request.contextualStrings = vocabularyHints"))
    }
}
