import CoreFoundation
import Darwin
import Foundation

public enum GhostConfigError: Error, LocalizedError, Equatable, Sendable {
    case invalidPort(String)
    case invalidConfig(String)
    case invalidRemoteAddress(String)
    case insecureTokenPermissions(String)
    case symlinkTokenRefused(String)
    case malformedToken(String)
    case unreadableToken(String)

    public var errorDescription: String? {
        switch self {
        case .invalidPort(let msg): return msg
        case .invalidConfig(let msg): return msg
        case .invalidRemoteAddress(let msg): return msg
        case .insecureTokenPermissions(let path):
            return "Token file \(path) must be readable only by its owner (mode 0600)."
        case .symlinkTokenRefused(let path):
            return "Token file \(path) must not be a symbolic link."
        case .malformedToken(let path):
            return "Token file \(path) is malformed; delete it and restart the daemon."
        case .unreadableToken(let msg):
            return msg
        }
    }
}

public struct GhostEndpoint: Equatable, Sendable {
    public let baseURL: URL
    public let unixSocketPath: String?
    public let tokenPath: URL?
    public let token: String?
    public let stateFileURL: URL
    public let remoteMachine: String?

    public init(
        baseURL: URL,
        unixSocketPath: String?,
        tokenPath: URL?,
        token: String?,
        stateFileURL: URL,
        remoteMachine: String?
    ) {
        self.baseURL = baseURL
        self.unixSocketPath = unixSocketPath
        self.tokenPath = tokenPath
        self.token = token
        self.stateFileURL = stateFileURL
        self.remoteMachine = remoteMachine
    }
}

public struct ForYouEndpoint: Equatable, Sendable {
    public let baseURL: URL
    public let tokenPath: URL
    public let token: String?

    public init(baseURL: URL, tokenPath: URL, token: String?) {
        self.baseURL = baseURL
        self.tokenPath = tokenPath
        self.token = token
    }
}

public enum GhostConfigResolver {
    public static let defaultGhostPort: UInt16 = 7717
    public static let defaultForYouPort: UInt16 = 7719

    public static func resolveGhost(
        environment: [String: String] = ProcessInfo.processInfo.environment,
        homeDirectory: URL = FileManager.default.homeDirectoryForCurrentUser
    ) throws -> GhostEndpoint {
        let configURL = ghostConfigURL(environment: environment, homeDirectory: homeDirectory)
        let configJSON = try readOptionalJSONObject(at: configURL)
        let stateURL = stateFileURL(environment: environment, homeDirectory: homeDirectory)

        // Check remote override ($GHOST_AT or config.json "ghost").
        let rawRemote: String?
        if let envAt = nonEmptyVar("GHOST_AT", in: environment) {
            rawRemote = (envAt == "local") ? nil : envAt
        } else if let fileGhost = configJSON?["ghost"] {
            guard let ghostStr = fileGhost as? String else {
                throw GhostConfigError.invalidConfig("\(configURL.path): \"ghost\" must be a string.")
            }
            rawRemote = ghostStr
        } else {
            rawRemote = nil
        }

        if let rawRemote {
            let parsed = try parseRemoteAddress(rawRemote)
            return GhostEndpoint(
                baseURL: parsed.url,
                unixSocketPath: nil,
                tokenPath: nil,
                token: nil,
                stateFileURL: stateURL,
                remoteMachine: parsed.machine
            )
        }

        let port = try resolvePort(
            envVar: "GHOSTD_PORT",
            configJSON: configJSON,
            configPath: configURL.path,
            defaultPort: defaultGhostPort,
            environment: environment
        )
        let tokenURL = ghostTokenURL(environment: environment, homeDirectory: homeDirectory)
        let token = try readAPIToken(at: tokenURL)
        let socketPath = unixSocketPath(port: port, environment: environment)

        guard let baseURL = URL(string: "http://127.0.0.1:\(port)") else {
            throw GhostConfigError.invalidPort("Invalid ghostd port: \(port)")
        }

        return GhostEndpoint(
            baseURL: baseURL,
            unixSocketPath: socketPath,
            tokenPath: tokenURL,
            token: token,
            stateFileURL: stateURL,
            remoteMachine: nil
        )
    }

    public static func resolveForYou(
        environment: [String: String] = ProcessInfo.processInfo.environment,
        homeDirectory: URL = FileManager.default.homeDirectoryForCurrentUser
    ) throws -> ForYouEndpoint {
        let configURL = forYouConfigURL(environment: environment, homeDirectory: homeDirectory)
        let configJSON = try readOptionalJSONObject(at: configURL)
        let port = try resolvePort(
            envVar: "FOR_YOU_PORT",
            configJSON: configJSON,
            configPath: configURL.path,
            defaultPort: defaultForYouPort,
            environment: environment
        )
        let tokenURL = forYouTokenURL(environment: environment, homeDirectory: homeDirectory)
        let token = try readAPIToken(at: tokenURL)

        guard let baseURL = URL(string: "http://127.0.0.1:\(port)") else {
            throw GhostConfigError.invalidPort("Invalid for-youd port: \(port)")
        }

        return ForYouEndpoint(baseURL: baseURL, tokenPath: tokenURL, token: token)
    }

    public static func stateFileURL(
        environment: [String: String] = ProcessInfo.processInfo.environment,
        homeDirectory: URL = FileManager.default.homeDirectoryForCurrentUser
    ) -> URL {
        if let runtime = nonEmptyVar("XDG_RUNTIME_DIR", in: environment) {
            return URL(fileURLWithPath: runtime, isDirectory: true)
                .appendingPathComponent("ghost", isDirectory: true)
                .appendingPathComponent("state.json", isDirectory: false)
        }
        return xdgBaseDir(
            envVar: "XDG_STATE_HOME",
            fallbackRelative: ".local/state",
            environment: environment,
            homeDirectory: homeDirectory
        )
        .appendingPathComponent("ghost", isDirectory: true)
        .appendingPathComponent("state.json", isDirectory: false)
    }

    public static func unixSocketPath(
        port: UInt16,
        environment: [String: String] = ProcessInfo.processInfo.environment
    ) -> String? {
        guard let runtime = nonEmptyVar("XDG_RUNTIME_DIR", in: environment) else {
            return nil
        }
        let fileName = (port == defaultGhostPort) ? "ghostd.sock" : "ghostd-\(port).sock"
        let url = URL(fileURLWithPath: runtime, isDirectory: true)
            .appendingPathComponent("ghost", isDirectory: true)
            .appendingPathComponent(fileName, isDirectory: false)
        // Stay within macOS sockaddr_un.sun_path limit (104 bytes).
        return url.path.utf8.count <= 100 ? url.path : nil
    }

    /// Reads an owner-only (`0600`), non-symlink 64-lowercase-hex token file (matching `packages/daemon/src/token.rs`).
    /// Returns `nil` when the file does not exist.
    public static func readAPIToken(at url: URL) throws -> String? {
        let path = url.path
        var lst = stat()
        if lstat(path, &lst) != 0 {
            if errno == ENOENT {
                return nil
            }
            throw GhostConfigError.unreadableToken("Cannot stat token file \(path): \(String(cString: strerror(errno)))")
        }
        if (lst.st_mode & S_IFMT) == S_IFLNK {
            throw GhostConfigError.symlinkTokenRefused(path)
        }

        let fd = Darwin.open(path, O_RDONLY | O_NOFOLLOW | O_NONBLOCK)
        if fd < 0 {
            if errno == ENOENT {
                return nil
            }
            if errno == ELOOP {
                throw GhostConfigError.symlinkTokenRefused(path)
            }
            throw GhostConfigError.unreadableToken("Cannot open token file \(path): \(String(cString: strerror(errno)))")
        }
        defer { Darwin.close(fd) }

        var st = stat()
        guard fstat(fd, &st) == 0 else {
            throw GhostConfigError.unreadableToken("Cannot fstat token file \(path): \(String(cString: strerror(errno)))")
        }
        guard (st.st_mode & S_IFMT) == S_IFREG else {
            throw GhostConfigError.malformedToken(path)
        }
        if (st.st_mode & 0o077) != 0 {
            throw GhostConfigError.insecureTokenPermissions(path)
        }

        // Token is 64 lowercase hex chars + '\n' = 65 bytes; read up to 66 bytes to detect overlong files.
        var buffer = [UInt8](repeating: 0, count: 66)
        var totalRead = 0
        while totalRead < buffer.count {
            let n = buffer.withUnsafeMutableBytes { raw -> Int in
                guard let base = raw.baseAddress else { return 0 }
                return Darwin.read(fd, base.advanced(by: totalRead), buffer.count - totalRead)
            }
            if n < 0 {
                if errno == EINTR { continue }
                throw GhostConfigError.unreadableToken("Cannot read token file \(path): \(String(cString: strerror(errno)))")
            }
            if n == 0 { break }
            totalRead += n
        }

        guard let text = String(bytes: buffer[0..<totalRead], encoding: .utf8) else {
            throw GhostConfigError.malformedToken(path)
        }
        guard text.hasSuffix("\n") else {
            throw GhostConfigError.malformedToken(path)
        }
        let token = String(text.dropLast())
        guard token.count == 64, token.utf8.allSatisfy({ b in
            (b >= UInt8(ascii: "0") && b <= UInt8(ascii: "9")) ||
            (b >= UInt8(ascii: "a") && b <= UInt8(ascii: "f"))
        }) else {
            throw GhostConfigError.malformedToken(path)
        }
        return token
    }

    // MARK: - Private helpers

    private static func ghostConfigURL(environment: [String: String], homeDirectory: URL) -> URL {
        if let explicit = nonEmptyVar("GHOSTD_CONFIG", in: environment) {
            return expandHome(explicit, homeDirectory: homeDirectory)
        }
        return xdgBaseDir(
            envVar: "XDG_CONFIG_HOME",
            fallbackRelative: ".config",
            environment: environment,
            homeDirectory: homeDirectory
        )
        .appendingPathComponent("ghost", isDirectory: true)
        .appendingPathComponent("config.json", isDirectory: false)
    }

    private static func forYouConfigURL(environment: [String: String], homeDirectory: URL) -> URL {
        if let explicit = nonEmptyVar("FOR_YOU_CONFIG", in: environment) {
            return expandHome(explicit, homeDirectory: homeDirectory)
        }
        return xdgBaseDir(
            envVar: "XDG_CONFIG_HOME",
            fallbackRelative: ".config",
            environment: environment,
            homeDirectory: homeDirectory
        )
        .appendingPathComponent("for-you", isDirectory: true)
        .appendingPathComponent("config.json", isDirectory: false)
    }

    private static func ghostTokenURL(environment: [String: String], homeDirectory: URL) -> URL {
        if let explicit = nonEmptyVar("GHOSTD_API_TOKEN_FILE", in: environment) {
            return expandHome(explicit, homeDirectory: homeDirectory)
        }
        return xdgBaseDir(
            envVar: "XDG_STATE_HOME",
            fallbackRelative: ".local/state",
            environment: environment,
            homeDirectory: homeDirectory
        )
        .appendingPathComponent("ghost", isDirectory: true)
        .appendingPathComponent("api-token", isDirectory: false)
    }

    private static func forYouTokenURL(environment: [String: String], homeDirectory: URL) -> URL {
        if let explicit = nonEmptyVar("FOR_YOU_API_TOKEN_FILE", in: environment) {
            return expandHome(explicit, homeDirectory: homeDirectory)
        }
        return xdgBaseDir(
            envVar: "XDG_STATE_HOME",
            fallbackRelative: ".local/state",
            environment: environment,
            homeDirectory: homeDirectory
        )
        .appendingPathComponent("for-you", isDirectory: true)
        .appendingPathComponent("api-token", isDirectory: false)
    }

    private static func nonEmptyVar(_ key: String, in environment: [String: String]) -> String? {
        guard let raw = environment[key]?.trimmingCharacters(in: .whitespacesAndNewlines), !raw.isEmpty else {
            return nil
        }
        return raw
    }

    private static func xdgBaseDir(
        envVar: String,
        fallbackRelative: String,
        environment: [String: String],
        homeDirectory: URL
    ) -> URL {
        if let raw = nonEmptyVar(envVar, in: environment), raw.hasPrefix("/") {
            return URL(fileURLWithPath: raw, isDirectory: true)
        }
        return homeDirectory.appendingPathComponent(fallbackRelative, isDirectory: true)
    }

    private static func expandHome(_ path: String, homeDirectory: URL) -> URL {
        if path == "~" || path == "$HOME" {
            return homeDirectory
        }
        if path.hasPrefix("~/") {
            return homeDirectory.appendingPathComponent(String(path.dropFirst(2)))
        }
        if path.hasPrefix("$HOME/") {
            return homeDirectory.appendingPathComponent(String(path.dropFirst(6)))
        }
        return URL(fileURLWithPath: path)
    }

    private static func readOptionalJSONObject(at url: URL) throws -> [String: Any]? {
        guard FileManager.default.fileExists(atPath: url.path) else {
            return nil
        }
        let data: Data
        do {
            data = try Data(contentsOf: url)
        } catch {
            throw GhostConfigError.invalidConfig("Cannot read \(url.path): \(error.localizedDescription)")
        }
        let parsed: Any
        do {
            parsed = try JSONSerialization.jsonObject(with: data, options: [])
        } catch {
            throw GhostConfigError.invalidConfig("\(url.path) is not valid JSON: \(error.localizedDescription)")
        }
        guard let dict = parsed as? [String: Any] else {
            throw GhostConfigError.invalidConfig("\(url.path) must contain a JSON object.")
        }
        return dict
    }

    private static func resolvePort(
        envVar: String,
        configJSON: [String: Any]?,
        configPath: String,
        defaultPort: UInt16,
        environment: [String: String]
    ) throws -> UInt16 {
        if let raw = nonEmptyVar(envVar, in: environment) {
            guard let port = UInt16(raw), port > 0 else {
                throw GhostConfigError.invalidPort("Invalid port from \(envVar): \"\(raw)\"")
            }
            return port
        }
        if let rawPort = configJSON?["port"] {
            guard let num = rawPort as? NSNumber,
                  CFGetTypeID(num) != CFBooleanGetTypeID(),
                  num.doubleValue.rounded() == num.doubleValue,
                  num.intValue > 0,
                  num.intValue <= Int(UInt16.max)
            else {
                throw GhostConfigError.invalidPort("\(configPath): \"port\" must be a whole number from 1 to 65535.")
            }
            return UInt16(num.intValue)
        }
        return defaultPort
    }

    private static func parseRemoteAddress(_ raw: String) throws -> (url: URL, machine: String) {
        let trimmed = raw.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        guard !trimmed.isEmpty, !trimmed.contains("/") || trimmed.hasPrefix("https://") || trimmed.hasPrefix("http://") else {
            throw GhostConfigError.invalidRemoteAddress("Invalid Ghost address: \"\(raw)\"")
        }
        let normalized: String
        if trimmed.hasPrefix("https://") || trimmed.hasPrefix("http://") {
            normalized = trimmed
        } else {
            normalized = "https://\(trimmed)"
        }
        guard let comps = URLComponents(string: normalized),
              let scheme = comps.scheme,
              let host = comps.host,
              !host.isEmpty,
              comps.path.isEmpty,
              comps.user == nil,
              comps.query == nil,
              comps.fragment == nil,
              let url = comps.url
        else {
            throw GhostConfigError.invalidRemoteAddress("Invalid Ghost address: \"\(raw)\"")
        }
        if scheme == "http" && host != "127.0.0.1" && host != "localhost" {
            throw GhostConfigError.invalidRemoteAddress("Plain HTTP remote Ghost is only allowed for loopback addresses.")
        }
        let isIPv4 = host.split(separator: ".").count == 4 && host.split(separator: ".").allSatisfy { UInt8($0) != nil }
        let machine = isIPv4 ? host : (host.split(separator: ".").first.map(String.init) ?? host)
        return (url, machine)
    }
}
