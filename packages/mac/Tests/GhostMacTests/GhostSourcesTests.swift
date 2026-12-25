import Darwin
import Foundation
import GhostCore
import XCTest

final class GhostSourcesTests: XCTestCase {
    private var tempDir: URL!

    override func setUpWithError() throws {
        tempDir = FileManager.default.temporaryDirectory
            .appendingPathComponent("ghost-sources-tests-\(UUID().uuidString)", isDirectory: true)
        try FileManager.default.createDirectory(at: tempDir, withIntermediateDirectories: true)
    }

    override func tearDownWithError() throws {
        if let tempDir {
            try? FileManager.default.removeItem(at: tempDir)
        }
    }

    func testEntrySanitizationAndValidation() {
        let valid = GhostSourceEntry(
            app: "apple-mail",
            id: "message://%3Cabc%40example.com%3E",
            how: .read,
            title: "  Ferry   tickets\nfor Friday  ",
            from: "  Dana   Smith ",
            at: 1_760_000_000_000,
            text: "Two tickets\tfor the 9:10\nboat."
        )
        XCTAssertNotNil(valid)
        XCTAssertEqual(valid?.title, "Ferry tickets for Friday")
        XCTAssertEqual(valid?.from, "Dana Smith")
        XCTAssertEqual(valid?.text, "Two tickets for the 9:10 boat.")

        // Invalid app name (spaces / shell command)
        XCTAssertNil(GhostSourceEntry(app: "rm -rf", id: "1", how: .listed, title: "Bad app"))
        // Leading dash in id (flag injection prevention)
        XCTAssertNil(GhostSourceEntry(app: "apple-mail", id: "-rf", how: .listed, title: "Bad id"))
        // Control characters in id
        XCTAssertNil(GhostSourceEntry(app: "apple-mail", id: "abc\ndef", how: .listed, title: "Control id"))
        // Empty title
        XCTAssertNil(GhostSourceEntry(app: "apple-mail", id: "1", how: .listed, title: "   \n\t "))
    }

    func testJSONLFormattingByteCapAndMode0600() throws {
        let target = tempDir.appendingPathComponent(".sources.jsonl")
        let entry1 = try XCTUnwrap(GhostSourceEntry(
            app: "apple-notes",
            id: "mobilenotes://showNote?identifier=ABC-123",
            how: .read,
            title: "Trip Packing List",
            from: "Personal",
            at: 1_760_000_000_000,
            text: "Passport, charger, rain jacket"
        ))

        // Construct an entry with wide multibyte UTF-8 characters to verify <= 8,000 byte cap.
        let wideText = String(repeating: "🧭", count: 500)
        let entry2 = try XCTUnwrap(GhostSourceEntry(
            app: "apple-mail",
            id: String(repeating: "a", count: 900),
            how: .listed,
            title: String(repeating: "漢", count: 200),
            from: String(repeating: "é", count: 100),
            at: 1_760_000_000_123,
            text: wideText
        ))

        let encoded2 = try GhostSourcesWriter.encodeLine(entry2)
        XCTAssertLessThanOrEqual(encoded2.count, GhostSourcesWriter.maxLineBytes)

        try GhostSourcesWriter.append([entry1, entry2], to: target)

        // Verify mode 0600 on created file.
        var st = stat()
        XCTAssertEqual(stat(target.path, &st), 0)
        XCTAssertEqual(st.st_mode & 0o777, 0o600)

        // Verify JSONL lines parse cleanly with exact schema keys.
        let content = try String(contentsOf: target, encoding: .utf8)
        let lines = content.split(separator: "\n").map(String.init)
        XCTAssertEqual(lines.count, 2)

        let firstObj = try XCTUnwrap(
            JSONSerialization.jsonObject(with: Data(lines[0].utf8)) as? [String: Any]
        )
        XCTAssertEqual(firstObj["app"] as? String, "apple-notes")
        XCTAssertEqual(firstObj["id"] as? String, "mobilenotes://showNote?identifier=ABC-123")
        XCTAssertEqual(firstObj["how"] as? String, "read")
        XCTAssertEqual(firstObj["title"] as? String, "Trip Packing List")
        XCTAssertEqual(firstObj["from"] as? String, "Personal")
        XCTAssertEqual((firstObj["at"] as? NSNumber)?.int64Value, 1_760_000_000_000)
        XCTAssertEqual(firstObj["text"] as? String, "Passport, charger, rain jacket")
    }

    func testWriterRefusesInsecurePermissionsAndSymlinks() throws {
        let entry = try XCTUnwrap(GhostSourceEntry(
            app: "apple-mail",
            id: "mail:1",
            how: .listed,
            title: "Hello"
        ))

        let worldReadable = tempDir.appendingPathComponent("public.jsonl")
        try Data().write(to: worldReadable)
        try FileManager.default.setAttributes([.posixPermissions: 0o644], ofItemAtPath: worldReadable.path)
        XCTAssertThrowsError(try GhostSourcesWriter.append([entry], to: worldReadable)) { error in
            guard case GhostSourcesError.insecureFile = error else {
                return XCTFail("Expected insecureFile error, got \(error)")
            }
        }

        let realFile = tempDir.appendingPathComponent("real.jsonl")
        try Data().write(to: realFile)
        try FileManager.default.setAttributes([.posixPermissions: 0o600], ofItemAtPath: realFile.path)
        let linkFile = tempDir.appendingPathComponent("link.jsonl")
        try FileManager.default.createSymbolicLink(at: linkFile, withDestinationURL: realFile)
        XCTAssertThrowsError(try GhostSourcesWriter.append([entry], to: linkFile)) { error in
            guard case GhostSourcesError.insecureFile = error else {
                return XCTFail("Expected insecureFile error for symlink, got \(error)")
            }
        }
    }

    func testNativeMacDeepLinks() {
        XCTAssertEqual(
            MacDeepLink.mail(messageID: "abc@example.com")?.absoluteString,
            "message://%3Cabc%40example.com%3E"
        )
        XCTAssertEqual(
            MacDeepLink.mail(messageID: "<abc@example.com>")?.absoluteString,
            "message://%3Cabc%40example.com%3E"
        )
        XCTAssertEqual(
            MacDeepLink.messages(chatIdentifier: "iMessage;-;+15551234567")?.absoluteString,
            "messages://open?chat=iMessage;-;%2B15551234567"
        )
        XCTAssertEqual(
            MacDeepLink.note(identifier: "x-coredata://123/ICNote/p42")?.absoluteString,
            "mobilenotes://showNote?identifier=x-coredata://123/ICNote/p42"
        )
        XCTAssertEqual(
            MacDeepLink.reminder(identifier: "REM-42")?.absoluteString,
            "x-apple-reminderkit://REMCDReminder/REM-42"
        )
        XCTAssertEqual(
            MacDeepLink.calendarEvent(identifier: "EVT-99")?.absoluteString,
            "ical://ekevent/EVT-99"
        )
        XCTAssertEqual(
            MacDeepLink.file(path: "/Users/alice/Documents/Plan.md")?.absoluteString,
            "file:///Users/alice/Documents/Plan.md"
        )

        let mailCard = GhostSourceCard(app: "icloud", id: "mail:hello@example.com", read: true, title: "Hi")
        XCTAssertEqual(MacDeepLink.url(for: mailCard)?.absoluteString, "message://%3Chello%40example.com%3E")

        let msgCard = GhostSourceCard(app: "icloud", id: "messages:iMessage;-;+15551234567", read: true, title: "Sara")
        XCTAssertEqual(MacDeepLink.url(for: msgCard)?.absoluteString, "messages://open?chat=iMessage;-;%2B15551234567")

        let calCard = GhostSourceCard(app: "icloud", id: "calendar:EVT-99", read: false, title: "Sync")
        XCTAssertEqual(MacDeepLink.url(for: calCard)?.absoluteString, "ical://ekevent/EVT-99")

        let remCard = GhostSourceCard(app: "icloud", id: "reminders:REM-42", read: false, title: "Book ferry")
        XCTAssertEqual(MacDeepLink.url(for: remCard)?.absoluteString, "x-apple-reminderkit://REMCDReminder/REM-42")

        let noteCard = GhostSourceCard(app: "icloud", id: "notes:NOTE-1", read: true, title: "Plan")
        XCTAssertEqual(MacDeepLink.url(for: noteCard)?.absoluteString, "mobilenotes://showNote?identifier=NOTE-1")

        let fileCard = GhostSourceCard(app: "mdfind", id: "/tmp/report.pdf", read: false, title: "report.pdf")
        XCTAssertEqual(MacDeepLink.url(for: fileCard)?.absoluteString, "file:///tmp/report.pdf")
    }
}
