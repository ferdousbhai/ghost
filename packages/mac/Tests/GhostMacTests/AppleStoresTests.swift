import Foundation
import GhostCore
import SQLite3
import XCTest

private let testSQLiteTransient = unsafeBitCast(-1, to: sqlite3_destructor_type.self)

final class AppleStoresTests: XCTestCase {
    private var tempDir: URL!

    override func setUpWithError() throws {
        tempDir = FileManager.default.temporaryDirectory
            .appendingPathComponent("ghost-apple-stores-\(UUID().uuidString)", isDirectory: true)
        try FileManager.default.createDirectory(at: tempDir, withIntermediateDirectories: true)
    }

    override func tearDownWithError() throws {
        if let tempDir {
            try? FileManager.default.removeItem(at: tempDir)
        }
    }

    // MARK: - Gzip + Protobuf

    func testGzipRoundTripAndLimitEnforcement() throws {
        let original = Data(String(repeating: "Ghost runs natively on Apple Silicon. ", count: 200).utf8)
        let compressed = try GzipCodec.compressGzip(original)
        XCTAssertTrue(GzipCodec.isGzip(compressed))
        XCTAssertLessThan(compressed.count, original.count)

        let decompressed = try GzipCodec.decompressGzip(compressed)
        XCTAssertEqual(decompressed, original)

        // Verify decompression cap prevents gzip bombs.
        XCTAssertThrowsError(try GzipCodec.decompressGzip(compressed, maxBytes: 128)) { error in
            XCTAssertEqual(error as? AppleStoreError, .decompressionLimitExceeded(128))
        }
    }

    func testAppleNoteProtobufGzipDecode() throws {
        let noteText = "Weekend Ferry Plan\n\nCatch the 9:10 AM boat from Pier 4 — bring jackets."
        let proto = AppleNoteProtobufDecoder.encodeNoteStoreProto(text: noteText)
        let gzipped = try GzipCodec.compressGzip(proto)

        let decoded = try AppleNoteProtobufDecoder.decodeNoteBody(from: gzipped)
        XCTAssertEqual(decoded, noteText)

        // Uncompressed protobuf also decodes cleanly.
        let decodedRaw = try AppleNoteProtobufDecoder.decodeNoteBody(from: proto)
        XCTAssertEqual(decodedRaw, noteText)
    }

    // MARK: - Read-Only Apple Mail Envelope Index + .emlx

    func testAppleMailEnvelopeIndexAndEMLXParser() throws {
        let mailRoot = tempDir.appendingPathComponent("V10", isDirectory: true)
        let mailDataDir = mailRoot.appendingPathComponent("MailData", isDirectory: true)
        let messagesDir = mailRoot.appendingPathComponent("ACCOUNT/INBOX.mbox/Messages", isDirectory: true)
        try FileManager.default.createDirectory(at: mailDataDir, withIntermediateDirectories: true)
        try FileManager.default.createDirectory(at: messagesDir, withIntermediateDirectories: true)

        let dbURL = mailDataDir.appendingPathComponent("Envelope Index")
        var db: OpaquePointer?
        XCTAssertEqual(sqlite3_open(dbURL.path, &db), SQLITE_OK)
        let handle = try XCTUnwrap(db)

        let schema = """
        CREATE TABLE subjects (ROWID INTEGER PRIMARY KEY, subject TEXT);
        CREATE TABLE addresses (ROWID INTEGER PRIMARY KEY, address TEXT, comment TEXT);
        CREATE TABLE mailboxes (ROWID INTEGER PRIMARY KEY, url TEXT);
        CREATE TABLE summaries (ROWID INTEGER PRIMARY KEY, summary TEXT);
        CREATE TABLE messages (
            ROWID INTEGER PRIMARY KEY,
            message_id TEXT,
            sender INTEGER,
            subject INTEGER,
            mailbox INTEGER,
            date_received REAL,
            read INTEGER,
            flagged INTEGER,
            deleted INTEGER,
            summary INTEGER
        );
        INSERT INTO subjects VALUES (1, 'Ferry tickets confirmed'), (2, 'Deleted promo');
        INSERT INTO addresses VALUES (1, 'sara@example.com', 'Sara Lind'), (2, 'promo@shop.test', 'Shop');
        INSERT INTO mailboxes VALUES (1, 'imap://ACC/INBOX');
        INSERT INTO summaries VALUES (1, 'Two tickets for the 9:10 ferry.'), (2, '50% off');
        INSERT INTO messages VALUES (42, '<ferry-42@example.com>', 1, 1, 1, 1760000000.0, 0, 1, 0, 1);
        INSERT INTO messages VALUES (99, '<promo-99@shop.test>', 2, 2, 1, 1760000100.0, 1, 0, 1, 2);
        """
        XCTAssertEqual(sqlite3_exec(handle, schema, nil, nil, nil), SQLITE_OK)
        sqlite3_close(handle)

        // Write a real Apple Mail .emlx file (multipart/alternative + quoted-printable + XML plist footer).
        let rfc5322 = """
        From: Sara Lind <sara@example.com>\r
        To: owner@example.com\r
        Subject: Ferry tickets confirmed\r
        Message-ID: <ferry-42@example.com>\r
        Content-Type: multipart/alternative; boundary="bnd42"\r
        \r
        --bnd42\r
        Content-Type: text/plain; charset=utf-8\r
        Content-Transfer-Encoding: quoted-printable\r
        \r
        Hi! Two tickets are booked for the 9:10 ferry=20=\r
        from Pier 4.\r
        --bnd42\r
        Content-Type: text/html; charset=utf-8\r
        \r
        <p>HTML body</p>\r
        --bnd42--\r
        """
        let rfcBytes = Data(rfc5322.utf8)
        let plistFooter = "<?xml version=\"1.0\" encoding=\"UTF-8\"?><plist version=\"1.0\"><dict/></plist>\n"
        var emlx = Data("\(rfcBytes.count)\n".utf8)
        emlx.append(rfcBytes)
        emlx.append(Data(plistFooter.utf8))
        try emlx.write(to: messagesDir.appendingPathComponent("42.emlx"))

        let store = AppleMailStore(databaseURL: dbURL, mailRootURL: mailRoot)

        // listMessages excludes deleted rows (ROWID 99).
        let listed = try store.listMessages(limit: 10)
        XCTAssertEqual(listed.count, 1)
        XCTAssertEqual(listed[0].rowID, 42)
        XCTAssertEqual(listed[0].subject, "Ferry tickets confirmed")
        XCTAssertEqual(listed[0].displaySender, "Sara Lind <sara@example.com>")
        XCTAssertEqual(listed[0].deepLink, "message://%3Cferry-42%40example.com%3E")
        XCTAssertTrue(listed[0].isFlagged)
        XCTAssertFalse(listed[0].isRead)

        // searchMessages matches subject / sender / summary.
        let searched = try store.searchMessages(query: "Ferry", limit: 10)
        XCTAssertEqual(searched.map(\.rowID), [42])
        let noMatch = try store.searchMessages(query: "nonexistent-term", limit: 10)
        XCTAssertTrue(noMatch.isEmpty)

        // readMessage parses .emlx multipart quoted-printable body cleanly.
        let detail = try store.readMessage(rowID: 42)
        XCTAssertEqual(detail.message.messageID, "<ferry-42@example.com>")
        XCTAssertEqual(detail.body, "Hi! Two tickets are booked for the 9:10 ferry from Pier 4.")
        XCTAssertNotNil(detail.emlxPath)
    }

    // MARK: - Read-Only Apple Notes NoteStore.sqlite

    func testAppleNotesStoreReadOnlyAndProtobufExtraction() throws {
        let dbURL = tempDir.appendingPathComponent("NoteStore.sqlite")
        var db: OpaquePointer?
        XCTAssertEqual(sqlite3_open(dbURL.path, &db), SQLITE_OK)
        let handle = try XCTUnwrap(db)

        let schema = """
        CREATE TABLE ZICNOTEDATA (
            Z_PK INTEGER PRIMARY KEY,
            ZDATA BLOB
        );
        CREATE TABLE ZICCLOUDSYNCINGOBJECT (
            Z_PK INTEGER PRIMARY KEY,
            ZIDENTIFIER TEXT,
            ZTITLE1 TEXT,
            ZTITLE2 TEXT,
            ZSNIPPET TEXT,
            ZMODIFICATIONDATE1 REAL,
            ZFOLDER INTEGER,
            ZNOTEDATA INTEGER,
            ZMARKEDFORDELETION INTEGER,
            ZISPASSWORDPROTECTED INTEGER
        );
        INSERT INTO ZICCLOUDSYNCINGOBJECT (Z_PK, ZTITLE2) VALUES (10, 'Work');
        """
        XCTAssertEqual(sqlite3_exec(handle, schema, nil, nil, nil), SQLITE_OK)

        let fullText = "Q3 Launch Checklist\n\nShip Ghost macOS package and verify ANE latency."
        let gzippedBlob = try GzipCodec.compressGzip(AppleNoteProtobufDecoder.encodeNoteStoreProto(text: fullText))

        var insertBlobStmt: OpaquePointer?
        XCTAssertEqual(sqlite3_prepare_v2(handle, "INSERT INTO ZICNOTEDATA (Z_PK, ZDATA) VALUES (?, ?);", -1, &insertBlobStmt, nil), SQLITE_OK)
        let stmt = try XCTUnwrap(insertBlobStmt)
        sqlite3_bind_int64(stmt, 1, 100)
        gzippedBlob.withUnsafeBytes { raw in
            sqlite3_bind_blob(stmt, 2, raw.baseAddress, Int32(gzippedBlob.count), testSQLiteTransient)
        }
        XCTAssertEqual(sqlite3_step(stmt), SQLITE_DONE)
        sqlite3_finalize(stmt)

        // Active note, deleted note, and password-protected note.
        let insertNotes = """
        INSERT INTO ZICCLOUDSYNCINGOBJECT (Z_PK, ZIDENTIFIER, ZTITLE1, ZSNIPPET, ZMODIFICATIONDATE1, ZFOLDER, ZNOTEDATA, ZMARKEDFORDELETION, ZISPASSWORDPROTECTED)
        VALUES
            (1, 'NOTE-UUID-1', 'Q3 Launch Checklist', 'Ship Ghost macOS package', 780000000.0, 10, 100, 0, 0),
            (2, 'NOTE-UUID-2', 'Trashed Note', 'Ignore me', 780000100.0, 10, 100, 1, 0),
            (3, 'NOTE-UUID-3', 'Secret Vault', '', 780000200.0, 10, 100, 0, 1);
        """
        XCTAssertEqual(sqlite3_exec(handle, insertNotes, nil, nil, nil), SQLITE_OK)
        sqlite3_close(handle)

        let store = AppleNotesStore(databaseURL: dbURL)

        let notes = try store.listNotes(limit: 10)
        XCTAssertEqual(notes.count, 2)
        XCTAssertTrue(notes.contains(where: { $0.identifier == "NOTE-UUID-1" && $0.folder == "Work" }))
        XCTAssertFalse(notes.contains(where: { $0.identifier == "NOTE-UUID-2" }))

        // Search finds text inside the gzipped protobuf body ("ANE latency" is not in ZTITLE1 or ZSNIPPET!).
        let hits = try store.searchNotes(query: "ANE latency", limit: 10)
        XCTAssertEqual(hits.map(\.identifier), ["NOTE-UUID-1"])

        // Read decodes full protobuf text and computes mobilenotes:// link.
        let detail = try store.readNote(identifierOrPK: "NOTE-UUID-1")
        XCTAssertEqual(detail.body, fullText)
        XCTAssertEqual(detail.summary.deepLink, "mobilenotes://showNote?identifier=NOTE-UUID-1")
        XCTAssertEqual(detail.summary.modifiedAtMs, Int64((780_000_000.0 + AppleNotesStore.coreDataEpochOffset) * 1000.0))

        // Locked note fails safely with passwordProtected.
        XCTAssertThrowsError(try store.readNote(identifierOrPK: "NOTE-UUID-3")) { error in
            XCTAssertEqual(error as? AppleStoreError, .passwordProtected)
        }
    }
}
