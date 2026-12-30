import Foundation
import GhostCore
import SQLite3
import XCTest

private let testSQLiteTransient = unsafeBitCast(-1, to: sqlite3_destructor_type.self)

final class AppleStoresTests: XCTestCase {
    private var tempDir: URL!

    override func setUpWithError() throws {
        tempDir = FileManager.default.temporaryDirectory
            .appendingPathComponent("ghost-icloud-stores-\(UUID().uuidString)", isDirectory: true)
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

        // readMessage parses .emlx multipart quoted-printable body cleanly via rowID, bare message-id, or <message-id>.
        let detail = try store.readMessage(rowID: 42)
        XCTAssertEqual(detail.message.messageID, "<ferry-42@example.com>")
        XCTAssertEqual(detail.body, "Hi! Two tickets are booked for the 9:10 ferry from Pier 4.")
        XCTAssertNotNil(detail.emlxPath)
        XCTAssertEqual(try store.readMessage(id: "42"), detail)
        XCTAssertEqual(try store.readMessage(id: "ferry-42@example.com"), detail)
        XCTAssertEqual(try store.readMessage(id: "<ferry-42@example.com>"), detail)
        XCTAssertEqual(store.resolveRFCMessageID(id: "42"), "ferry-42@example.com")

        // --unread + --mailbox inbox filtering
        let unreadInbox = try store.listMessages(limit: 10, mailboxFilter: "inbox", unreadOnly: true)
        XCTAssertEqual(unreadInbox.map(\.rowID), [42])
        let archiveList = try store.listMessages(limit: 10, mailboxFilter: "archive", unreadOnly: false)
        XCTAssertTrue(archiveList.isEmpty)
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

        // Read decodes full protobuf text by UUID, PK, or case-insensitive title, and computes mobilenotes:// link.
        let detail = try store.readNote(identifierOrPK: "NOTE-UUID-1")
        XCTAssertEqual(detail.body, fullText)
        XCTAssertEqual(detail.summary.deepLink, "mobilenotes://showNote?identifier=NOTE-UUID-1")
        XCTAssertEqual(detail.summary.modifiedAtMs, Int64((780_000_000.0 + AppleNotesStore.coreDataEpochOffset) * 1000.0))
        XCTAssertEqual(try store.readNote(identifierOrPK: "q3 launch checklist").summary.identifier, "NOTE-UUID-1")

        // Locked note fails safely with passwordProtected.
        XCTAssertThrowsError(try store.readNote(identifierOrPK: "NOTE-UUID-3")) { error in
            XCTAssertEqual(error as? AppleStoreError, .passwordProtected)
        }
    }

    // MARK: - Apple Messages attributedBody Decoder (typedstream + NSKeyedArchiver)

    func testAttributedBodyTypedStreamAndNSKeyedArchiver() throws {
        // Short typedstream payload (< 128 bytes)
        let shortText = "See you at Pier 4 at 9:10!"
        let shortBlob = AppleAttributedBodyDecoder.encodeTypedStream(text: shortText)
        XCTAssertEqual(AppleAttributedBodyDecoder.decodeText(from: shortBlob), shortText)

        // Medium typedstream payload (> 200 bytes -> exercises 0x81 UInt16 little-endian length encoding)
        let mediumText = String(repeating: "Ferry update: boarding starts 15m early. ", count: 8)
            .trimmingCharacters(in: .whitespacesAndNewlines)
        XCTAssertGreaterThan(mediumText.utf8.count, 200)
        let mediumBlob = AppleAttributedBodyDecoder.encodeTypedStream(text: mediumText)
        XCTAssertEqual(AppleAttributedBodyDecoder.decodeText(from: mediumBlob), mediumText)

        // Multibyte UTF-8 + emoji + Messages attachment placeholder (U+FFFC) stripping
        let emojiBlob = AppleAttributedBodyDecoder.encodeTypedStream(text: "\u{FFFC} Café ferry ⛴️ confirmed ")
        XCTAssertEqual(AppleAttributedBodyDecoder.decodeText(from: emojiBlob), "Café ferry ⛴️ confirmed")

        // NSKeyedArchiver (bplist00) NSAttributedString secure archive
        let keyed = try NSKeyedArchiver.archivedData(
            withRootObject: NSAttributedString(string: "Flight gate changed to B14"),
            requiringSecureCoding: true
        )
        XCTAssertEqual(AppleAttributedBodyDecoder.decodeText(from: keyed), "Flight gate changed to B14")

        // Truncated / garbage blobs fail safely without crashing
        XCTAssertNil(AppleAttributedBodyDecoder.decodeText(from: Data()))
        XCTAssertNil(AppleAttributedBodyDecoder.decodeText(from: Data([0x04, 0x0B, 0x00, 0x81])))
    }

    // MARK: - Read-Only Apple Messages chat.db

    func testAppleMessagesStoreReadOnlyChatDBAndAttributedBody() throws {
        let dbURL = tempDir.appendingPathComponent("chat.db")
        var db: OpaquePointer?
        XCTAssertEqual(sqlite3_open(dbURL.path, &db), SQLITE_OK)
        let handle = try XCTUnwrap(db)

        let schema = """
        CREATE TABLE handle (
            ROWID INTEGER PRIMARY KEY,
            id TEXT
        );
        CREATE TABLE chat (
            ROWID INTEGER PRIMARY KEY,
            guid TEXT,
            chat_identifier TEXT,
            display_name TEXT,
            service_name TEXT,
            style INTEGER
        );
        CREATE TABLE message (
            ROWID INTEGER PRIMARY KEY,
            guid TEXT,
            text TEXT,
            attributedBody BLOB,
            handle_id INTEGER,
            date INTEGER,
            is_from_me INTEGER,
            is_read INTEGER,
            item_type INTEGER,
            associated_message_type INTEGER,
            service TEXT
        );
        CREATE TABLE chat_handle_join (
            chat_id INTEGER,
            handle_id INTEGER
        );
        CREATE TABLE chat_message_join (
            chat_id INTEGER,
            message_id INTEGER
        );
        INSERT INTO handle VALUES (1, '+15551234567'), (2, 'alex@example.com');
        INSERT INTO chat VALUES
            (1, 'iMessage;-;+15551234567', '+15551234567', '', 'iMessage', 45),
            (2, 'iMessage;+;chat9988', 'chat9988', 'Weekend Ferry Crew', 'iMessage', 43);
        INSERT INTO chat_handle_join VALUES (1, 1), (2, 1), (2, 2);
        """
        XCTAssertEqual(sqlite3_exec(handle, schema, nil, nil, nil), SQLITE_OK)

        // Apple epoch timestamps in nanoseconds (2025-10-09 era: ~781692800s after 2001-01-01)
        let t1Ns: Int64 = 781_692_800_000_000_000
        let t2Ns: Int64 = 781_692_860_000_000_000
        let t3Ns: Int64 = 781_692_920_000_000_000
        let tTapbackNs: Int64 = 781_692_930_000_000_000

        // Chat 1: outbound message (t1) + unread inbound message whose text is NULL and stored in attributedBody (t2)
        // Plus a tapback reaction (associated_message_type=2000) that must be ignored.
        // Chat 2: group chat message (t3, newest overall).
        let insertSQL = """
        INSERT INTO message (ROWID, guid, text, attributedBody, handle_id, date, is_from_me, is_read, item_type, associated_message_type, service)
        VALUES (?, ?, ?, ?, ?, ?, ?, ?, 0, ?, 'iMessage');
        """
        func insertMsg(
            rowID: Int64,
            guid: String,
            text: String?,
            blob: Data?,
            handleID: Int64,
            dateNs: Int64,
            fromMe: Int64,
            isRead: Int64,
            assocType: Int64,
            chatID: Int64
        ) throws {
            var stmt: OpaquePointer?
            XCTAssertEqual(sqlite3_prepare_v2(handle, insertSQL, -1, &stmt, nil), SQLITE_OK)
            let s = try XCTUnwrap(stmt)
            sqlite3_bind_int64(s, 1, rowID)
            sqlite3_bind_text(s, 2, guid, -1, testSQLiteTransient)
            if let text {
                sqlite3_bind_text(s, 3, text, -1, testSQLiteTransient)
            } else {
                sqlite3_bind_null(s, 3)
            }
            if let blob {
                blob.withUnsafeBytes { raw in
                    sqlite3_bind_blob(s, 4, raw.baseAddress, Int32(blob.count), testSQLiteTransient)
                }
            } else {
                sqlite3_bind_null(s, 4)
            }
            sqlite3_bind_int64(s, 5, handleID)
            sqlite3_bind_int64(s, 6, dateNs)
            sqlite3_bind_int64(s, 7, fromMe)
            sqlite3_bind_int64(s, 8, isRead)
            sqlite3_bind_int64(s, 9, assocType)
            XCTAssertEqual(sqlite3_step(s), SQLITE_DONE)
            sqlite3_finalize(s)

            XCTAssertEqual(
                sqlite3_exec(handle, "INSERT INTO chat_message_join VALUES (\(chatID), \(rowID));", nil, nil, nil),
                SQLITE_OK
            )
        }

        let attrBlob = AppleAttributedBodyDecoder.encodeTypedStream(text: "On my way to Pier 4!")
        try insertMsg(rowID: 10, guid: "m-10", text: "Boarding soon?", blob: nil, handleID: 0, dateNs: t1Ns, fromMe: 1, isRead: 1, assocType: 0, chatID: 1)
        try insertMsg(rowID: 11, guid: "m-11", text: nil, blob: attrBlob, handleID: 1, dateNs: t2Ns, fromMe: 0, isRead: 0, assocType: 0, chatID: 1)
        try insertMsg(rowID: 12, guid: "m-12", text: "Liked", blob: nil, handleID: 1, dateNs: tTapbackNs, fromMe: 0, isRead: 0, assocType: 2000, chatID: 1)
        try insertMsg(rowID: 20, guid: "m-20", text: "Tickets are in Apple Wallet", blob: nil, handleID: 2, dateNs: t3Ns, fromMe: 0, isRead: 1, assocType: 0, chatID: 2)
        sqlite3_close(handle)

        let store = AppleMessagesStore(databaseURL: dbURL)

        let chats = try store.listChats(limit: 10)
        XCTAssertEqual(chats.count, 2)

        // Chat 2 is newest (t3 > t2).
        XCTAssertEqual(chats[0].rowID, 2)
        XCTAssertEqual(chats[0].displayName, "Weekend Ferry Crew")
        XCTAssertTrue(chats[0].isGroup)
        XCTAssertEqual(chats[0].participants, ["+15551234567", "alex@example.com"])
        XCTAssertEqual(chats[0].lastMessageText, "Tickets are in Apple Wallet")
        XCTAssertEqual(chats[0].unreadCount, 0)
        XCTAssertEqual(chats[0].deepLink, "messages://open?chat=iMessage;%2B;chat9988")

        // Chat 1 has decoded attributedBody as lastMessageText and 1 unread (tapback excluded).
        XCTAssertEqual(chats[1].rowID, 1)
        XCTAssertEqual(chats[1].displayName, "+15551234567")
        XCTAssertFalse(chats[1].isGroup)
        XCTAssertEqual(chats[1].lastMessageText, "On my way to Pier 4!")
        XCTAssertFalse(chats[1].lastMessageFromMe)
        XCTAssertEqual(chats[1].unreadCount, 1)
        XCTAssertEqual(chats[1].lastMessageAtMs, AppleMessagesStore.appleTimestampToUnixMs(t2Ns))
        XCTAssertEqual(chats[1].deepLink, "messages://open?chat=iMessage;-;%2B15551234567")

        // readHistory accepts rowID, guid, or chatIdentifier; returns newest-first with decoded attributedBody.
        let histByID = try store.readHistory(chat: "1", limit: 10)
        let histByGUID = try store.readHistory(chat: "iMessage;-;+15551234567", limit: 10)
        let histByHandle = try store.readHistory(chat: "+15551234567", limit: 10)
        XCTAssertEqual(histByID, histByGUID)
        XCTAssertEqual(histByID, histByHandle)
        XCTAssertEqual(histByID.count, 2)
        XCTAssertEqual(histByID[0].rowID, 11)
        XCTAssertEqual(histByID[0].sender, "+15551234567")
        XCTAssertEqual(histByID[0].text, "On my way to Pier 4!")
        XCTAssertFalse(histByID[0].isFromMe)
        XCTAssertFalse(histByID[0].isRead)
        XCTAssertEqual(histByID[1].rowID, 10)
        XCTAssertEqual(histByID[1].sender, "me")
        XCTAssertTrue(histByID[1].isFromMe)
        XCTAssertTrue(histByID[1].isRead)

        // `before` pages back from a message already read; the tapback never counts.
        XCTAssertEqual(try store.readHistory(chat: "1", limit: 1).map(\.rowID), [11])
        XCTAssertEqual(try store.readHistory(chat: "1", limit: 1, before: 11).map(\.rowID), [10])
        XCTAssertEqual(try store.readHistory(chat: "1", limit: 1, before: 10), [])
        XCTAssertThrowsError(try store.readHistory(chat: "1", limit: 1, before: 999))

        // Search ignores case, reads text kept only in attributedBody, and covers one chat or all, newest first.
        let found = try store.searchMessages(query: "pier 4")
        XCTAssertEqual(found.map(\.rowID), [11])
        XCTAssertEqual(found[0].chatGUID, "iMessage;-;+15551234567")
        XCTAssertEqual(try store.searchMessages(query: "o").map(\.rowID), [11, 10])
        XCTAssertEqual(try store.searchMessages(query: "i").map(\.rowID), [20, 11, 10])
        XCTAssertEqual(try store.searchMessages(query: "i", limit: 1).map(\.rowID), [20])
        XCTAssertEqual(try store.searchMessages(query: "i", chat: "1").map(\.rowID), [11, 10])
        XCTAssertEqual(try store.searchMessages(query: "Liked"), [])

        XCTAssertEqual(ICloudParsedArgs.parse(["history", "--chat", "1", "--before", "11"]).options["--before"], "11")

        // Unknown chat returns notFound.
        XCTAssertThrowsError(try store.readHistory(chat: "nonexistent-chat", limit: 10)) { error in
            guard case AppleStoreError.notFound = error else {
                return XCTFail("Expected notFound, got \(error)")
            }
        }
    }

    // MARK: - Unified icloud CLI Contract & Envelope Tests

    func testUnifiedICloudSchemasOutputEnvelopesAndErrors() throws {
        let encoder = JSONEncoder()
        encoder.outputFormatting = [.sortedKeys, .withoutEscapingSlashes]
        let decoder = JSONDecoder()

        // Output mode resolution & precedence (--ids-only > --count > --quiet > --json > --styled)
        XCTAssertEqual(ICloudOutputMode.resolve(flags: [], isTTY: false), .json)
        XCTAssertEqual(ICloudOutputMode.resolve(flags: [], isTTY: true), .styled)
        XCTAssertEqual(ICloudOutputMode.resolve(flags: ["--quiet", "--json"], isTTY: true), .quiet)
        XCTAssertEqual(ICloudOutputMode.resolve(flags: ["--ids-only", "--count", "--quiet"], isTTY: true), .idsOnly)

        // Mail summary matches icloud-for-omarchy snake_case fields
        let mail = ICloudMailSummary(
            id: "ferry-42@example.com",
            subject: "Ferry tickets",
            folder: "inbox",
            snippet: "Two tickets for 9:10",
            from: ICloudMailAddress(name: "Sara Lind", email: "sara@example.com"),
            messageCount: 1,
            unread: true,
            flagged: false,
            lastAt: 1_760_000_000_000,
            deepLink: "message://%3Cferry-42%40example.com%3E"
        )
        let quietMail = try ICloudFormatter.formatSuccess(
            data: [mail],
            summary: "showing 1 message",
            ids: [mail.id],
            count: 1,
            mode: .quiet,
            styled: { "" }
        )
        let mailArr = try XCTUnwrap(JSONSerialization.jsonObject(with: Data(quietMail.utf8)) as? [[String: Any]])
        XCTAssertEqual(Set(mailArr[0].keys), [
            "id", "subject", "folder", "snippet", "from", "message_count", "unread", "flagged", "last_at", "deep_link",
        ])

        // JSON envelope wraps data + summary with ok: true
        let envMail = try ICloudFormatter.formatSuccess(
            data: [mail],
            summary: "showing 1 message",
            mode: .json,
            styled: { "" }
        )
        let envObj = try XCTUnwrap(JSONSerialization.jsonObject(with: Data(envMail.utf8)) as? [String: Any])
        XCTAssertEqual(envObj["ok"] as? Bool, true)
        XCTAssertEqual(envObj["summary"] as? String, "showing 1 message")
        XCTAssertNotNil(envObj["data"] as? [[String: Any]])

        // Empty list summary never emits silent empty output
        XCTAssertEqual(ICloudFormatter.listSummary(count: 0, singular: "message"), "No matches (0).")

        // Missing --yes confirmation exits 2 with self-healing error envelope
        let confirmErr = ICloudCLIError.confirmationRequired(
            message: "Nothing was moved to Trash.",
            hint: "Try: icloud mail delete 42 --yes"
        )
        XCTAssertEqual(confirmErr.exitCode, 2)
        XCTAssertEqual(confirmErr.code, "usage")
        let errLine = ICloudFormatter.formatError(confirmErr, machine: true)
        let errDecoded = try decoder.decode(ICloudErrorEnvelope.self, from: Data(errLine.utf8))
        XCTAssertFalse(errDecoded.ok)
        XCTAssertEqual(errDecoded.error.code, "usage")
        XCTAssertEqual(errDecoded.error.hint, "Try: icloud mail delete 42 --yes")

        // FDA & TCC error codes
        let fdaErr = ICloudCLIError.fromStoreError(.databaseOpenFailed("EPERM"), app: "Mail", listCommand: "icloud mail list")
        XCTAssertEqual(fdaErr.code, "fda_required")
        XCTAssertEqual(fdaErr.exitCode, 1)
        XCTAssertTrue(fdaErr.hint?.contains("Contents/Helpers/icloud") == true)
        let tccErr = ICloudCLIError.tccDenied(app: "Reminders")
        XCTAssertEqual(tccErr.code, "tcc_denied")
        XCTAssertEqual(tccErr.exitCode, 1)

        // Messages chat & item unified snake_case schema
        let chat = ICloudMessageChat(
            id: "iMessage;-;+15551234567",
            chatIdentifier: "+15551234567",
            name: "Sara Lind",
            service: "iMessage",
            isGroup: false,
            participants: ["+15551234567"],
            lastMessage: "On my way",
            lastAt: 1_760_000_000_000,
            fromMe: false,
            unreadCount: 2,
            deepLink: "messages://open?chat=iMessage;-;%2B15551234567"
        )
        let chatData = try encoder.encode([chat])
        let chatArr = try XCTUnwrap(JSONSerialization.jsonObject(with: chatData) as? [[String: Any]])
        XCTAssertEqual(Set(chatArr[0].keys), [
            "id", "chat_identifier", "name", "service", "is_group", "participants",
            "last_message", "last_at", "from_me", "unread_count", "deep_link",
        ])
        XCTAssertEqual(try decoder.decode([ICloudMessageChat].self, from: chatData), [chat])

        let msg = ICloudMessageItem(
            id: "101",
            chatID: "iMessage;-;+15551234567",
            chatIdentifier: "+15551234567",
            sender: "+15551234567",
            fromMe: false,
            unread: true,
            at: 1_760_000_000_000,
            service: "iMessage",
            text: "On my way",
            deepLink: "messages://open?chat=iMessage;-;%2B15551234567"
        )
        let msgData = try encoder.encode([msg])
        let msgArr = try XCTUnwrap(JSONSerialization.jsonObject(with: msgData) as? [[String: Any]])
        XCTAssertEqual(Set(msgArr[0].keys), [
            "id", "chat_id", "chat_identifier", "sender", "from_me", "unread", "at", "service", "text", "deep_link",
        ])
        XCTAssertEqual(try decoder.decode([ICloudMessageItem].self, from: msgData), [msg])

        // Reminders unified schema matches icloud-for-omarchy
        let reminder = ICloudReminderItem(
            id: "REM-1",
            title: "Check in",
            list: "Reminders",
            due: "2026-12-26 09:00",
            dueAt: 1_798_275_600_000,
            allDay: false,
            priority: "high",
            notes: "Bring passport",
            done: false,
            deepLink: "x-apple-reminderkit://REMCDReminder/REM-1"
        )
        let remData = try encoder.encode([reminder])
        let remArr = try XCTUnwrap(JSONSerialization.jsonObject(with: remData) as? [[String: Any]])
        XCTAssertEqual(Set(remArr[0].keys), [
            "id", "title", "list", "due", "due_at", "all_day", "priority", "notes", "done", "deep_link",
        ])
        XCTAssertEqual(try decoder.decode([ICloudReminderItem].self, from: remData), [reminder])

        let writeResult = ICloudReminderWriteResult(
            id: "REM-1",
            title: "Check in",
            list: "Reminders",
            done: true,
            changed: true,
            deepLink: "x-apple-reminderkit://REMCDReminder/REM-1"
        )
        let writeData = try encoder.encode(writeResult)
        let writeObj = try XCTUnwrap(JSONSerialization.jsonObject(with: writeData) as? [String: Any])
        XCTAssertEqual(Set(writeObj.keys), ["id", "title", "list", "done", "changed", "deep_link"])
        XCTAssertEqual(try decoder.decode(ICloudReminderWriteResult.self, from: writeData), writeResult)

        // Calendar event unified schema
        let calEvent = ICloudCalendarEvent(
            id: "EVT-1",
            calendarID: "CAL-1",
            calendar: "Work",
            title: "Sync",
            start: "2026-12-26T14:00:00Z",
            end: "2026-12-26T14:45:00Z",
            allDay: false,
            location: "Room 4",
            notes: nil,
            recurring: false,
            deepLink: "ical://ekevent/EVT-1"
        )
        let calData = try encoder.encode([calEvent])
        let calArr = try XCTUnwrap(JSONSerialization.jsonObject(with: calData) as? [[String: Any]])
        XCTAssertEqual(Set(calArr[0].keys), [
            "id", "calendar_id", "calendar", "title", "start", "end", "all_day", "location", "recurring", "deep_link",
        ])

        // Argument parser accepts flags at any position & rejects unsupported flags cleanly
        let parsed = ICloudParsedArgs.parse(["--quiet", "mail", "list", "--unread", "--limit", "10"])
        XCTAssertEqual(parsed.positionals, ["mail", "list"])
        XCTAssertTrue(parsed.flags.contains("--quiet"))
        XCTAssertTrue(parsed.flags.contains("--unread"))
        XCTAssertEqual(parsed.intOption("--limit", default: 15), 10)
        XCTAssertNoThrow(try parsed.validateAllowed(flags: ["--unread"], options: ["--mailbox", "--limit"], command: "mail list", helpCommand: "icloud mail --help"))

        let badParsed = ICloudParsedArgs.parse(["mail", "list", "--bogus"])
        XCTAssertThrowsError(try badParsed.validateAllowed(flags: ["--unread"], options: ["--mailbox", "--limit"], command: "mail list", helpCommand: "icloud mail --help"))

        // Date parser supports ISO-8601, YYYY-MM-DD, DAY HH:MM, and relative days
        XCTAssertNotNil(ICloudDateParser.parseWhen("2026-12-26T14:00:00Z"))
        XCTAssertEqual(ICloudDateParser.parseWhen("2026-12-26")?.isAllDay, true)
        XCTAssertEqual(ICloudDateParser.parseWhen("2026-12-26 09:30")?.isAllDay, false)
        XCTAssertEqual(ICloudDateParser.parseWhen("tomorrow")?.isAllDay, true)
        XCTAssertEqual(ICloudDateParser.parseWhen("tomorrow 09:00")?.isAllDay, false)

        // All-day EventKit inclusive <-> canonical exclusive end conversion stays consistent across dry-run and save
        var utcCal = Calendar(identifier: .gregorian)
        utcCal.timeZone = TimeZone(secondsFromGMT: 0)!
        let startDec26 = try XCTUnwrap(ICloudDateParser.parseDay("2026-12-26", calendar: utcCal))
        let oneDay = ICloudDateParser.resolveAllDayBounds(start: startDec26, exclusiveEnd: nil, calendar: utcCal)
        XCTAssertEqual(ICloudDateParser.formatDateOnly(oneDay.exclusiveEnd, calendar: utcCal), "2026-12-27")
        XCTAssertEqual(ICloudDateParser.formatDateOnly(oneDay.eventKitInclusiveEnd, calendar: utcCal), "2026-12-26")
        XCTAssertEqual(
            ICloudDateParser.formatDateOnly(
                ICloudDateParser.exclusiveAllDayEnd(fromEventKitEnd: oneDay.eventKitInclusiveEnd, calendar: utcCal),
                calendar: utcCal
            ),
            "2026-12-27"
        )

        let endDec28 = try XCTUnwrap(ICloudDateParser.parseDay("2026-12-28", calendar: utcCal))
        let twoDay = ICloudDateParser.resolveAllDayBounds(start: startDec26, exclusiveEnd: endDec28, calendar: utcCal)
        XCTAssertEqual(ICloudDateParser.formatDateOnly(twoDay.exclusiveEnd, calendar: utcCal), "2026-12-28")
        XCTAssertEqual(ICloudDateParser.formatDateOnly(twoDay.eventKitInclusiveEnd, calendar: utcCal), "2026-12-27")
        XCTAssertEqual(
            ICloudDateParser.formatDateOnly(
                ICloudDateParser.exclusiveAllDayEnd(fromEventKitEnd: twoDay.eventKitInclusiveEnd, calendar: utcCal),
                calendar: utcCal
            ),
            "2026-12-28"
        )
    }

    // MARK: - Minimal CLI Surface Guardrails

    func testSpotlightLegacyGhostAppleAndUnofficialThirdPartyCLIsAreRemoved() throws {
        let macRoot = URL(fileURLWithPath: #filePath)
            .deletingLastPathComponent() // GhostMacTests
            .deletingLastPathComponent() // Tests
            .deletingLastPathComponent() // packages/mac
        let repoRoot = macRoot
            .deletingLastPathComponent() // packages
            .deletingLastPathComponent() // repo root

        // Superseded Sources/GhostApple directory must be deleted.
        let legacyDir = macRoot.appendingPathComponent("Sources/GhostApple")
        XCTAssertFalse(FileManager.default.fileExists(atPath: legacyDir.path))

        // Doctor allowlist keeps core + built-in + official optional CLIs and bans unofficial 3rd-party wrappers.
        XCTAssertEqual(AppleDoctorCatalog.checkedTools, [
            "ghostd", "for-youd", "litert-lm", "shortcuts", "mdfind", "gwscli", "gh", "hey",
        ])
        for banned in ["imsg", "remindctl", "memo", "intents-mcp"] {
            XCTAssertFalse(AppleDoctorCatalog.checkedTools.contains(banned))
        }

        // Verify zero banned CLI, spotlight, or legacy binary references and zero shell-pipe install commands across CLI + docs.
        let checkedFiles = [
            macRoot.appendingPathComponent("Package.swift"),
            macRoot.appendingPathComponent("Sources/icloud/ICloudCLI.swift"),
            macRoot.appendingPathComponent("Sources/icloud/AppleDoctor.swift"),
            macRoot.appendingPathComponent("skills/macos/SKILL.md"),
            macRoot.appendingPathComponent("README.md"),
            repoRoot.appendingPathComponent("docs/macos.md"),
        ]
        let bannedPatterns = [
            #"\bimsg\b"#,
            #"\bremindctl\b"#,
            #"\bmemo\b"#,
            #"intents-mcp"#,
            #"ghost-apple"#,
            #"GhostApple"#,
            #"AppleSpotlightBridge"#,
            #"\|[ \t]+(sudo[ \t]+)?(ba|z)?sh([ \t]|`|$)"#,
        ]

        for fileURL in checkedFiles {
            let content = try String(contentsOf: fileURL, encoding: .utf8)
            let range = NSRange(content.startIndex..<content.endIndex, in: content)
            for pattern in bannedPatterns {
                let regex = try NSRegularExpression(pattern: pattern, options: [.anchorsMatchLines])
                XCTAssertNil(
                    regex.firstMatch(in: content, options: [], range: range),
                    "Forbidden pattern \(pattern) matched in \(fileURL.path)"
                )
            }
        }
    }
}
