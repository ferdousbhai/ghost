import Foundation
import GhostCore
import XCTest

final class LaunchdPlistsTests: XCTestCase {
    func testGeneratedPlistsValidateCleanly() throws {
        let ghostdData = try LaunchdPlists.ghostdPlist()
        let ghostdReport = try LaunchdPlists.validate(data: ghostdData)
        XCTAssertEqual(ghostdReport.label, LaunchdPlists.ghostdLabel)
        XCTAssertTrue(ghostdReport.keepAlive)
        XCTAssertTrue(ghostdReport.runAtLoad)

        let litertData = try LaunchdPlists.litertLMPlist(configPath: "/Users/alice/.litert-lm/config.json")
        let litertReport = try LaunchdPlists.validate(data: litertData)
        XCTAssertEqual(litertReport.label, LaunchdPlists.litertLMLabel)
        XCTAssertTrue(litertReport.programArguments.contains("127.0.0.1"))
        XCTAssertTrue(litertReport.programArguments.contains("9379"))
        XCTAssertTrue(litertReport.programArguments.contains("--config"))
        XCTAssertFalse(litertReport.programArguments.contains("--backend"))
        XCTAssertFalse(litertReport.programArguments.contains("0.0.0.0"))

        let cfgData = try LaunchdPlists.litertLMConfigJSON(backend: "npu", maxNumTokens: 16384)
        let cfgObj = try XCTUnwrap(JSONSerialization.jsonObject(with: cfgData) as? [String: Any])
        let defObj = try XCTUnwrap(cfgObj["default"] as? [String: Any])
        XCTAssertEqual(defObj["backend"] as? String, "npu")
        XCTAssertEqual(defObj["max_num_tokens"] as? Int, 16384)
        XCTAssertEqual(defObj["thinking"] as? Bool, true)
    }

    func testLiteRTLMValidatorRejectsWildcardOrMissingHost() throws {
        let wildcardDict: [String: Any] = [
            "Label": LaunchdPlists.litertLMLabel,
            "ProgramArguments": ["/opt/homebrew/bin/litert-lm", "serve", "--host", "0.0.0.0", "--port", "9379"],
            "KeepAlive": true,
            "RunAtLoad": true,
        ]
        let wildcardData = try PropertyListSerialization.data(fromPropertyList: wildcardDict, format: .xml, options: 0)
        XCTAssertThrowsError(try LaunchdPlists.validate(data: wildcardData)) { error in
            guard case LaunchdValidationError.insecureBindAddress = error else {
                return XCTFail("Expected insecureBindAddress for 0.0.0.0, got \(error)")
            }
        }

        let missingHostDict: [String: Any] = [
            "Label": LaunchdPlists.litertLMLabel,
            "ProgramArguments": ["/opt/homebrew/bin/litert-lm", "serve", "--port", "9379"],
            "KeepAlive": true,
            "RunAtLoad": true,
        ]
        let missingHostData = try PropertyListSerialization.data(fromPropertyList: missingHostDict, format: .xml, options: 0)
        XCTAssertThrowsError(try LaunchdPlists.validate(data: missingHostData)) { error in
            guard case LaunchdValidationError.insecureBindAddress = error else {
                return XCTFail("Expected insecureBindAddress when --host omitted, got \(error)")
            }
        }

        let invalidBackendFlagDict: [String: Any] = [
            "Label": LaunchdPlists.litertLMLabel,
            "ProgramArguments": ["/opt/homebrew/bin/litert-lm", "serve", "--host", "127.0.0.1", "--port", "9379", "--backend", "npu"],
            "KeepAlive": true,
        ]
        let invalidBackendData = try PropertyListSerialization.data(fromPropertyList: invalidBackendFlagDict, format: .xml, options: 0)
        XCTAssertThrowsError(try LaunchdPlists.validate(data: invalidBackendData)) { error in
            guard case LaunchdValidationError.invalidPlist = error else {
                return XCTFail("Expected invalidPlist when deprecated --backend flag is passed, got \(error)")
            }
        }

        let ipv6WildcardDict: [String: Any] = [
            "Label": LaunchdPlists.litertLMLabel,
            "ProgramArguments": ["/opt/homebrew/bin/litert-lm", "serve", "--host=::", "--port", "9379"],
            "KeepAlive": true,
        ]
        let ipv6Data = try PropertyListSerialization.data(fromPropertyList: ipv6WildcardDict, format: .xml, options: 0)
        XCTAssertThrowsError(try LaunchdPlists.validate(data: ipv6Data)) { error in
            guard case LaunchdValidationError.insecureBindAddress = error else {
                return XCTFail("Expected insecureBindAddress for ::, got \(error)")
            }
        }
    }

    func testCheckedInContribLaunchdPlistsAreValid() throws {
        // Resolve packages/mac/contrib/launchd relative to this test file.
        let testFileURL = URL(fileURLWithPath: #filePath)
        let macRoot = testFileURL
            .deletingLastPathComponent() // GhostMacTests
            .deletingLastPathComponent() // Tests
            .deletingLastPathComponent() // packages/mac
        let launchdDir = macRoot.appendingPathComponent("contrib/launchd", isDirectory: true)

        let expectedFiles = [
            "com.ferdousbhai.ghostd.plist",
            "com.ferdousbhai.litert-lm.plist",
        ]
        for fileName in expectedFiles {
            let url = launchdDir.appendingPathComponent(fileName)
            XCTAssertTrue(FileManager.default.fileExists(atPath: url.path), "Missing \(url.path)")
            let data = try Data(contentsOf: url)
            let report = try LaunchdPlists.validate(data: data)
            if fileName.contains("litert-lm") {
                XCTAssertTrue(report.programArguments.contains("127.0.0.1"))
                XCTAssertFalse(report.programArguments.contains("--backend"))
            }
        }
        XCTAssertFalse(
            FileManager.default.fileExists(
                atPath: launchdDir.appendingPathComponent("com.ferdousbhai.ghost-review.plist").path
            )
        )

        let cfgURL = launchdDir.appendingPathComponent("litert-lm.config.json")
        XCTAssertTrue(FileManager.default.fileExists(atPath: cfgURL.path), "Missing \(cfgURL.path)")
        let cfgData = try Data(contentsOf: cfgURL)
        let cfgObj = try XCTUnwrap(JSONSerialization.jsonObject(with: cfgData) as? [String: Any])
        let defObj = try XCTUnwrap(cfgObj["default"] as? [String: Any])
        XCTAssertEqual(defObj["backend"] as? String, "npu")
        XCTAssertEqual(defObj["max_num_tokens"] as? Int, 16384)
        XCTAssertEqual(defObj["thinking"] as? Bool, true)
    }

    func testBundleProgramValidationAcceptsRelativeContentsPathAndRejectsTraversal() throws {
        let validBundled: [String: Any] = [
            "Label": LaunchdPlists.ghostdLabel,
            "BundleProgram": "Contents/Helpers/ghostd",
            "ProgramArguments": ["ghostd"],
            "KeepAlive": true,
            "RunAtLoad": true,
        ]
        let validData = try PropertyListSerialization.data(fromPropertyList: validBundled, format: .xml, options: 0)
        let report = try LaunchdPlists.validate(data: validData)
        XCTAssertEqual(report.bundleProgram, "Contents/Helpers/ghostd")

        for badPath in ["/opt/homebrew/bin/ghostd", "Contents/Helpers/../../ghostd", "Helpers/ghostd", ""] {
            let badDict: [String: Any] = [
                "Label": LaunchdPlists.ghostdLabel,
                "BundleProgram": badPath,
                "KeepAlive": true,
            ]
            let badData = try PropertyListSerialization.data(fromPropertyList: badDict, format: .xml, options: 0)
            XCTAssertThrowsError(try LaunchdPlists.validate(data: badData), "Expected invalidPlist for \(badPath)") { error in
                guard case LaunchdValidationError.invalidPlist = error else {
                    return XCTFail("Expected invalidPlist for \(badPath), got \(error)")
                }
            }
        }
    }
}
