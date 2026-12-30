import CommonCrypto
import Foundation
import SQLite3

/// Reads a SQLCipher 4 database, as Signal Desktop keeps its messages in, into memory with the system's own crypto.
/// Nothing decrypted touches the disk, and the database is never written.
///
/// Every 4096-byte page is AES-256-CBC, with its IV (16 bytes) and an HMAC-SHA512 (64) at its end. The first page starts
/// with the salt, in the clear, where SQLite has its magic. Newer pages are in the write-ahead log beside the file.
enum SQLCipherReader {
    static let pageSize = 4096
    static let contentEnd = 4016
    static let hmacStart = 4032
    static let magic = [UInt8]("SQLite format 3\0".utf8)

    /// Opens the database at `url` with its raw 32-byte `key`. The caller closes it.
    static func open(at url: URL, key: [UInt8]) throws -> OpaquePointer {
        for _ in 0..<3 {
            if let plain = try snapshot(at: url, key: key) {
                return try open(plain)
            }
            usleep(100_000)
        }
        throw AppleStoreError.queryFailed("\(url.lastPathComponent) is being written right now. Try again in a moment.")
    }

    /// The database as it stands, decrypted; nil when it changed under the reading.
    static func snapshot(at url: URL, key: [UInt8]) throws -> [UInt8]? {
        let walURL = URL(fileURLWithPath: url.path + "-wal")
        let before = try stamp(url)
        let file: Data
        do {
            file = try Data(contentsOf: url)
        } catch {
            throw AppleStoreError.databaseOpenFailed("\(url.path): \(error.localizedDescription)")
        }
        let wal = [UInt8]((try? Data(contentsOf: walURL)) ?? Data())
        guard try stamp(url) == before else { return nil }
        let db = [UInt8](file)
        guard db.count >= pageSize else {
            throw AppleStoreError.databaseOpenFailed("\(url.path) is empty.")
        }
        let cipher = try PageCipher(key: key, salt: Array(db[0..<16]))
        guard cipher.isIntact(db[0..<pageSize], number: 1) else {
            throw AppleStoreError.keyUnavailable("The key does not open \(url.lastPathComponent).")
        }
        return decrypt(db: db, wal: wal, with: cipher)
    }

    private static func stamp(_ url: URL) throws -> [Int64] {
        var st = stat()
        guard stat(url.path, &st) == 0 else {
            throw AppleStoreError.databaseNotFound(url.path)
        }
        return [Int64(st.st_size), Int64(st.st_mtimespec.tv_sec), Int64(st.st_mtimespec.tv_nsec), Int64(st.st_ino)]
    }

    private static func decrypt(db: [UInt8], wal: [UInt8], with cipher: PageCipher) -> [UInt8]? {
        let pages = db.count / pageSize
        var plain = [UInt8](repeating: 0, count: pages * pageSize)
        for i in 0..<pages {
            let page = db[(i * pageSize)..<((i + 1) * pageSize)]
            guard cipher.isIntact(page, number: UInt32(i + 1)), cipher.open(page, number: UInt32(i + 1), into: &plain, at: i * pageSize) else {
                return nil
            }
        }

        // The log: a header of 32 bytes, then frames of 24 bytes and a page. A frame belongs to it when it carries the
        // header's salts, and counts once one after it, or it itself, ends a transaction (its second number is then the
        // size of the database in pages).
        let frameSize = 24 + pageSize
        var pending: [UInt32: Int] = [:]
        var at = 32
        while at + frameSize <= wal.count {
            let number = bigEndian(wal, at)
            guard number > 0, wal[(at + 8)..<(at + 16)] == wal[16..<24] else { break }
            guard cipher.isIntact(wal[(at + 24)..<(at + frameSize)], number: number) else { break }
            pending[number] = at + 24
            let size = Int(bigEndian(wal, at + 4))
            if size > 0 {
                // No page of a transaction is past its end, nor is one that was never written.
                guard size <= pages + wal.count / frameSize else { return nil }
                if plain.count < size * pageSize {
                    plain.append(contentsOf: [UInt8](repeating: 0, count: size * pageSize - plain.count))
                } else {
                    plain.removeLast(plain.count - size * pageSize)
                }
                for (number, start) in pending where Int(number) <= size {
                    guard cipher.open(wal[start..<(start + pageSize)], number: number, into: &plain, at: (Int(number) - 1) * pageSize) else {
                        return nil
                    }
                }
                pending.removeAll()
            }
            at += frameSize
        }

        // What is in memory has no log beside it.
        plain[18] = 1
        plain[19] = 1
        return plain
    }

    private static func bigEndian(_ bytes: [UInt8], _ at: Int) -> UInt32 {
        bytes[at..<(at + 4)].reduce(0) { $0 << 8 | UInt32($1) }
    }

    private static func open(_ plain: [UInt8]) throws -> OpaquePointer {
        var opened: OpaquePointer?
        guard sqlite3_open(":memory:", &opened) == SQLITE_OK, let db = opened else {
            sqlite3_close(opened)
            throw AppleStoreError.databaseOpenFailed("no memory for the database")
        }
        let count = plain.count
        guard let raw = sqlite3_malloc64(sqlite3_uint64(count)) else {
            sqlite3_close(db)
            throw AppleStoreError.databaseOpenFailed("no memory for the database")
        }
        let memory = raw.assumingMemoryBound(to: UInt8.self)
        plain.withUnsafeBufferPointer { memory.update(from: $0.baseAddress!, count: count) }
        // SQLite frees the memory, also when this fails.
        let flags = UInt32(SQLITE_DESERIALIZE_FREEONCLOSE) | UInt32(SQLITE_DESERIALIZE_READONLY)
        guard sqlite3_deserialize(db, "main", memory, sqlite3_int64(count), sqlite3_int64(count), flags) == SQLITE_OK else {
            let message = String(cString: sqlite3_errmsg(db))
            sqlite3_close(db)
            throw AppleStoreError.databaseOpenFailed(message)
        }
        return db
    }
}

struct PageCipher {
    private let key: [UInt8]
    private let hmacKey: [UInt8]

    init(key: [UInt8], salt: [UInt8]) throws {
        self.key = key
        hmacKey = try Self.pbkdf2(password: key, salt: salt.map { $0 ^ 0x3A }, rounds: 2, algorithm: CCPseudoRandomAlgorithm(kCCPRFHmacAlgSHA512), length: 32)
    }

    static func pbkdf2(password: [UInt8], salt: [UInt8], rounds: UInt32, algorithm: CCPseudoRandomAlgorithm, length: Int) throws -> [UInt8] {
        var out = [UInt8](repeating: 0, count: length)
        let rc = password.withUnsafeBytes { pass in
            CCKeyDerivationPBKDF(
                CCPBKDFAlgorithm(kCCPBKDF2),
                pass.bindMemory(to: CChar.self).baseAddress, password.count,
                salt, salt.count,
                algorithm, rounds,
                &out, length
            )
        }
        guard rc == Int32(kCCSuccess) else {
            throw AppleStoreError.keyUnavailable("The key could not be derived.")
        }
        return out
    }

    func hmac(_ page: ArraySlice<UInt8>, number: UInt32) -> [UInt8] {
        let start = page.startIndex + (number == 1 ? 16 : 0)
        var message = Array(page[start..<(page.startIndex + SQLCipherReader.hmacStart)])
        withUnsafeBytes(of: number.littleEndian) { message.append(contentsOf: $0) }
        var out = [UInt8](repeating: 0, count: Int(CC_SHA512_DIGEST_LENGTH))
        CCHmac(CCHmacAlgorithm(kCCHmacAlgSHA512), hmacKey, hmacKey.count, message, message.count, &out)
        return out
    }

    func isIntact(_ page: ArraySlice<UInt8>, number: UInt32) -> Bool {
        let stored = page[(page.startIndex + SQLCipherReader.hmacStart)..<page.endIndex]
        return zip(hmac(page, number: number), stored).reduce(0) { $0 | ($1.0 ^ $1.1) } == 0
    }

    func open(_ page: ArraySlice<UInt8>, number: UInt32, into out: inout [UInt8], at offset: Int) -> Bool {
        let skip = number == 1 ? 16 : 0
        let start = page.startIndex
        let sealed = Array(page[(start + skip)..<(start + SQLCipherReader.contentEnd)])
        let iv = Array(page[(start + SQLCipherReader.contentEnd)..<(start + SQLCipherReader.hmacStart)])
        guard let plain = try? Self.aes(CCOperation(kCCDecrypt), sealed, key: key, iv: iv, options: 0) else { return false }
        if number == 1 {
            out.replaceSubrange(offset..<(offset + 16), with: SQLCipherReader.magic)
        }
        out.replaceSubrange((offset + skip)..<(offset + skip + plain.count), with: plain)
        return true
    }

    static func aes(_ operation: CCOperation, _ data: [UInt8], key: [UInt8], iv: [UInt8], options: Int) throws -> [UInt8] {
        var out = [UInt8](repeating: 0, count: data.count + kCCBlockSizeAES128)
        let capacity = out.count
        var moved = 0
        let rc = CCCrypt(
            operation, CCAlgorithm(kCCAlgorithmAES), CCOptions(options),
            key, key.count, iv,
            data, data.count,
            &out, capacity, &moved
        )
        guard rc == CCCryptorStatus(kCCSuccess) else {
            throw AppleStoreError.keyUnavailable("The key could not be used.")
        }
        return Array(out[0..<moved])
    }
}
