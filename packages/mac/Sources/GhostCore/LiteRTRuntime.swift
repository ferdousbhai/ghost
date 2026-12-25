import CryptoKit
import Darwin
import Foundation

// MARK: - runtime.lock Parser & Validation

public enum LiteRTRuntimeError: Error, LocalizedError, Equatable, Sendable {
    case invalidRuntimeLock(String)
    case libraryNotFound(String)
    case checksumMismatch(file: String, expected: String, actual: String)
    case dlopenFailed(path: String, reason: String)
    case missingSymbol(String)
    case engineCreationFailed(status: Int32)

    public var errorDescription: String? {
        switch self {
        case .invalidRuntimeLock(let msg):
            return "Invalid runtime.lock: \(msg)"
        case .libraryNotFound(let msg):
            return "LiteRT-LM dynamic library not found: \(msg)"
        case .checksumMismatch(let file, let expected, let actual):
            return "SHA-256 mismatch for \(file) (expected \(expected), got \(actual))."
        case .dlopenFailed(let path, let reason):
            return "dlopen failed for \(path): \(reason)"
        case .missingSymbol(let sym):
            return "LiteRT-LM C ABI symbol missing: \(sym)"
        case .engineCreationFailed(let status):
            return "litert_lm_engine_create failed with status \(status)."
        }
    }
}

public struct RuntimeLockConfig: Codable, Equatable, Sendable {
    public let litertLMNightlyVersion: String
    public let appleCoreAINightlyVersion: String
    public let litertLMDylibSHA256: String?
    public let appleCoreAIDispatchSHA256: String?

    public init(
        litertLMNightlyVersion: String,
        appleCoreAINightlyVersion: String,
        litertLMDylibSHA256: String? = nil,
        appleCoreAIDispatchSHA256: String? = nil
    ) {
        self.litertLMNightlyVersion = litertLMNightlyVersion
        self.appleCoreAINightlyVersion = appleCoreAINightlyVersion
        self.litertLMDylibSHA256 = litertLMDylibSHA256
        self.appleCoreAIDispatchSHA256 = appleCoreAIDispatchSHA256
    }
}

public enum RuntimeLockParser {
    public static func parse(fileURL: URL) throws -> RuntimeLockConfig {
        let text = try String(contentsOf: fileURL, encoding: .utf8)
        return try parse(text: text)
    }

    public static func parse(text: String) throws -> RuntimeLockConfig {
        var values: [String: String] = [:]
        for (idx, rawLine) in text.components(separatedBy: .newlines).enumerated() {
            let trimmed = rawLine.trimmingCharacters(in: .whitespaces)
            if trimmed.isEmpty || trimmed.hasPrefix("#") { continue }
            guard let eq = trimmed.firstIndex(of: "=") else {
                throw LiteRTRuntimeError.invalidRuntimeLock("Line \(idx + 1): expected KEY=VALUE.")
            }
            let key = String(trimmed[..<eq]).trimmingCharacters(in: .whitespaces)
            var val = String(trimmed[trimmed.index(after: eq)...]).trimmingCharacters(in: .whitespaces)
            if val.count >= 2 && val.hasPrefix("\"") && val.hasSuffix("\"") {
                val = String(val.dropFirst().dropLast())
            }
            values[key] = val
        }

        guard let litertVer = values["LITERT_LM_NIGHTLY_VERSION"], !litertVer.isEmpty, isValidVersion(litertVer) else {
            throw LiteRTRuntimeError.invalidRuntimeLock("Missing or invalid LITERT_LM_NIGHTLY_VERSION.")
        }
        guard let coreAIVer = values["APPLE_COREAI_NIGHTLY_VERSION"], !coreAIVer.isEmpty, isValidVersion(coreAIVer) else {
            throw LiteRTRuntimeError.invalidRuntimeLock("Missing or invalid APPLE_COREAI_NIGHTLY_VERSION.")
        }

        let litertSHA = try optionalSHA256(values["LITERT_LM_DYLIB_SHA256"], key: "LITERT_LM_DYLIB_SHA256")
        let dispatchSHA = try optionalSHA256(values["APPLE_COREAI_DISPATCH_SHA256"], key: "APPLE_COREAI_DISPATCH_SHA256")

        return RuntimeLockConfig(
            litertLMNightlyVersion: litertVer,
            appleCoreAINightlyVersion: coreAIVer,
            litertLMDylibSHA256: litertSHA,
            appleCoreAIDispatchSHA256: dispatchSHA
        )
    }

    private static func optionalSHA256(_ raw: String?, key: String) throws -> String? {
        guard let raw else { return nil }
        let trimmed = raw.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        if trimmed.isEmpty { return nil }
        guard ModelsLockParser.isValidHex(trimmed, count: 64) else {
            throw LiteRTRuntimeError.invalidRuntimeLock("\(key) must be 64 hex characters when set.")
        }
        return trimmed
    }

    private static func isValidVersion(_ raw: String) -> Bool {
        raw.utf8.allSatisfy { b in
            (b >= UInt8(ascii: "0") && b <= UInt8(ascii: "9")) ||
            (b >= UInt8(ascii: "A") && b <= UInt8(ascii: "Z")) ||
            (b >= UInt8(ascii: "a") && b <= UInt8(ascii: "z")) ||
            b == UInt8(ascii: ".") || b == UInt8(ascii: "-") || b == UInt8(ascii: "_") || b == UInt8(ascii: "+")
        }
    }
}

// MARK: - Persistent litert-cache/ Directory

/// Manages the persistent `litert-cache/` directory alongside each `.litertlm` model so Apple Core AI's
/// ~25s JIT compile is reused across restarts (~1s warm load).
public enum LiteRTCacheDirectory {
    public static let directoryName = "litert-cache"

    public static func cacheURL(forModel modelURL: URL) -> URL {
        modelURL
            .deletingLastPathComponent()
            .appendingPathComponent(directoryName, isDirectory: true)
    }

    @discardableResult
    public static func ensureCacheDirectory(
        forModel modelURL: URL,
        fileManager: FileManager = .default
    ) throws -> URL {
        let dir = cacheURL(forModel: modelURL)
        if !fileManager.fileExists(atPath: dir.path) {
            try fileManager.createDirectory(
                at: dir,
                withIntermediateDirectories: true,
                attributes: [.posixPermissions: 0o700]
            )
        }
        return dir
    }

    public static func isCacheWarm(at cacheURL: URL, fileManager: FileManager = .default) -> Bool {
        var isDir: ObjCBool = false
        guard fileManager.fileExists(atPath: cacheURL.path, isDirectory: &isDir), isDir.boolValue else {
            return false
        }
        guard let entries = try? fileManager.contentsOfDirectory(
            at: cacheURL,
            includingPropertiesForKeys: nil,
            options: [.skipsHiddenFiles]
        ) else {
            return false
        }
        return !entries.isEmpty
    }
}

// MARK: - Runtime Path Resolution & dlopen/dlsym Loader

public struct LiteRTRuntimePaths: Equatable, Sendable {
    public let libLiteRTLM: URL?
    public let appleCoreAIDispatch: URL?
    public let dispatchDirectory: URL?

    public init(libLiteRTLM: URL?, appleCoreAIDispatch: URL?, dispatchDirectory: URL?) {
        self.libLiteRTLM = libLiteRTLM
        self.appleCoreAIDispatch = appleCoreAIDispatch
        self.dispatchDirectory = dispatchDirectory
    }
}

public enum LiteRTRuntimeResolver {
    public static let libFileName = "liblitert-lm.dylib"
    public static let coreAIDispatchFileName = "libLiteRtDispatch_AppleCoreAI.dylib"
    public static let defaultFallbackBaseURL = "http://127.0.0.1:9379"

    /// Resolves `liblitert-lm.dylib` and `libLiteRtDispatch_AppleCoreAI.dylib` across:
    /// 1. Explicit env vars (`GHOST_LITERT_LIB`, `GHOST_LITERT_DISPATCH_DIR`)
    /// 2. Bundled `Ghost.app/Contents/Frameworks/`
    /// 3. `~/.local/share/ghost/runtime/`
    public static func resolve(
        environment: [String: String] = ProcessInfo.processInfo.environment,
        bundleFrameworksURL: URL? = defaultBundleFrameworksURL(),
        homeDirectory: URL = FileManager.default.homeDirectoryForCurrentUser,
        fileManager: FileManager = .default
    ) -> LiteRTRuntimePaths {
        let userRuntimeDir = homeDirectory.appendingPathComponent(".local/share/ghost/runtime", isDirectory: true)

        var libCandidates: [URL] = []
        if let envLib = environment["GHOST_LITERT_LIB"]?.trimmingCharacters(in: .whitespacesAndNewlines),
           !envLib.isEmpty {
            let envURL = URL(fileURLWithPath: envLib)
            var isDir: ObjCBool = false
            if fileManager.fileExists(atPath: envURL.path, isDirectory: &isDir), isDir.boolValue {
                libCandidates.append(envURL.appendingPathComponent(libFileName))
            } else {
                libCandidates.append(envURL)
            }
        }
        if let bundleFrameworksURL {
            libCandidates.append(bundleFrameworksURL.appendingPathComponent(libFileName))
        }
        libCandidates.append(userRuntimeDir.appendingPathComponent(libFileName))

        var dispatchCandidates: [URL] = []
        if let envDispatch = environment["GHOST_LITERT_DISPATCH_DIR"]?.trimmingCharacters(in: .whitespacesAndNewlines),
           !envDispatch.isEmpty {
            let envURL = URL(fileURLWithPath: envDispatch)
            var isDir: ObjCBool = false
            if fileManager.fileExists(atPath: envURL.path, isDirectory: &isDir), isDir.boolValue {
                dispatchCandidates.append(envURL.appendingPathComponent(coreAIDispatchFileName))
            } else {
                dispatchCandidates.append(envURL)
            }
        }
        if let bundleFrameworksURL {
            dispatchCandidates.append(bundleFrameworksURL.appendingPathComponent(coreAIDispatchFileName))
        }
        dispatchCandidates.append(userRuntimeDir.appendingPathComponent(coreAIDispatchFileName))

        let resolvedLib = libCandidates.first { fileManager.fileExists(atPath: $0.path) }
        let resolvedDispatch = dispatchCandidates.first { fileManager.fileExists(atPath: $0.path) }
        return LiteRTRuntimePaths(
            libLiteRTLM: resolvedLib,
            appleCoreAIDispatch: resolvedDispatch,
            dispatchDirectory: resolvedDispatch?.deletingLastPathComponent()
        )
    }

    public static func defaultBundleFrameworksURL(bundle: Bundle = .main) -> URL? {
        if let fw = bundle.privateFrameworksURL {
            return fw
        }
        // When invoked from Ghost.app/Contents/Helpers/ghost-apple, resolve sibling ../Frameworks/.
        let exeURL = URL(fileURLWithPath: CommandLine.arguments.first ?? "").resolvingSymlinksInPath()
        let helpersDir = exeURL.deletingLastPathComponent()
        if helpersDir.lastPathComponent == "Helpers" {
            return helpersDir.deletingLastPathComponent().appendingPathComponent("Frameworks", isDirectory: true)
        }
        return nil
    }

    public static func defaultResourceFile(named fileName: String, bundle: Bundle = .main) -> URL? {
        let base = (fileName as NSString).deletingPathExtension
        let ext = (fileName as NSString).pathExtension
        if let bundled = bundle.url(forResource: base, withExtension: ext.isEmpty ? nil : ext) {
            return bundled
        }
        let exeURL = URL(fileURLWithPath: CommandLine.arguments.first ?? "").resolvingSymlinksInPath()
        let helpersDir = exeURL.deletingLastPathComponent()
        if helpersDir.lastPathComponent == "Helpers" {
            let candidate = helpersDir
                .deletingLastPathComponent()
                .appendingPathComponent("Resources/\(fileName)")
            if FileManager.default.fileExists(atPath: candidate.path) {
                return candidate
            }
        }
        return nil
    }
}

public struct LiteRTRuntimeProbe: Codable, Equatable, Sendable {
    public let mode: String
    public let libPath: String?
    public let dispatchPath: String?
    public let coreAIDispatchAvailable: Bool
    public let sha256Verified: Bool
    public let symbolsResolved: [String]
    public let missingSymbols: [String]
    public let litertNightlyVersion: String?
    public let coreAINightlyVersion: String?
    public let fallbackBaseURL: String
    public let detail: String?

    public init(
        mode: String,
        libPath: String?,
        dispatchPath: String?,
        coreAIDispatchAvailable: Bool,
        sha256Verified: Bool,
        symbolsResolved: [String],
        missingSymbols: [String],
        litertNightlyVersion: String?,
        coreAINightlyVersion: String?,
        fallbackBaseURL: String,
        detail: String?
    ) {
        self.mode = mode
        self.libPath = libPath
        self.dispatchPath = dispatchPath
        self.coreAIDispatchAvailable = coreAIDispatchAvailable
        self.sha256Verified = sha256Verified
        self.symbolsResolved = symbolsResolved
        self.missingSymbols = missingSymbols
        self.litertNightlyVersion = litertNightlyVersion
        self.coreAINightlyVersion = coreAINightlyVersion
        self.fallbackBaseURL = fallbackBaseURL
        self.detail = detail
    }
}

/// Pure-Foundation `dlopen`/`dlsym` loader for `liblitert-lm.dylib` and `libLiteRtDispatch_AppleCoreAI.dylib`.
/// Falls back cleanly to loopback `litert-lm serve` HTTP when native dylibs are not staged.
public final class LiteRTDynamicHandle {
    public static let requiredSymbols: [String] = [
        "litert_lm_engine_settings_create",
        "litert_lm_engine_settings_set_cache_dir",
        "litert_lm_engine_settings_set_max_num_tokens",
        "litert_lm_engine_settings_delete",
        "litert_lm_engine_create",
        "litert_lm_engine_delete",
    ]

    public typealias SettingsCreateFn = @convention(c) (
        UnsafePointer<CChar>?,
        UnsafePointer<CChar>?,
        UnsafePointer<CChar>?,
        UnsafePointer<CChar>?,
        UnsafeMutablePointer<OpaquePointer?>?
    ) -> Int32
    public typealias SettingsSetCacheDirFn = @convention(c) (OpaquePointer?, UnsafePointer<CChar>?) -> Void
    public typealias SettingsSetMaxTokensFn = @convention(c) (OpaquePointer?, Int32) -> Void
    public typealias SettingsDeleteFn = @convention(c) (OpaquePointer?) -> Void
    public typealias EngineCreateFn = @convention(c) (OpaquePointer?, UnsafeMutablePointer<OpaquePointer?>?) -> Int32
    public typealias EngineDeleteFn = @convention(c) (OpaquePointer?) -> Void

    public let libURL: URL
    public let dispatchURL: URL?

    private let libHandle: UnsafeMutableRawPointer
    private let dispatchHandle: UnsafeMutableRawPointer?

    private let settingsCreateFn: SettingsCreateFn
    private let settingsSetCacheDirFn: SettingsSetCacheDirFn
    private let settingsSetMaxTokensFn: SettingsSetMaxTokensFn
    private let settingsDeleteFn: SettingsDeleteFn
    private let engineCreateFn: EngineCreateFn
    private let engineDeleteFn: EngineDeleteFn

    private init(
        libURL: URL,
        dispatchURL: URL?,
        libHandle: UnsafeMutableRawPointer,
        dispatchHandle: UnsafeMutableRawPointer?,
        settingsCreateFn: SettingsCreateFn,
        settingsSetCacheDirFn: SettingsSetCacheDirFn,
        settingsSetMaxTokensFn: SettingsSetMaxTokensFn,
        settingsDeleteFn: SettingsDeleteFn,
        engineCreateFn: EngineCreateFn,
        engineDeleteFn: EngineDeleteFn
    ) {
        self.libURL = libURL
        self.dispatchURL = dispatchURL
        self.libHandle = libHandle
        self.dispatchHandle = dispatchHandle
        self.settingsCreateFn = settingsCreateFn
        self.settingsSetCacheDirFn = settingsSetCacheDirFn
        self.settingsSetMaxTokensFn = settingsSetMaxTokensFn
        self.settingsDeleteFn = settingsDeleteFn
        self.engineCreateFn = engineCreateFn
        self.engineDeleteFn = engineDeleteFn
    }

    deinit {
        dlclose(libHandle)
        if let dispatchHandle {
            dlclose(dispatchHandle)
        }
    }

    public static func open(
        paths: LiteRTRuntimePaths,
        lockConfig: RuntimeLockConfig? = nil
    ) throws -> LiteRTDynamicHandle {
        guard let libURL = paths.libLiteRTLM else {
            throw LiteRTRuntimeError.libraryNotFound("liblitert-lm.dylib not found; use loopback litert-lm serve HTTP fallback.")
        }

        if let expected = lockConfig?.litertLMDylibSHA256 {
            let actual = try ModelDownloadManager.streamingSHA256(of: libURL)
            guard actual == expected else {
                throw LiteRTRuntimeError.checksumMismatch(file: libURL.lastPathComponent, expected: expected, actual: actual)
            }
        }

        var openedDispatch: UnsafeMutableRawPointer?
        if let dispatchURL = paths.appleCoreAIDispatch {
            if let expected = lockConfig?.appleCoreAIDispatchSHA256 {
                let actual = try ModelDownloadManager.streamingSHA256(of: dispatchURL)
                guard actual == expected else {
                    throw LiteRTRuntimeError.checksumMismatch(file: dispatchURL.lastPathComponent, expected: expected, actual: actual)
                }
            }
            guard let h = dlopen(dispatchURL.path, RTLD_NOW | RTLD_GLOBAL) else {
                let reason = dlerror().map { String(cString: $0) } ?? "unknown dlopen error"
                throw LiteRTRuntimeError.dlopenFailed(path: dispatchURL.path, reason: reason)
            }
            openedDispatch = h
        }

        guard let libHandle = dlopen(libURL.path, RTLD_NOW | RTLD_LOCAL) else {
            if let openedDispatch { dlclose(openedDispatch) }
            let reason = dlerror().map { String(cString: $0) } ?? "unknown dlopen error"
            throw LiteRTRuntimeError.dlopenFailed(path: libURL.path, reason: reason)
        }

        func loadSymbol<T>(_ name: String, as type: T.Type) throws -> T {
            guard let sym = dlsym(libHandle, name) else {
                throw LiteRTRuntimeError.missingSymbol(name)
            }
            return unsafeBitCast(sym, to: type)
        }

        do {
            let sCreate = try loadSymbol("litert_lm_engine_settings_create", as: SettingsCreateFn.self)
            let sCache = try loadSymbol("litert_lm_engine_settings_set_cache_dir", as: SettingsSetCacheDirFn.self)
            let sMax = try loadSymbol("litert_lm_engine_settings_set_max_num_tokens", as: SettingsSetMaxTokensFn.self)
            let sDelete = try loadSymbol("litert_lm_engine_settings_delete", as: SettingsDeleteFn.self)
            let eCreate = try loadSymbol("litert_lm_engine_create", as: EngineCreateFn.self)
            let eDelete = try loadSymbol("litert_lm_engine_delete", as: EngineDeleteFn.self)

            return LiteRTDynamicHandle(
                libURL: libURL,
                dispatchURL: paths.appleCoreAIDispatch,
                libHandle: libHandle,
                dispatchHandle: openedDispatch,
                settingsCreateFn: sCreate,
                settingsSetCacheDirFn: sCache,
                settingsSetMaxTokensFn: sMax,
                settingsDeleteFn: sDelete,
                engineCreateFn: eCreate,
                engineDeleteFn: eDelete
            )
        } catch {
            dlclose(libHandle)
            if let openedDispatch { dlclose(openedDispatch) }
            throw error
        }
    }

    /// Creates an in-process LiteRT-LM engine configured with the persistent `litert-cache/`
    /// directory alongside `modelURL` so Apple Core AI compilation artifacts persist across restarts.
    public func createEngine(
        modelURL: URL,
        backend: String = "npu",
        maxNumTokens: Int32 = 16384,
        fileManager: FileManager = .default
    ) throws -> LiteRTInProcessEngine {
        let cacheDir = try LiteRTCacheDirectory.ensureCacheDirectory(forModel: modelURL, fileManager: fileManager)
        var settings: OpaquePointer?
        let settingsStatus = modelURL.path.withCString { modelC in
            backend.withCString { backendC in
                settingsCreateFn(modelC, backendC, nil, nil, &settings)
            }
        }
        guard settingsStatus == 0, let settingsPtr = settings else {
            throw LiteRTRuntimeError.engineCreationFailed(status: settingsStatus)
        }
        defer { settingsDeleteFn(settingsPtr) }

        cacheDir.path.withCString { cacheC in
            settingsSetCacheDirFn(settingsPtr, cacheC)
        }
        settingsSetMaxTokensFn(settingsPtr, maxNumTokens)

        var engine: OpaquePointer?
        let engineStatus = engineCreateFn(settingsPtr, &engine)
        guard engineStatus == 0, let enginePtr = engine else {
            throw LiteRTRuntimeError.engineCreationFailed(status: engineStatus)
        }
        return LiteRTInProcessEngine(
            engineHandle: enginePtr,
            cacheDirectory: cacheDir,
            runtimeHandle: self,
            deleteFn: engineDeleteFn
        )
    }

    /// Probes in-process LiteRT-LM + Apple Core AI readiness without crashing when dylibs are absent.
    public static func probe(
        paths: LiteRTRuntimePaths = LiteRTRuntimeResolver.resolve(),
        lockConfig: RuntimeLockConfig? = nil,
        environment: [String: String] = ProcessInfo.processInfo.environment
    ) -> LiteRTRuntimeProbe {
        let fallbackURL = environment["LITERT_LM_BASE_URL"]?.trimmingCharacters(in: .whitespacesAndNewlines)
        let resolvedFallback = (fallbackURL?.isEmpty == false ? fallbackURL! : LiteRTRuntimeResolver.defaultFallbackBaseURL)

        guard let libURL = paths.libLiteRTLM else {
            return LiteRTRuntimeProbe(
                mode: "http_fallback",
                libPath: nil,
                dispatchPath: paths.appleCoreAIDispatch?.path,
                coreAIDispatchAvailable: paths.appleCoreAIDispatch != nil,
                sha256Verified: false,
                symbolsResolved: [],
                missingSymbols: requiredSymbols,
                litertNightlyVersion: lockConfig?.litertLMNightlyVersion,
                coreAINightlyVersion: lockConfig?.appleCoreAINightlyVersion,
                fallbackBaseURL: resolvedFallback,
                detail: "liblitert-lm.dylib not staged; using loopback litert-lm serve HTTP fallback."
            )
        }

        // Verify SHA-256 pins before calling dlopen.
        if let expected = lockConfig?.litertLMDylibSHA256 {
            let actual = (try? ModelDownloadManager.streamingSHA256(of: libURL)) ?? ""
            if actual != expected {
                return LiteRTRuntimeProbe(
                    mode: "http_fallback",
                    libPath: libURL.path,
                    dispatchPath: paths.appleCoreAIDispatch?.path,
                    coreAIDispatchAvailable: false,
                    sha256Verified: false,
                    symbolsResolved: [],
                    missingSymbols: requiredSymbols,
                    litertNightlyVersion: lockConfig?.litertLMNightlyVersion,
                    coreAINightlyVersion: lockConfig?.appleCoreAINightlyVersion,
                    fallbackBaseURL: resolvedFallback,
                    detail: "SHA-256 mismatch for \(libURL.lastPathComponent); refused dlopen."
                )
            }
        }
        if let dispatchURL = paths.appleCoreAIDispatch,
           let expected = lockConfig?.appleCoreAIDispatchSHA256 {
            let actual = (try? ModelDownloadManager.streamingSHA256(of: dispatchURL)) ?? ""
            if actual != expected {
                return LiteRTRuntimeProbe(
                    mode: "http_fallback",
                    libPath: libURL.path,
                    dispatchPath: dispatchURL.path,
                    coreAIDispatchAvailable: false,
                    sha256Verified: false,
                    symbolsResolved: [],
                    missingSymbols: requiredSymbols,
                    litertNightlyVersion: lockConfig?.litertLMNightlyVersion,
                    coreAINightlyVersion: lockConfig?.appleCoreAINightlyVersion,
                    fallbackBaseURL: resolvedFallback,
                    detail: "SHA-256 mismatch for \(dispatchURL.lastPathComponent); refused dlopen."
                )
            }
        }

        guard let handle = dlopen(libURL.path, RTLD_LAZY | RTLD_LOCAL) else {
            let reason = dlerror().map { String(cString: $0) } ?? "dlopen failed"
            return LiteRTRuntimeProbe(
                mode: "http_fallback",
                libPath: libURL.path,
                dispatchPath: paths.appleCoreAIDispatch?.path,
                coreAIDispatchAvailable: paths.appleCoreAIDispatch != nil,
                sha256Verified: true,
                symbolsResolved: [],
                missingSymbols: requiredSymbols,
                litertNightlyVersion: lockConfig?.litertLMNightlyVersion,
                coreAINightlyVersion: lockConfig?.appleCoreAINightlyVersion,
                fallbackBaseURL: resolvedFallback,
                detail: "dlopen failed (\(reason)); falling back to HTTP."
            )
        }
        defer { dlclose(handle) }

        var resolved: [String] = []
        var missing: [String] = []
        for sym in requiredSymbols {
            if dlsym(handle, sym) != nil {
                resolved.append(sym)
            } else {
                missing.append(sym)
            }
        }

        let hasDispatch = paths.appleCoreAIDispatch != nil
        let mode: String
        let detail: String?
        if missing.isEmpty {
            mode = hasDispatch ? "in_process_coreai" : "in_process_cpu"
            detail = nil
        } else {
            mode = "http_fallback"
            detail = "Missing LiteRT-LM C ABI symbols: \(missing.joined(separator: ", "))"
        }

        return LiteRTRuntimeProbe(
            mode: mode,
            libPath: libURL.path,
            dispatchPath: paths.appleCoreAIDispatch?.path,
            coreAIDispatchAvailable: hasDispatch,
            sha256Verified: true,
            symbolsResolved: resolved,
            missingSymbols: missing,
            litertNightlyVersion: lockConfig?.litertLMNightlyVersion,
            coreAINightlyVersion: lockConfig?.appleCoreAINightlyVersion,
            fallbackBaseURL: resolvedFallback,
            detail: detail
        )
    }
}

public final class LiteRTInProcessEngine {
    public let cacheDirectory: URL
    private let engineHandle: OpaquePointer
    private let runtimeHandle: LiteRTDynamicHandle
    private let deleteFn: LiteRTDynamicHandle.EngineDeleteFn

    init(
        engineHandle: OpaquePointer,
        cacheDirectory: URL,
        runtimeHandle: LiteRTDynamicHandle,
        deleteFn: @escaping LiteRTDynamicHandle.EngineDeleteFn
    ) {
        self.engineHandle = engineHandle
        self.cacheDirectory = cacheDirectory
        self.runtimeHandle = runtimeHandle
        self.deleteFn = deleteFn
    }

    deinit {
        deleteFn(engineHandle)
    }
}
