import CryptoKit
import Foundation
import GhostCore
import XCTest

final class AppBundleTests: XCTestCase {
    private var tempDir: URL!

    override func setUpWithError() throws {
        tempDir = FileManager.default.temporaryDirectory
            .appendingPathComponent("ghost-app-bundle-tests-\(UUID().uuidString)", isDirectory: true)
        try FileManager.default.createDirectory(at: tempDir, withIntermediateDirectories: true)
    }

    override func tearDownWithError() throws {
        if let tempDir {
            try? FileManager.default.removeItem(at: tempDir)
        }
    }

    private var macRootURL: URL {
        URL(fileURLWithPath: #filePath)
            .deletingLastPathComponent() // GhostMacTests
            .deletingLastPathComponent() // Tests
            .deletingLastPathComponent() // packages/mac
    }

    func testCheckedInEntitlementsAreValidAndStrict() throws {
        let url = macRootURL.appendingPathComponent("Resources/GhostApp.entitlements")
        XCTAssertTrue(FileManager.default.fileExists(atPath: url.path), "Missing \(url.path)")

        let data = try Data(contentsOf: url)
        let report = try AppBundleValidator.validateEntitlements(data: data)
        XCTAssertFalse(report.appSandbox)
        XCTAssertTrue(report.audioInput)
        XCTAssertTrue(report.calendars)
        XCTAssertTrue(report.addressBook)
        XCTAssertTrue(report.appleEvents)

        // Reject unsafe Hardened Runtime relaxations.
        let unsafeDict: [String: Any] = [
            "com.apple.security.app-sandbox": false,
            "com.apple.security.device.audio-input": true,
            "com.apple.security.personal-information.calendars": true,
            "com.apple.security.personal-information.addressbook": true,
            "com.apple.security.automation.apple-events": true,
            "com.apple.security.cs.allow-jit": true,
        ]
        let unsafeData = try PropertyListSerialization.data(fromPropertyList: unsafeDict, format: .xml, options: 0)
        XCTAssertThrowsError(try AppBundleValidator.validateEntitlements(data: unsafeData)) { error in
            XCTAssertEqual(error as? AppBundleValidationError, .forbiddenEntitlement("com.apple.security.cs.allow-jit"))
        }

        // Reject missing audio-input entitlement.
        let missingMicDict: [String: Any] = [
            "com.apple.security.app-sandbox": false,
            "com.apple.security.personal-information.calendars": true,
            "com.apple.security.personal-information.addressbook": true,
            "com.apple.security.automation.apple-events": true,
        ]
        let missingMicData = try PropertyListSerialization.data(fromPropertyList: missingMicDict, format: .xml, options: 0)
        XCTAssertThrowsError(try AppBundleValidator.validateEntitlements(data: missingMicData)) { error in
            XCTAssertEqual(error as? AppBundleValidationError, .missingEntitlement("com.apple.security.device.audio-input"))
        }
    }

    func testInfoPlistValidatorEnforcesBundleIDLSUIElementAndTCCStrings() throws {
        var valid: [String: Any] = [
            "CFBundleIdentifier": "com.ferdousbhai.ghost",
            "CFBundleName": "Ghost",
            "CFBundleExecutable": "GhostApp",
            "CFBundlePackageType": "APPL",
            "CFBundleShortVersionString": "0.30.0",
            "CFBundleVersion": "0.30.0",
            "LSMinimumSystemVersion": "15.0",
            "LSUIElement": true,
        ]
        for key in AppBundleValidator.requiredUsageDescriptionKeys {
            valid[key] = "Usage description for \(key)"
        }

        let validData = try PropertyListSerialization.data(fromPropertyList: valid, format: .xml, options: 0)
        let report = try AppBundleValidator.validateInfoPlist(data: validData)
        XCTAssertEqual(report.bundleIdentifier, "com.ferdousbhai.ghost")
        XCTAssertEqual(report.shortVersion, "0.30.0")
        XCTAssertTrue(report.isUIElement)
        XCTAssertEqual(report.usageDescriptions.count, AppBundleValidator.requiredUsageDescriptionKeys.count)

        // Wrong bundle ID fails.
        var badID = valid
        badID["CFBundleIdentifier"] = "com.example.other"
        let badIDData = try PropertyListSerialization.data(fromPropertyList: badID, format: .xml, options: 0)
        XCTAssertThrowsError(try AppBundleValidator.validateInfoPlist(data: badIDData))

        // LSUIElement = false fails.
        var nonAgent = valid
        nonAgent["LSUIElement"] = false
        let nonAgentData = try PropertyListSerialization.data(fromPropertyList: nonAgent, format: .xml, options: 0)
        XCTAssertThrowsError(try AppBundleValidator.validateInfoPlist(data: nonAgentData))

        // Missing any required TCC usage description fails.
        for key in AppBundleValidator.requiredUsageDescriptionKeys {
            var missing = valid
            missing.removeValue(forKey: key)
            let data = try PropertyListSerialization.data(fromPropertyList: missing, format: .xml, options: 0)
            XCTAssertThrowsError(try AppBundleValidator.validateInfoPlist(data: data), "Expected failure when \(key) is missing") { error in
                XCTAssertEqual(error as? AppBundleValidationError, .missingInfoKey(key))
            }
        }
    }

    func testBundleAppScriptAssemblesValidBundleAndTarball() throws {
        let scriptURL = macRootURL.appendingPathComponent("scripts/bundle-app.sh")
        XCTAssertTrue(FileManager.default.fileExists(atPath: scriptURL.path), "Missing \(scriptURL.path)")

        let stubDir = tempDir.appendingPathComponent("stubs", isDirectory: true)
        let outDir = tempDir.appendingPathComponent("out", isDirectory: true)
        try FileManager.default.createDirectory(at: stubDir, withIntermediateDirectories: true)

        func makeStub(_ name: String) throws -> URL {
            let url = stubDir.appendingPathComponent(name)
            try Data("#!/bin/sh\nexit 0\n".utf8).write(to: url)
            try FileManager.default.setAttributes([.posixPermissions: 0o755], ofItemAtPath: url.path)
            return url
        }

        let ghostApp = try makeStub("GhostApp")
        let icloudHelper = try makeStub("icloud")
        let ghostd = try makeStub("ghostd")
        let ghost = try makeStub("ghost")

        let result = try runProcess(
            "/bin/bash",
            arguments: [
                scriptURL.path,
                "--version", "0.30.3",
                "--out-dir", outDir.path,
                "--ghost-app", ghostApp.path,
                "--icloud", icloudHelper.path,
                "--ghostd", ghostd.path,
                "--ghost", ghost.path,
                "--skip-codesign",
            ]
        )
        XCTAssertEqual(result.exitCode, 0, "bundle-app.sh failed:\nstdout: \(result.stdout)\nstderr: \(result.stderr)")

        let bundleURL = outDir.appendingPathComponent("Ghost.app", isDirectory: true)
        let report = try AppBundleValidator.validateAppBundle(at: bundleURL)
        XCTAssertEqual(report.info.bundleIdentifier, "com.ferdousbhai.ghost")
        XCTAssertEqual(report.info.executableName, "GhostApp")
        XCTAssertEqual(report.info.shortVersion, "0.30.3")
        XCTAssertTrue(report.info.isUIElement)
        XCTAssertEqual(report.litertBackend, "npu")
        XCTAssertEqual(report.litertMaxNumTokens, 16384)
        XCTAssertTrue(report.litertThinking)
        XCTAssertEqual(report.modelsLockCount, 1)
        XCTAssertEqual(report.runtimeLock.litertLMNightlyVersion, "0.21.0.dev20261217")
        XCTAssertEqual(report.runtimeLock.appleCoreAINightlyVersion, "2.6.0.dev20261218")

        let ghostdAgent = try XCTUnwrap(report.launchAgents["com.ferdousbhai.ghostd.plist"])
        XCTAssertEqual(ghostdAgent.bundleProgram, "Contents/Helpers/ghostd")
        XCTAssertTrue(ghostdAgent.keepAlive)
        XCTAssertTrue(ghostdAgent.runAtLoad)

        let litertAgent = try XCTUnwrap(report.launchAgents["com.ferdousbhai.litert-lm.plist"])
        XCTAssertTrue(litertAgent.programArguments.contains("--host"))
        XCTAssertTrue(litertAgent.programArguments.contains("127.0.0.1"))
        XCTAssertTrue(litertAgent.programArguments.contains("9379"))
        XCTAssertFalse(litertAgent.programArguments.contains(where: { $0 == "--backend" || $0.hasPrefix("--backend=") }))
        XCTAssertFalse(litertAgent.programArguments.contains("0.0.0.0"))

        let bundledLaunchAgents = try FileManager.default
            .contentsOfDirectory(atPath: bundleURL.appendingPathComponent("Contents/Library/LaunchAgents").path)
            .sorted()
        XCTAssertEqual(bundledLaunchAgents, [
            "com.ferdousbhai.ghostd.plist",
            "com.ferdousbhai.litert-lm.plist",
        ])
        XCTAssertEqual(Set(report.launchAgents.keys), Set([
            "com.ferdousbhai.ghostd.plist",
            "com.ferdousbhai.litert-lm.plist",
        ]))

        // Verify ghost-macos-arm64.tar.gz and SHA256SUMS match byte-for-byte.
        let archiveURL = outDir.appendingPathComponent("ghost-macos-arm64.tar.gz")
        let sumsURL = outDir.appendingPathComponent("SHA256SUMS")
        XCTAssertTrue(FileManager.default.fileExists(atPath: archiveURL.path))
        XCTAssertTrue(FileManager.default.fileExists(atPath: sumsURL.path))

        let archiveData = try Data(contentsOf: archiveURL)
        let expectedHash = SHA256.hash(data: archiveData).map { String(format: "%02x", $0) }.joined()
        let sumsText = try String(contentsOf: sumsURL, encoding: .utf8)
            .trimmingCharacters(in: .whitespacesAndNewlines)
        XCTAssertEqual(sumsText, "\(expectedHash)  ghost-macos-arm64.tar.gz")

        // Tampering bundled litert-lm.config.json with thinking=false fails validation.
        let litertCfgURL = bundleURL.appendingPathComponent("Contents/Resources/litert-lm.config.json")
        let savedCfgData = try Data(contentsOf: litertCfgURL)
        try LaunchdPlists.litertLMConfigJSON(backend: "npu", maxNumTokens: 16384, thinking: false)
            .write(to: litertCfgURL)
        XCTAssertThrowsError(try AppBundleValidator.validateAppBundle(at: bundleURL)) { error in
            guard case AppBundleValidationError.invalidConfig = error else {
                return XCTFail("Expected invalidConfig when thinking=false, got \(error)")
            }
        }
        try savedCfgData.write(to: litertCfgURL)

        // Tampering bundled litert-lm.plist with --backend or wildcard host fails validation.
        let litertPlistURL = bundleURL.appendingPathComponent("Contents/Library/LaunchAgents/com.ferdousbhai.litert-lm.plist")
        let badBackendLiteRT: [String: Any] = [
            "Label": LaunchdPlists.litertLMLabel,
            "ProgramArguments": ["/opt/homebrew/bin/litert-lm", "serve", "--host", "127.0.0.1", "--port", "9379", "--backend", "npu"],
            "KeepAlive": true,
            "RunAtLoad": true,
        ]
        try PropertyListSerialization.data(fromPropertyList: badBackendLiteRT, format: .xml, options: 0)
            .write(to: litertPlistURL)
        XCTAssertThrowsError(try AppBundleValidator.validateAppBundle(at: bundleURL)) { error in
            guard case AppBundleValidationError.invalidLaunchAgent(let file, _) = error else {
                return XCTFail("Expected invalidLaunchAgent for --backend, got \(error)")
            }
            XCTAssertEqual(file, "com.ferdousbhai.litert-lm.plist")
        }

        let wildcardLiteRT: [String: Any] = [
            "Label": LaunchdPlists.litertLMLabel,
            "ProgramArguments": ["/opt/homebrew/bin/litert-lm", "serve", "--host", "0.0.0.0", "--port", "9379"],
            "KeepAlive": true,
            "RunAtLoad": true,
        ]
        try PropertyListSerialization.data(fromPropertyList: wildcardLiteRT, format: .xml, options: 0)
            .write(to: litertPlistURL)
        XCTAssertThrowsError(try AppBundleValidator.validateAppBundle(at: bundleURL)) { error in
            guard case AppBundleValidationError.invalidLaunchAgent(let file, _) = error else {
                return XCTFail("Expected invalidLaunchAgent for 0.0.0.0, got \(error)")
            }
            XCTAssertEqual(file, "com.ferdousbhai.litert-lm.plist")
        }
    }

    func testHomebrewCaskTemplateHasNoShellPipesAndTargetsReleaseArchive() throws {
        let caskURL = macRootURL.appendingPathComponent("contrib/homebrew/ghost.rb")
        XCTAssertTrue(FileManager.default.fileExists(atPath: caskURL.path), "Missing \(caskURL.path)")

        let text = try String(contentsOf: caskURL, encoding: .utf8)
        XCTAssertTrue(text.contains(#"cask "ghost" do"#))
        XCTAssertTrue(text.contains(#"https://github.com/ferdousbhai/ghost/releases/download/v#{version}/ghost-macos-arm64.tar.gz"#))
        XCTAssertTrue(text.contains("depends_on arch: :arm64"))
        XCTAssertTrue(text.contains(#"app "Ghost.app""#))
        XCTAssertTrue(text.contains("Contents/Helpers/icloud"))
        XCTAssertFalse(text.contains("ghost-apple"))
        XCTAssertTrue(text.contains("Contents/Helpers/ghostd"))
        XCTAssertTrue(text.contains(#"Contents/Helpers/ghost""#))

        // Enforce zero shell-pipe install commands.
        let pipeRegex = try NSRegularExpression(
            pattern: #"\|[ \t]+(sudo[ \t]+)?(ba|z)?sh([ \t]|`|$)"#,
            options: [.anchorsMatchLines]
        )
        let fullRange = NSRange(text.startIndex..<text.endIndex, in: text)
        XCTAssertNil(pipeRegex.firstMatch(in: text, options: [], range: fullRange))
    }

    private func runProcess(
        _ executablePath: String,
        arguments: [String]
    ) throws -> (exitCode: Int32, stdout: String, stderr: String) {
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

        return (
            exitCode: process.terminationStatus,
            stdout: String(decoding: outData, as: UTF8.self),
            stderr: String(decoding: errData, as: UTF8.self)
        )
    }
}
