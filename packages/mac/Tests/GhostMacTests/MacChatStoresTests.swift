import Foundation
@testable import GhostCore
import SQLite3
import XCTest

final class MacChatStoresTests: XCTestCase {
    private var tempDir: URL!

    override func setUpWithError() throws {
        tempDir = FileManager.default.temporaryDirectory.appendingPathComponent("ghost-chats-\(UUID().uuidString)", isDirectory: true)
        try FileManager.default.createDirectory(at: tempDir, withIntermediateDirectories: true)
    }

    override func tearDownWithError() throws {
        try? FileManager.default.removeItem(at: tempDir)
    }

    private func makeDatabase(_ name: String, _ sql: String) throws -> URL {
        let url = tempDir.appendingPathComponent(name)
        var db: OpaquePointer?
        XCTAssertEqual(sqlite3_open(url.path, &db), SQLITE_OK)
        defer { sqlite3_close(db) }
        XCTAssertEqual(sqlite3_exec(db, sql, nil, nil, nil), SQLITE_OK, String(cString: sqlite3_errmsg(db)))
        return url
    }

    // MARK: - WhatsApp

    private func whatsApp() throws -> WhatsAppStore {
        _ = try makeDatabase("ContactsV2.sqlite", """
        CREATE TABLE ZWAADDRESSBOOKCONTACT (Z_PK INTEGER PRIMARY KEY, ZWHATSAPPID TEXT, ZFULLNAME TEXT, ZLID TEXT);
        INSERT INTO ZWAADDRESSBOOKCONTACT VALUES (1, '15550101@s.whatsapp.net', 'Alex Reed', '777');
        """)
        // Dates are seconds since 2001: 700000000 is 1678307200 in Unix time.
        return WhatsAppStore(databaseURL: try makeDatabase("ChatStorage.sqlite", """
        CREATE TABLE ZWACHATSESSION (Z_PK INTEGER PRIMARY KEY, ZCONTACTJID TEXT, ZPARTNERNAME TEXT, ZLASTMESSAGEDATE REAL, ZUNREADCOUNT INTEGER, ZREMOVED INTEGER, ZSESSIONTYPE INTEGER);
        CREATE TABLE ZWAMESSAGE (Z_PK INTEGER PRIMARY KEY, ZCHATSESSION INTEGER, ZSTANZAID TEXT, ZISFROMME INTEGER, ZMESSAGEDATE REAL, ZTEXT TEXT, ZMESSAGETYPE INTEGER, ZFROMJID TEXT, ZPUSHNAME TEXT, ZGROUPMEMBER INTEGER, ZMEDIAITEM INTEGER);
        CREATE TABLE ZWAGROUPMEMBER (Z_PK INTEGER PRIMARY KEY, ZCHATSESSION INTEGER, ZMEMBERJID TEXT, ZCONTACTNAME TEXT, ZFIRSTNAME TEXT);
        CREATE TABLE ZWAMEDIAITEM (Z_PK INTEGER PRIMARY KEY, ZTITLE TEXT);
        INSERT INTO ZWACHATSESSION VALUES
          (1, '15550100@s.whatsapp.net', '\u{200E}Sara Lind', 700000200, 2, 0, 0),
          (2, '120363@g.us', 'Ferry crew', 700000300, 0, 0, 1),
          (3, 'status@broadcast', 'Status', 700000900, 5, 0, 3),
          (4, '15550199@s.whatsapp.net', 'Gone', 700000800, 0, 1, 0),
          (5, '42@newsletter', 'Channel', 700000700, 0, 0, 0);
        INSERT INTO ZWAGROUPMEMBER VALUES (1, 2, '777@lid', NULL, NULL), (2, 2, '15550102@s.whatsapp.net', NULL, 'Kim');
        INSERT INTO ZWAMEDIAITEM VALUES (1, 'The timetable');
        INSERT INTO ZWAMESSAGE VALUES
          (10, 1, 'A10', 1, 700000100, 'Which pier?', 0, NULL, NULL, NULL, NULL),
          (11, 1, 'A11', 0, 700000200, 'Pier 4, the 9:10 boat', 0, '15550100@s.whatsapp.net', NULL, NULL, NULL),
          (12, 1, 'A12', 0, 700000250, '👍', 14, '15550100@s.whatsapp.net', NULL, NULL, NULL),
          (20, 2, 'B20', 0, 700000299, NULL, 1, '120363@g.us', NULL, 1, 1),
          (21, 2, 'B21', 0, 700000300, 'Kim joined', 6, '120363@g.us', NULL, 2, NULL),
          (30, 3, 'C30', 0, 700000900, 'A status about a pier', 0, NULL, NULL, NULL, NULL);
        """))
    }

    func testWhatsAppChatsHistoryAndSearch() throws {
        let store = try whatsApp()
        let chats = try store.listChats(limit: 10)
        XCTAssertEqual(chats.map(\.displayName), ["Ferry crew", "Sara Lind"], "no status, channel or deleted chat")
        XCTAssertEqual(chats[0].participants, ["Alex Reed", "Kim"])
        XCTAssertTrue(chats[0].isGroup)
        XCTAssertEqual(chats[0].lastMessageText, "[photo] The timetable", "a notice is not a message")
        XCTAssertNil(chats[0].deepLink)
        XCTAssertEqual(chats[1].lastMessageText, "Pier 4, the 9:10 boat", "nor is a reaction")
        XCTAssertEqual(chats[1].lastMessageAtMs, 1_678_307_400_000)
        XCTAssertEqual(chats[1].unreadCount, 2)
        XCTAssertEqual(chats[1].deepLink, "whatsapp://send?phone=15550100")

        let history = try store.readHistory(chat: "+1 555-0100", limit: 10, before: nil)
        XCTAssertEqual(history.map(\.rowID), [11, 10])
        XCTAssertEqual(history.map(\.sender), ["Sara Lind", "me"])
        XCTAssertEqual(try store.readHistory(chat: "15550100@s.whatsapp.net", limit: 10, before: 11).map(\.rowID), [10])
        XCTAssertEqual(try store.readHistory(chat: "120363@g.us", limit: 10, before: nil).map(\.sender), ["Alex Reed"])
        XCTAssertThrowsError(try store.readHistory(chat: "1", limit: 10, before: 20), "a message of another chat")
        XCTAssertThrowsError(try store.readHistory(chat: "+15550999", limit: 10, before: nil))

        XCTAssertEqual(try store.searchMessages(query: "PIER", chat: nil, limit: 10).map(\.rowID), [11, 10])
        XCTAssertEqual(try store.searchMessages(query: "pier", chat: nil, limit: 1).map(\.rowID), [11])
        XCTAssertEqual(try store.searchMessages(query: "timetable", chat: "1", limit: 10), [])
    }

    // MARK: - Signal

    /// A database real SQLCipher 4 made, its newest message still in the write-ahead log. The people in it are made up.
    private func signal(password: String = "fixture password") throws -> SignalStore {
        let folder = tempDir.appendingPathComponent("Signal", isDirectory: true)
        if !FileManager.default.fileExists(atPath: folder.path) {
            let fixtures = try XCTUnwrap(Bundle.module.resourceURL).appendingPathComponent("Fixtures/Signal")
            try FileManager.default.copyItem(at: fixtures, to: folder)
        }
        return SignalStore(folder: folder) { Data(password.utf8) }
    }

    func testSignalChatsHistoryAndSearch() throws {
        let store = try signal()
        let chats = try store.listChats(limit: 10)
        XCTAssertEqual(chats.map(\.displayName), ["Sara Lind", "Ferry crew"])
        XCTAssertEqual(chats[0].lastMessageText, "Pier 4, the 9:10 boat", "out of the log")
        XCTAssertEqual(chats[0].lastMessageAtMs, 1_760_000_300_000)
        XCTAssertEqual(chats[0].unreadCount, 1)
        XCTAssertEqual(chats[0].deepLink, "sgnl://signal.me/#p/+15550100")
        XCTAssertEqual(chats[1].participants, ["Sara Lind", "Alex Reed"])
        XCTAssertEqual(chats[1].lastMessageText, "[deleted message]")

        let history = try store.readHistory(chat: "+15550100", limit: 10, before: nil)
        XCTAssertEqual(history.map(\.rowID), [5, 1])
        XCTAssertEqual(history.map(\.sender), ["Sara Lind", "me"])
        XCTAssertEqual(history.map(\.isRead), [false, true])
        XCTAssertEqual(try store.readHistory(chat: "c-sara", limit: 10, before: 5).map(\.rowID), [1])
        XCTAssertEqual(try store.readHistory(chat: "c-ferry", limit: 10, before: nil).map(\.text), ["[deleted message]", "[attachment] The timetable"])
        XCTAssertThrowsError(try store.readHistory(chat: "c-ferry", limit: 10, before: 5))
        XCTAssertEqual(try store.searchMessages(query: "pier", chat: nil, limit: 10).map(\.rowID), [5, 1])
    }

    func testSignalStopsAtTheLastWholeTransactionOfTheLog() throws {
        let store = try signal()
        let wal = tempDir.appendingPathComponent("Signal/sql/db.sqlite-wal")
        var bytes = try Data(contentsOf: wal)
        bytes[bytes.count - 1] ^= 1
        try bytes.write(to: wal)
        XCTAssertEqual(try store.readHistory(chat: "c-sara", limit: 10, before: nil).map(\.rowID), [1])
        try FileManager.default.removeItem(at: wal)
        XCTAssertEqual(try store.readHistory(chat: "c-sara", limit: 10, before: nil).map(\.rowID), [1])
    }

    func testSignalLeavesItsFilesAsTheyWere() throws {
        let store = try signal()
        let sql = tempDir.appendingPathComponent("Signal/sql")
        let before = try Data(contentsOf: sql.appendingPathComponent("db.sqlite"))
        _ = try store.listChats(limit: 10)
        XCTAssertEqual(try Data(contentsOf: sql.appendingPathComponent("db.sqlite")), before)
        XCTAssertEqual(try FileManager.default.contentsOfDirectory(atPath: sql.path).sorted(), ["db.sqlite", "db.sqlite-wal"])
    }

    func testSignalWithTheWrongPasswordSaysSo() throws {
        XCTAssertThrowsError(try signal(password: "another").listChats(limit: 1)) { error in
            guard case AppleStoreError.keyUnavailable = error else {
                return XCTFail("Expected keyUnavailable, got \(error)")
            }
        }
    }

    // MARK: - Errors and links

    func testMissingAppsAreNotMistakenForAppleOnes() {
        let missing = MacChatApp.whatsapp.error(from: .databaseNotFound("/x/ChatStorage.sqlite"))
        XCTAssertEqual(missing.code, ICloudCLIError.notFound(message: "").code)
        let closed = MacChatApp.signal.error(from: .databaseOpenFailed("no"))
        XCTAssertEqual(closed.code, ICloudCLIError.fdaRequired(app: "Signal").code)
    }

    func testLinksOpenAChatWithANumberOnly() {
        XCTAssertNil(MacDeepLink.whatsapp(chatIdentifier: "120363@g.us"))
        XCTAssertNil(MacDeepLink.whatsapp(chatIdentifier: "1&text=hi@s.whatsapp.net"))
        XCTAssertNil(MacDeepLink.signal(chatIdentifier: "c-ferry"))
        let card = GhostSourceCard(app: "icloud", id: "whatsapp:15550100@s.whatsapp.net", read: true, title: "Sara")
        XCTAssertEqual(MacDeepLink.url(for: card)?.absoluteString, "whatsapp://send?phone=15550100")
    }
}
