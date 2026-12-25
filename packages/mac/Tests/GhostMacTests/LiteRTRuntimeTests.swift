import CryptoKit
import Foundation
import GhostCore
import XCTest

final class LiteRTRuntimeTests: XCTestCase {
    private var tempDir: URL!

    private var macRootURL: URL {
        URL(fileURLWithPath: #filePath)
            .deletingLastPathComponent() // GhostMacTests
            .deletingLastPathComponent() // Tests
            .deletingLastPathComponent() // packages/mac
    }

    override func setUpWithError() throws {
        tempDir = FileManager.default.temporaryDirectory
            .appendingPathComponent("ghost-litert-runtime-tests-\(UUID().uuidString)", isDirectory: true)
        try FileManager.default.createDirectory(at: tempDir, withIntermediateDirectories: true)
    }

    override func tearDownWithError() throws {
        if let tempDir {
            try? FileManager.default.removeItem(at: tempDir)
        }
    }

    func testCheckedInRuntimeLockPinsNightlyVersions() throws {
        let lockURL = macRootURL.appendingPathComponent("Resources/runtime.lock")
        XCTAssertTrue(FileManager.default.fileExists(atPath: lockURL.path))

        let config = try RuntimeLockParser.parse(fileURL: lockURL)
        XCTAssertEqual(config.litertLMNightlyVersion, "0.21.0.dev20261217")
        XCTAssertEqual(config.appleCoreAINightlyVersion, "2.6.0.dev20261218")
        XCTAssertNil(config.litertLMDylibSHA256)
        XCTAssertNil(config.appleCoreAIDispatchSHA256)

        // Reject malformed SHA-256 pin.
        let badPin = """
        LITERT_LM_NIGHTLY_VERSION=0.21.0.dev20261217
        APPLE_COREAI_NIGHTLY_VERSION=2.6.0.dev20261218
        LITERT_LM_DYLIB_SHA256=not-a-valid-sha
        """
        XCTAssertThrowsError(try RuntimeLockParser.parse(text: badPin))

        // Reject missing version key.
        XCTAssertThrowsError(try RuntimeLockParser.parse(text: "LITERT_LM_NIGHTLY_VERSION=0.21.0.dev20261217\n"))
    }

    func testPersistentLiteRTCacheDirectoryLifecycle() throws {
        let modelURL = tempDir.appendingPathComponent("models/ghost-agent-e2b.litertlm")
        try FileManager.default.createDirectory(at: modelURL.deletingLastPathComponent(), withIntermediateDirectories: true)

        let cacheURL = LiteRTCacheDirectory.cacheURL(forModel: modelURL)
        XCTAssertEqual(cacheURL.lastPathComponent, "litert-cache")
        XCTAssertEqual(cacheURL.deletingLastPathComponent().path, modelURL.deletingLastPathComponent().path)
        XCTAssertFalse(LiteRTCacheDirectory.isCacheWarm(at: cacheURL))

        try LiteRTCacheDirectory.ensureCacheDirectory(forModel: modelURL)
        XCTAssertFalse(LiteRTCacheDirectory.isCacheWarm(at: cacheURL))

        // Persisted Core AI compiled blob marks cache warm across restarts.
        try Data("coreai-jit-artifact".utf8).write(to: cacheURL.appendingPathComponent("compiled.bin"))
        XCTAssertTrue(LiteRTCacheDirectory.isCacheWarm(at: cacheURL))
    }

    func testRuntimeResolverPrecedenceAndHTTPFallback() throws {
        let envDir = tempDir.appendingPathComponent("env-rt", isDirectory: true)
        let fwDir = tempDir.appendingPathComponent("Frameworks", isDirectory: true)
        let homeDir = tempDir.appendingPathComponent("home", isDirectory: true)
        let userRtDir = homeDir.appendingPathComponent(".local/share/ghost/runtime", isDirectory: true)
        for dir in [envDir, fwDir, userRtDir] {
            try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        }

        // No dylibs staged -> cleanly resolves nil and probes as http_fallback.
        let emptyPaths = LiteRTRuntimeResolver.resolve(
            environment: [:],
            bundleFrameworksURL: fwDir,
            homeDirectory: homeDir
        )
        XCTAssertNil(emptyPaths.libLiteRTLM)
        XCTAssertNil(emptyPaths.appleCoreAIDispatch)

        let lock = RuntimeLockConfig(
            litertLMNightlyVersion: "0.21.0.dev20261217",
            appleCoreAINightlyVersion: "2.6.0.dev20261218"
        )
        let fallbackProbe = LiteRTDynamicHandle.probe(paths: emptyPaths, lockConfig: lock, environment: [:])
        XCTAssertEqual(fallbackProbe.mode, "http_fallback")
        XCTAssertEqual(fallbackProbe.fallbackBaseURL, "http://127.0.0.1:9379")
        XCTAssertEqual(fallbackProbe.litertNightlyVersion, "0.21.0.dev20261217")
        XCTAssertEqual(fallbackProbe.coreAINightlyVersion, "2.6.0.dev20261218")

        // Precedence: user runtime -> Frameworks -> env override.
        let userLib = userRtDir.appendingPathComponent(LiteRTRuntimeResolver.libFileName)
        let fwLib = fwDir.appendingPathComponent(LiteRTRuntimeResolver.libFileName)
        let envLib = envDir.appendingPathComponent(LiteRTRuntimeResolver.libFileName)
        let envDispatch = envDir.appendingPathComponent(LiteRTRuntimeResolver.coreAIDispatchFileName)
        for file in [userLib, fwLib, envLib, envDispatch] {
            try Data("stub".utf8).write(to: file)
        }

        let fromFw = LiteRTRuntimeResolver.resolve(
            environment: [:],
            bundleFrameworksURL: fwDir,
            homeDirectory: homeDir
        )
        XCTAssertEqual(fromFw.libLiteRTLM?.path, fwLib.path)

        let fromEnv = LiteRTRuntimeResolver.resolve(
            environment: [
                "GHOST_LITERT_LIB": envLib.path,
                "GHOST_LITERT_DISPATCH_DIR": envDir.path,
            ],
            bundleFrameworksURL: fwDir,
            homeDirectory: homeDir
        )
        XCTAssertEqual(fromEnv.libLiteRTLM?.path, envLib.path)
        XCTAssertEqual(fromEnv.appleCoreAIDispatch?.path, envDispatch.path)

        // SHA-256 mismatch refuses dlopen cleanly.
        let mismatchedLock = RuntimeLockConfig(
            litertLMNightlyVersion: "0.21.0.dev20261217",
            appleCoreAINightlyVersion: "2.6.0.dev20261218",
            litertLMDylibSHA256: String(repeating: "0", count: 64)
        )
        let probeBadSHA = LiteRTDynamicHandle.probe(paths: fromEnv, lockConfig: mismatchedLock, environment: [:])
        XCTAssertEqual(probeBadSHA.mode, "http_fallback")
        XCTAssertFalse(probeBadSHA.sha256Verified)
        XCTAssertThrowsError(try LiteRTDynamicHandle.open(paths: fromEnv, lockConfig: mismatchedLock)) { error in
            guard case LiteRTRuntimeError.checksumMismatch = error else {
                return XCTFail("Expected checksumMismatch, got \(error)")
            }
        }
    }

    func testDynamicLoaderDlopenDlsymAndPersistentCacheDir() throws {
        let clangPath = "/usr/bin/clang"
        guard FileManager.default.isExecutableFile(atPath: clangPath) else {
            throw XCTSkip("clang unavailable on test host")
        }

        let stubLibC = tempDir.appendingPathComponent("stub_litert.c")
        let stubDispatchC = tempDir.appendingPathComponent("stub_dispatch.c")
        let libDylib = tempDir.appendingPathComponent(LiteRTRuntimeResolver.libFileName)
        let dispatchDylib = tempDir.appendingPathComponent(LiteRTRuntimeResolver.coreAIDispatchFileName)

        let libSource = """
        #include <stdio.h>
        #include <stdlib.h>
        #include <string.h>

        typedef struct {
            char cache_dir[1024];
            int max_tokens;
        } FakeSettings;

        int litert_lm_engine_settings_create(const char* model, const char* backend, const char* v, const char* a, void** out) {
            (void)model; (void)backend; (void)v; (void)a;
            FakeSettings* s = (FakeSettings*)calloc(1, sizeof(FakeSettings));
            if (!s) return -1;
            *out = s;
            return 0;
        }
        void litert_lm_engine_settings_set_cache_dir(void* settings, const char* dir) {
            FakeSettings* s = (FakeSettings*)settings;
            if (s && dir) {
                strncpy(s->cache_dir, dir, sizeof(s->cache_dir) - 1);
            }
        }
        void litert_lm_engine_settings_set_max_num_tokens(void* settings, int max_tokens) {
            FakeSettings* s = (FakeSettings*)settings;
            if (s) s->max_tokens = max_tokens;
        }
        void litert_lm_engine_settings_delete(void* settings) {
            free(settings);
        }
        int litert_lm_engine_create(void* settings, void** out) {
            FakeSettings* s = (FakeSettings*)settings;
            if (!s || s->cache_dir[0] == '\\0') return -2;
            char marker[1200];
            snprintf(marker, sizeof(marker), "%s/jit-marker.bin", s->cache_dir);
            FILE* f = fopen(marker, "wb");
            if (!f) return -3;
            fputs("warm", f);
            fclose(f);
            *out = malloc(16);
            return *out ? 0 : -4;
        }
        void litert_lm_engine_delete(void* engine) {
            free(engine);
        }
        """
        try libSource.write(to: stubLibC, atomically: true, encoding: .utf8)
        try "int ghost_coreai_dispatch_marker(void) { return 1; }\n".write(to: stubDispatchC, atomically: true, encoding: .utf8)

        try compileDylib(clangPath: clangPath, source: stubLibC, output: libDylib)
        try compileDylib(clangPath: clangPath, source: stubDispatchC, output: dispatchDylib)

        let libSHA = try ModelDownloadManager.streamingSHA256(of: libDylib)
        let dispatchSHA = try ModelDownloadManager.streamingSHA256(of: dispatchDylib)
        let lock = RuntimeLockConfig(
            litertLMNightlyVersion: "0.21.0.dev20261217",
            appleCoreAINightlyVersion: "2.6.0.dev20261218",
            litertLMDylibSHA256: libSHA,
            appleCoreAIDispatchSHA256: dispatchSHA
        )
        let paths = LiteRTRuntimePaths(
            libLiteRTLM: libDylib,
            appleCoreAIDispatch: dispatchDylib,
            dispatchDirectory: tempDir
        )

        let probe = LiteRTDynamicHandle.probe(paths: paths, lockConfig: lock, environment: [:])
        XCTAssertEqual(probe.mode, "in_process_coreai")
        XCTAssertTrue(probe.coreAIDispatchAvailable)
        XCTAssertTrue(probe.sha256Verified)
        XCTAssertEqual(probe.missingSymbols, [])
        XCTAssertEqual(Set(probe.symbolsResolved), Set(LiteRTDynamicHandle.requiredSymbols))

        let handle = try LiteRTDynamicHandle.open(paths: paths, lockConfig: lock)
        let modelURL = tempDir.appendingPathComponent("weights/ghost-agent-e2b.litertlm")
        try FileManager.default.createDirectory(at: modelURL.deletingLastPathComponent(), withIntermediateDirectories: true)
        try Data("weights".utf8).write(to: modelURL)

        let engine = try handle.createEngine(modelURL: modelURL, backend: "npu", maxNumTokens: 16384)
        XCTAssertEqual(engine.cacheDirectory.lastPathComponent, "litert-cache")
        XCTAssertTrue(LiteRTCacheDirectory.isCacheWarm(at: engine.cacheDirectory))
    }

    private func compileDylib(clangPath: String, source: URL, output: URL) throws {
        let proc = Process()
        proc.executableURL = URL(fileURLWithPath: clangPath)
        proc.arguments = ["-dynamiclib", "-o", output.path, source.path]
        let stderr = Pipe()
        proc.standardError = stderr
        try proc.run()
        proc.waitUntilExit()
        if proc.terminationStatus != 0 {
            let errData = (try? stderr.fileHandleForReading.readToEnd()) ?? Data()
            XCTFail("clang failed: \(String(decoding: errData, as: UTF8.self))")
        }
    }
}
