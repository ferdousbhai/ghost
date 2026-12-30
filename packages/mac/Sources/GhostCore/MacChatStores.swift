import CommonCrypto
import Foundation
import Security
import SQLite3

private let sqliteTransient = unsafeBitCast(-1, to: sqlite3_destructor_type.self)

/// An app's chats as it keeps them on this Mac, read and never written.
public protocol MacChatStore {
    func listChats(limit: Int) throws -> [AppleMessageChat]
    /// Newest first; `before` is the id of a message already read.
    func readHistory(chat: String, limit: Int, before: Int64?) throws -> [AppleMessageItem]
    func searchMessages(query: String, chat: String?, limit: Int) throws -> [AppleMessageItem]
}

extension AppleMessagesStore: MacChatStore {}

/// The apps `icloud` reads chats of.
public enum MacChatApp: String, CaseIterable, Sendable {
    case messages
    case whatsapp
    case signal

    public var title: String {
        switch self {
        case .messages: return "Messages"
        case .whatsapp: return "WhatsApp"
        case .signal: return "Signal"
        }
    }

    public func databaseURL(homeDirectory: URL = FileManager.default.homeDirectoryForCurrentUser) -> URL {
        switch self {
        case .messages: return AppleMessagesStore.defaultDatabaseURL(homeDirectory: homeDirectory)
        case .whatsapp: return WhatsAppStore.defaultDatabaseURL(homeDirectory: homeDirectory)
        case .signal: return SignalStore.defaultFolder(homeDirectory: homeDirectory).appendingPathComponent("sql/db.sqlite")
        }
    }

    public func store() -> any MacChatStore {
        switch self {
        case .messages: return AppleMessagesStore.discoverDefault()
        case .whatsapp: return WhatsAppStore(databaseURL: databaseURL())
        case .signal: return SignalStore(folder: SignalStore.defaultFolder())
        }
    }

    public func deepLink(chatIdentifier: String) -> URL? {
        switch self {
        case .messages: return MacDeepLink.messages(chatIdentifier: chatIdentifier)
        case .whatsapp: return MacDeepLink.whatsapp(chatIdentifier: chatIdentifier)
        case .signal: return MacDeepLink.signal(chatIdentifier: chatIdentifier)
        }
    }

    public func error(from error: AppleStoreError) -> ICloudCLIError {
        if self != .messages {
            switch error {
            case .databaseNotFound(let path):
                return .notFound(
                    message: "\(title) has no database at \(path). Is \(title) for Mac installed and linked?",
                    hint: "Without Full Disk Access it can look missing too. Try: icloud doctor"
                )
            case .databaseOpenFailed(let detail):
                return .fdaRequired(app: title, detail: detail)
            default:
                break
            }
        }
        return ICloudCLIError.fromStoreError(error, app: title, listCommand: "icloud \(rawValue) chats --limit 15")
    }
}

extension ReadOnlySQLite {
    /// Runs `sql` and hands each row to `row`, which answers false to stop.
    static func each(_ db: OpaquePointer, _ sql: String, _ binds: [String] = [], _ row: (OpaquePointer) -> Bool) throws {
        var prepared: OpaquePointer?
        guard sqlite3_prepare_v2(db, sql, -1, &prepared, nil) == SQLITE_OK, let stmt = prepared else {
            throw AppleStoreError.queryFailed(String(cString: sqlite3_errmsg(db)))
        }
        defer { sqlite3_finalize(stmt) }
        for (i, bind) in binds.enumerated() {
            sqlite3_bind_text(stmt, Int32(i + 1), bind, -1, sqliteTransient)
        }
        while true {
            switch sqlite3_step(stmt) {
            case SQLITE_ROW:
                if !row(stmt) { return }
            case SQLITE_DONE:
                return
            default:
                throw AppleStoreError.queryFailed(String(cString: sqlite3_errmsg(db)))
            }
        }
    }

    static func exists(_ db: OpaquePointer, _ sql: String, _ binds: [String] = []) throws -> Bool {
        var found = false
        try each(db, sql, binds) { _ in
            found = true
            return false
        }
        return found
    }
}

private func clean(_ text: String?) -> String? {
    // Names carry marks for the direction of writing.
    let marks = CharacterSet(charactersIn: "\u{200E}\u{200F}\u{202A}\u{202B}\u{202C}\u{202D}\u{202E}\u{2066}\u{2067}\u{2068}\u{2069}")
    let kept = text?.trimmingCharacters(in: CharacterSet.whitespacesAndNewlines.union(marks))
    return kept?.isEmpty == false ? kept : nil
}

private func capped(_ limit: Int) -> Int { max(1, min(limit, 200)) }

// MARK: - WhatsApp

/// WhatsApp for Mac: a Core Data store in the clear, in the app's group container.
public struct WhatsAppStore: MacChatStore, Sendable {
    public let databaseURL: URL

    public init(databaseURL: URL) {
        self.databaseURL = databaseURL
    }

    public static func defaultDatabaseURL(homeDirectory: URL) -> URL {
        homeDirectory.appendingPathComponent("Library/Group Containers/group.net.whatsapp.WhatsApp.shared/ChatStorage.sqlite")
    }

    /// Not messages: 6 and 10 are notices, 14 is a reaction.
    private static let isMessage = "COALESCE(m.ZMESSAGETYPE, 0) NOT IN (6, 10, 14)"
    /// Neither deleted chats nor status updates and channels.
    private static let isChat = """
    COALESCE(c.ZREMOVED, 0) = 0 AND COALESCE(c.ZSESSIONTYPE, 0) != 3 AND c.ZCONTACTJID IS NOT NULL
    AND c.ZCONTACTJID NOT LIKE '%@broadcast' AND c.ZCONTACTJID NOT LIKE '%@status' AND c.ZCONTACTJID NOT LIKE '%@newsletter'
    """

    public func listChats(limit: Int) throws -> [AppleMessageChat] {
        let db = try ReadOnlySQLite.open(at: databaseURL)
        defer { sqlite3_close(db) }
        let names = contactNames(db)
        var chats: [AppleMessageChat] = []
        try ReadOnlySQLite.each(db, """
        SELECT c.Z_PK, c.ZCONTACTJID, c.ZPARTNERNAME, COALESCE(c.ZUNREADCOUNT, 0),
               (SELECT m.Z_PK FROM ZWAMESSAGE m WHERE m.ZCHATSESSION = c.Z_PK AND \(Self.isMessage)
                ORDER BY m.ZMESSAGEDATE DESC, m.Z_PK DESC LIMIT 1) AS last
        FROM ZWACHATSESSION c
        WHERE \(Self.isChat)
        ORDER BY COALESCE((SELECT m.ZMESSAGEDATE FROM ZWAMESSAGE m WHERE m.Z_PK = last), c.ZLASTMESSAGEDATE, 0) DESC, c.Z_PK DESC
        LIMIT \(capped(limit))
        """) { row in
            let pk = sqlite3_column_int64(row, 0)
            let jid = ReadOnlySQLite.text(row, column: 1) ?? ""
            let isGroup = jid.hasSuffix("@g.us")
            let last = ReadOnlySQLite.int64(row, column: 4).flatMap { id in
                try? messages(db, names: names, where: "m.Z_PK = \(id)", limit: 1).first
            }
            let name = clean(ReadOnlySQLite.text(row, column: 2)) ?? names[jid] ?? Self.number(jid)
            chats.append(AppleMessageChat(
                rowID: pk,
                guid: jid,
                chatIdentifier: jid,
                displayName: name,
                serviceName: "WhatsApp",
                isGroup: isGroup,
                participants: isGroup ? members(db, chat: pk, names: names) : [name],
                lastMessageText: last?.text,
                lastMessageAtMs: last?.sentAtMs,
                lastMessageFromMe: last?.isFromMe ?? false,
                unreadCount: abs(Int(sqlite3_column_int64(row, 3))), // -1: marked unread by hand
                deepLink: MacDeepLink.whatsapp(chatIdentifier: jid)?.absoluteString
            ))
            return true
        }
        return chats
    }

    public func readHistory(chat: String, limit: Int, before: Int64?) throws -> [AppleMessageItem] {
        let db = try ReadOnlySQLite.open(at: databaseURL)
        defer { sqlite3_close(db) }
        var scope = "m.ZCHATSESSION = \(try resolveChat(db, chat))"
        if let before {
            guard try ReadOnlySQLite.exists(db, "SELECT 1 FROM ZWAMESSAGE m WHERE m.Z_PK = \(before) AND \(scope)") else {
                throw AppleStoreError.notFound("No WhatsApp message \(before) in this chat.")
            }
            scope += " AND (m.ZMESSAGEDATE, m.Z_PK) < (SELECT ZMESSAGEDATE, Z_PK FROM ZWAMESSAGE WHERE Z_PK = \(before))"
        }
        return try messages(db, names: contactNames(db), where: scope, limit: capped(limit))
    }

    public func searchMessages(query: String, chat: String?, limit: Int) throws -> [AppleMessageItem] {
        let db = try ReadOnlySQLite.open(at: databaseURL)
        defer { sqlite3_close(db) }
        let scope = try chat.map { "m.ZCHATSESSION = \(try resolveChat(db, $0))" } ?? Self.isChat
        return try messages(db, names: contactNames(db), where: scope, limit: capped(limit), matching: query)
    }

    /// A chat by its JID, by a phone number with its country code, or by its row.
    private func resolveChat(_ db: OpaquePointer, _ chat: String) throws -> Int64 {
        let wanted = chat.trimmingCharacters(in: .whitespacesAndNewlines)
        let digits = wanted.filter { ("0"..."9").contains($0) }
        var found: Int64?
        try ReadOnlySQLite.each(
            db, "SELECT Z_PK FROM ZWACHATSESSION WHERE ZCONTACTJID IN (?1, ?2) OR CAST(Z_PK AS TEXT) = ?1 ORDER BY ZLASTMESSAGEDATE DESC LIMIT 1",
            [wanted, wanted.hasPrefix("+") ? digits + "@s.whatsapp.net" : wanted]
        ) { row in
            found = sqlite3_column_int64(row, 0)
            return false
        }
        guard let found else { throw AppleStoreError.notFound("WhatsApp chat not found: \(wanted)") }
        return found
    }

    private func messages(
        _ db: OpaquePointer, names: [String: String], where scope: String, limit: Int, matching needle: String? = nil
    ) throws -> [AppleMessageItem] {
        var items: [AppleMessageItem] = []
        try ReadOnlySQLite.each(db, """
        SELECT m.Z_PK, m.ZSTANZAID, m.ZTEXT, COALESCE(m.ZMESSAGETYPE, 0), m.ZMESSAGEDATE, COALESCE(m.ZISFROMME, 0),
               m.ZFROMJID, m.ZPUSHNAME, g.ZMEMBERJID, g.ZCONTACTNAME, g.ZFIRSTNAME, i.ZTITLE, c.Z_PK, c.ZCONTACTJID, c.ZPARTNERNAME
        FROM ZWAMESSAGE m
        JOIN ZWACHATSESSION c ON c.Z_PK = m.ZCHATSESSION
        LEFT JOIN ZWAGROUPMEMBER g ON g.Z_PK = m.ZGROUPMEMBER
        LEFT JOIN ZWAMEDIAITEM i ON i.Z_PK = m.ZMEDIAITEM
        WHERE \(Self.isMessage) AND \(scope)
        ORDER BY m.ZMESSAGEDATE DESC, m.Z_PK DESC
        """) { row in
            let kind = Self.kind(sqlite3_column_int64(row, 3))
            let words = clean(ReadOnlySQLite.text(row, column: 2)) ?? clean(ReadOnlySQLite.text(row, column: 11))
            let text = [kind, words].compactMap { $0 }.joined(separator: " ")
            guard !text.isEmpty else { return true }
            if let needle, text.range(of: needle, options: .caseInsensitive) == nil { return true }
            let pk = sqlite3_column_int64(row, 0)
            let mine = sqlite3_column_int64(row, 5) != 0
            let jid = ReadOnlySQLite.text(row, column: 13) ?? ""
            let sender: String
            if mine {
                sender = "me"
            } else if jid.hasSuffix("@g.us") {
                let member = ReadOnlySQLite.text(row, column: 8) ?? ReadOnlySQLite.text(row, column: 6) ?? jid
                sender = clean(ReadOnlySQLite.text(row, column: 9)) ?? names[member] ?? clean(ReadOnlySQLite.text(row, column: 10))
                    ?? clean(ReadOnlySQLite.text(row, column: 7)) ?? Self.number(member)
            } else {
                sender = clean(ReadOnlySQLite.text(row, column: 14)) ?? names[jid] ?? Self.number(jid)
            }
            items.append(AppleMessageItem(
                rowID: pk,
                guid: ReadOnlySQLite.text(row, column: 1) ?? String(pk),
                chatRowID: sqlite3_column_int64(row, 12),
                chatGUID: jid,
                chatIdentifier: jid,
                sender: sender,
                isFromMe: mine,
                isRead: true, // the store counts unread per chat, not per message
                sentAtMs: ReadOnlySQLite.double(row, column: 4).map { Int64(($0 + AppleMessagesStore.appleEpochOffsetSeconds) * 1000) },
                serviceName: "WhatsApp",
                text: text,
                deepLink: MacDeepLink.whatsapp(chatIdentifier: jid)?.absoluteString
            ))
            return items.count < limit
        }
        return items
    }

    private static func kind(_ type: Int64) -> String? {
        switch type {
        case 0, 7: return nil
        case 1: return "[photo]"
        case 2: return "[video]"
        case 3: return "[voice message]"
        case 4: return "[contact]"
        case 5: return "[location]"
        case 8: return "[document]"
        case 11: return "[GIF]"
        case 15: return "[sticker]"
        default: return nil
        }
    }

    private func members(_ db: OpaquePointer, chat: Int64, names: [String: String]) -> [String] {
        var list: [String] = []
        try? ReadOnlySQLite.each(
            db, "SELECT ZMEMBERJID, ZCONTACTNAME, ZFIRSTNAME FROM ZWAGROUPMEMBER WHERE ZCHATSESSION = \(chat) AND ZMEMBERJID IS NOT NULL ORDER BY Z_PK"
        ) { row in
            let jid = ReadOnlySQLite.text(row, column: 0) ?? ""
            let name = clean(ReadOnlySQLite.text(row, column: 1)) ?? names[jid] ?? clean(ReadOnlySQLite.text(row, column: 2)) ?? Self.number(jid)
            if !list.contains(name) { list.append(name) }
            return true
        }
        return list
    }

    /// Names by JID: the address book's, else what people call themselves.
    private func contactNames(_ db: OpaquePointer) -> [String: String] {
        var names: [String: String] = [:]
        try? ReadOnlySQLite.each(db, "SELECT ZJID, ZPUSHNAME FROM ZWAPROFILEPUSHNAME") { row in
            if let jid = ReadOnlySQLite.text(row, column: 0), let name = clean(ReadOnlySQLite.text(row, column: 1)) {
                names[jid] = name
            }
            return true
        }
        let book = databaseURL.deletingLastPathComponent().appendingPathComponent("ContactsV2.sqlite")
        guard let contacts = try? ReadOnlySQLite.open(at: book) else { return names }
        defer { sqlite3_close(contacts) }
        let hasLID = ReadOnlySQLite.columnNames(contacts, table: "ZWAADDRESSBOOKCONTACT").contains("zlid")
        try? ReadOnlySQLite.each(contacts, "SELECT ZWHATSAPPID, ZFULLNAME, \(hasLID ? "ZLID" : "NULL") FROM ZWAADDRESSBOOKCONTACT") { row in
            guard let name = clean(ReadOnlySQLite.text(row, column: 1)) else { return true }
            if let jid = ReadOnlySQLite.text(row, column: 0) { names[jid] = name }
            if let lid = ReadOnlySQLite.text(row, column: 2) { names[lid.hasSuffix("@lid") ? lid : lid + "@lid"] = name }
            return true
        }
        return names
    }

    static func number(_ jid: String) -> String {
        guard jid.hasSuffix("@s.whatsapp.net"), let user = jid.split(separator: "@").first else { return jid }
        return "+" + user
    }
}

// MARK: - Signal

/// Signal Desktop: a SQLCipher database whose key is sealed with a password in the owner's Keychain. macOS asks the
/// owner before it hands that password to `icloud`.
public struct SignalStore: MacChatStore {
    private let folder: URL
    private let password: () throws -> Data

    public init(folder: URL, password: @escaping () throws -> Data = SignalStore.keychainPassword) {
        self.folder = folder
        self.password = password
    }

    public static func defaultFolder(homeDirectory: URL = FileManager.default.homeDirectoryForCurrentUser) -> URL {
        homeDirectory.appendingPathComponent("Library/Application Support/Signal", isDirectory: true)
    }

    public static func keychainPassword() throws -> Data {
        let query: [CFString: Any] = [
            kSecClass: kSecClassGenericPassword,
            kSecAttrService: "Signal Safe Storage",
            kSecReturnData: true,
            kSecMatchLimit: kSecMatchLimitOne,
        ]
        var found: CFTypeRef?
        let status = SecItemCopyMatching(query as CFDictionary, &found)
        guard status == errSecSuccess, let data = found as? Data else {
            if status == errSecItemNotFound {
                throw AppleStoreError.keyUnavailable("The Keychain has no key of Signal's.")
            }
            throw AppleStoreError.keyUnavailable("macOS did not give Signal's key (status \(status)). The owner has to allow it when macOS asks.")
        }
        return data
    }

    /// The database's key out of Signal's `config.json`, where it is AES-128-CBC under a key made from the password.
    func databaseKey() throws -> [UInt8] {
        struct Config: Decodable {
            let encryptedKey: String?
            let key: String?
        }
        let url = folder.appendingPathComponent("config.json")
        guard let data = try? Data(contentsOf: url) else {
            throw AppleStoreError.databaseNotFound(url.path)
        }
        let config = try? JSONDecoder().decode(Config.self, from: data)
        var hex = config?.key // versions before 2024
        if let sealed = config?.encryptedKey {
            guard let bytes = Self.bytes(hex: sealed), bytes.starts(with: Array("v10".utf8)) else {
                throw AppleStoreError.keyUnavailable("Signal keeps its key in a way this version does not know.")
            }
            let key = try PageCipher.pbkdf2(
                password: [UInt8](try password()), salt: Array("saltysalt".utf8), rounds: 1003,
                algorithm: CCPseudoRandomAlgorithm(kCCPRFHmacAlgSHA1), length: kCCKeySizeAES128
            )
            let plain = try PageCipher.aes(
                CCOperation(kCCDecrypt), Array(bytes.dropFirst(3)), key: key, iv: [UInt8](repeating: 0x20, count: 16), options: kCCOptionPKCS7Padding
            )
            hex = String(decoding: plain, as: UTF8.self)
        }
        guard let hex, let key = Self.bytes(hex: hex), key.count == 32 else {
            throw AppleStoreError.keyUnavailable("Signal's key can't be read.")
        }
        return key
    }

    static func bytes(hex: String) -> [UInt8]? {
        let digits = Array(hex.utf8)
        guard digits.count % 2 == 0 else { return nil }
        var out: [UInt8] = []
        for i in stride(from: 0, to: digits.count, by: 2) {
            guard let byte = UInt8(String(decoding: digits[i..<(i + 2)], as: UTF8.self), radix: 16) else { return nil }
            out.append(byte)
        }
        return out
    }

    private func open() throws -> OpaquePointer {
        let url = folder.appendingPathComponent("sql/db.sqlite")
        guard FileManager.default.fileExists(atPath: url.path) else {
            throw AppleStoreError.databaseNotFound(url.path)
        }
        return try SQLCipherReader.open(at: url, key: try databaseKey())
    }

    /// Names of everyone in the database, by the id of the conversation and by the account's.
    private func names(_ db: OpaquePointer) throws -> [String: String] {
        var people: [String: String] = [:]
        try ReadOnlySQLite.each(db, "SELECT id, \(Self.nameSQL), c.serviceId FROM conversations c") { row in
            for key in [ReadOnlySQLite.text(row, column: 0), ReadOnlySQLite.text(row, column: 2)].compactMap({ $0 }) {
                people[key] = clean(ReadOnlySQLite.text(row, column: 1))
            }
            return true
        }
        return people
    }

    private static let nameSQL = "COALESCE(NULLIF(c.name, ''), NULLIF(c.profileFullName, ''), NULLIF(c.profileName, ''), c.e164, c.id)"
    private static let isMessage = "m.type IN ('incoming', 'outgoing')"

    public func listChats(limit: Int) throws -> [AppleMessageChat] {
        let db = try open()
        defer { sqlite3_close(db) }
        let people = try names(db)
        let hasMembers = ReadOnlySQLite.columnNames(db, table: "conversations").contains("members")
        var chats: [AppleMessageChat] = []
        try ReadOnlySQLite.each(db, """
        SELECT c.rowid, c.id, \(Self.nameSQL), c.type, c.e164, COALESCE(json_extract(c.json, '$.unreadCount'), 0), \(hasMembers ? "c.members" : "NULL"),
               (SELECT m.rowid FROM messages m WHERE m.conversationId = c.id AND \(Self.isMessage)
                ORDER BY m.received_at DESC, m.sent_at DESC, m.rowid DESC LIMIT 1)
        FROM conversations c
        WHERE c.active_at IS NOT NULL
        ORDER BY c.active_at DESC
        LIMIT \(capped(limit))
        """) { row in
            let id = ReadOnlySQLite.text(row, column: 1) ?? ""
            let name = clean(ReadOnlySQLite.text(row, column: 2)) ?? id
            let isGroup = ReadOnlySQLite.text(row, column: 3) == "group"
            let phone = ReadOnlySQLite.text(row, column: 4)
            let last = ReadOnlySQLite.int64(row, column: 7).flatMap { rowID in
                try? messages(db, people: people, where: "m.rowid = \(rowID)", limit: 1).first
            }
            let members = (ReadOnlySQLite.text(row, column: 6) ?? "").split(separator: " ").map { people[String($0)] ?? String($0) }
            chats.append(AppleMessageChat(
                rowID: sqlite3_column_int64(row, 0),
                guid: id,
                chatIdentifier: phone ?? id,
                displayName: name,
                serviceName: "Signal",
                isGroup: isGroup,
                participants: isGroup ? members : [name],
                lastMessageText: last?.text,
                lastMessageAtMs: last?.sentAtMs,
                lastMessageFromMe: last?.isFromMe ?? false,
                unreadCount: Int(sqlite3_column_int64(row, 5)),
                deepLink: phone.flatMap { MacDeepLink.signal(chatIdentifier: $0)?.absoluteString }
            ))
            return true
        }
        return chats
    }

    public func readHistory(chat: String, limit: Int, before: Int64?) throws -> [AppleMessageItem] {
        let db = try open()
        defer { sqlite3_close(db) }
        var scope = "c.rowid = \(try resolveChat(db, chat))"
        if let before {
            guard try ReadOnlySQLite.exists(
                db, "SELECT 1 FROM messages m JOIN conversations c ON c.id = m.conversationId WHERE m.rowid = \(before) AND \(scope)"
            ) else {
                throw AppleStoreError.notFound("No Signal message \(before) in this chat.")
            }
            scope += """
             AND (m.received_at, m.sent_at, m.rowid) < (SELECT received_at, sent_at, rowid FROM messages WHERE rowid = \(before))
            """
        }
        return try messages(db, people: try names(db), where: scope, limit: capped(limit))
    }

    public func searchMessages(query: String, chat: String?, limit: Int) throws -> [AppleMessageItem] {
        let db = try open()
        defer { sqlite3_close(db) }
        let scope = try chat.map { "c.rowid = \(try resolveChat(db, $0))" } ?? "1 = 1"
        return try messages(db, people: try names(db), where: scope, limit: capped(limit), matching: query)
    }

    /// A chat by its id, or by a phone number with its country code.
    private func resolveChat(_ db: OpaquePointer, _ chat: String) throws -> Int64 {
        let wanted = chat.trimmingCharacters(in: .whitespacesAndNewlines)
        var found: Int64?
        try ReadOnlySQLite.each(
            db, "SELECT rowid FROM conversations WHERE id = ?1 OR e164 = ?1 OR serviceId = ?1 OR groupId = ?1 ORDER BY active_at DESC LIMIT 1", [wanted]
        ) { row in
            found = sqlite3_column_int64(row, 0)
            return false
        }
        guard let found else { throw AppleStoreError.notFound("Signal chat not found: \(wanted)") }
        return found
    }

    private func messages(
        _ db: OpaquePointer, people: [String: String], where scope: String, limit: Int, matching needle: String? = nil
    ) throws -> [AppleMessageItem] {
        let columns = ReadOnlySQLite.columnNames(db, table: "messages")
        let flag = { (name: String) in columns.contains(name.lowercased()) ? "COALESCE(m.\(name), 0)" : "0" }
        var items: [AppleMessageItem] = []
        try ReadOnlySQLite.each(db, """
        SELECT m.rowid, m.id, m.type, m.body, m.sent_at, m.sourceServiceId, \(flag("isViewOnce")), \(flag("isErased")),
               \(flag("hasAttachments")), \(flag("readStatus")), c.rowid, c.id, c.e164
        FROM messages m JOIN conversations c ON c.id = m.conversationId
        WHERE \(Self.isMessage) AND \(scope)
        ORDER BY m.received_at DESC, m.sent_at DESC, m.rowid DESC
        """) { row in
            let words = clean(ReadOnlySQLite.text(row, column: 3))
            let text: String
            if sqlite3_column_int64(row, 6) != 0 {
                text = "[view-once media]"
            } else if sqlite3_column_int64(row, 7) != 0 {
                text = "[deleted message]"
            } else {
                text = [sqlite3_column_int64(row, 8) != 0 ? "[attachment]" : nil, words].compactMap { $0 }.joined(separator: " ")
            }
            guard !text.isEmpty else { return true }
            if let needle, text.range(of: needle, options: .caseInsensitive) == nil { return true }
            let rowID = sqlite3_column_int64(row, 0)
            let mine = ReadOnlySQLite.text(row, column: 2) == "outgoing"
            let chat = ReadOnlySQLite.text(row, column: 11) ?? ""
            let phone = ReadOnlySQLite.text(row, column: 12)
            let from = people[ReadOnlySQLite.text(row, column: 5) ?? ""] ?? people[chat]
            items.append(AppleMessageItem(
                rowID: rowID,
                guid: ReadOnlySQLite.text(row, column: 1) ?? String(rowID),
                chatRowID: sqlite3_column_int64(row, 10),
                chatGUID: chat,
                chatIdentifier: phone ?? chat,
                sender: mine ? "me" : (from ?? "Unknown"),
                isFromMe: mine,
                isRead: mine || sqlite3_column_int64(row, 9) != 1, // 1 is unread
                sentAtMs: ReadOnlySQLite.int64(row, column: 4),
                serviceName: "Signal",
                text: text,
                deepLink: phone.flatMap { MacDeepLink.signal(chatIdentifier: $0)?.absoluteString }
            ))
            return items.count < limit
        }
        return items
    }
}
