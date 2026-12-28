import Foundation

// MARK: - Model, Account & Runtime Summary

public struct GhostModelInfo: Codable, Equatable, Sendable {
    public let location: String
    public let runtime: String?
    public let name: String
    public let chosen: String?
    public let context: Int?
    public let tier: String?
    public let provider: String?
    public let account: String?
    public let auth: String?

    enum CodingKeys: String, CodingKey {
        case location = "where"
        case runtime
        case name
        case chosen
        case context
        case tier
        case provider
        case account
        case auth
    }

    public init(
        location: String,
        runtime: String? = nil,
        name: String,
        chosen: String? = nil,
        context: Int? = nil,
        tier: String? = nil,
        provider: String? = nil,
        account: String? = nil,
        auth: String? = nil
    ) {
        self.location = location
        self.runtime = runtime
        self.name = name
        self.chosen = chosen
        self.context = context
        self.tier = tier
        self.provider = provider
        self.account = account
        self.auth = auth
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        self.location = try c.decodeIfPresent(String.self, forKey: .location) ?? "cloud"
        self.runtime = try c.decodeIfPresent(String.self, forKey: .runtime)
        self.name = try c.decodeIfPresent(String.self, forKey: .name) ?? ""
        if let str = try? c.decodeIfPresent(String.self, forKey: .chosen) {
            self.chosen = str
        } else {
            self.chosen = nil
        }
        self.context = try c.decodeIfPresent(Int.self, forKey: .context)
        self.tier = try c.decodeIfPresent(String.self, forKey: .tier)
        self.provider = try c.decodeIfPresent(String.self, forKey: .provider)
        self.account = try c.decodeIfPresent(String.self, forKey: .account)
        self.auth = try c.decodeIfPresent(String.self, forKey: .auth)
    }

    public var isLocal: Bool {
        location == "local"
    }

    public var isANE: Bool {
        runtime?.lowercased().contains("litert") == true || name.lowercased().contains("litert")
    }

    public var badgeLabel: String {
        badgeLabel(accountLabel: nil)
    }

    public func badgeLabel(accountLabel: String?) -> String {
        if isANE {
            return "ANE · \(name)"
        }
        if isLocal {
            return "Local · \(name)"
        }
        let shortName = name.split(separator: "/").last.map(String.init) ?? name
        let rawAccount = account?.trimmingCharacters(in: .whitespacesAndNewlines) ?? ""
        let shownAccount = (accountLabel?.trimmingCharacters(in: .whitespacesAndNewlines)).flatMap { $0.isEmpty ? nil : $0 } ?? rawAccount
        if auth == "api" {
            if !shownAccount.isEmpty && shownAccount.lowercased() != shortName.lowercased() {
                return "\(shortName) · \(shownAccount) · API"
            }
            return "\(shortName) · API"
        }
        if auth == "sub" && !rawAccount.isEmpty && rawAccount.lowercased() != "main" {
            return "Cloud · \(shortName) · \(shownAccount)"
        }
        return "Cloud · \(name)"
    }
}

/// Decodes `ghostd`'s `model` / `decisionModel` wire field which is either an object or boolean `false`.
public enum GhostAnswering: Equatable, Sendable, Codable {
    case available(GhostModelInfo)
    case unavailable

    public var info: GhostModelInfo? {
        if case .available(let info) = self { return info }
        return nil
    }

    public init(from decoder: Decoder) throws {
        let single = try decoder.singleValueContainer()
        if let flag = try? single.decode(Bool.self) {
            if !flag {
                self = .unavailable
                return
            }
        }
        if single.decodeNil() {
            self = .unavailable
            return
        }
        let info = try single.decode(GhostModelInfo.self)
        self = .available(info)
    }

    public func encode(to encoder: Encoder) throws {
        var single = encoder.singleValueContainer()
        switch self {
        case .available(let info):
            try single.encode(info)
        case .unavailable:
            try single.encode(false)
        }
    }
}

public struct GhostAccountSummary: Codable, Equatable, Sendable, Identifiable {
    public var id: String { target }
    public let target: String
    public let accountId: String
    public let provider: String
    public let label: String
    public let auth: String
    public let defaultModel: String?
    public let plan: String?
    public let email: String?
    public let primary: Bool
    public let omarchyManaged: Bool
    public let available: Bool
    public let active: Bool
    public let exhausted: Bool
    public let signedOut: Bool
    public let remainingPercent: Int?

    enum CodingKeys: String, CodingKey {
        case target
        case accountId = "id"
        case provider
        case label
        case auth
        case defaultModel
        case plan
        case email
        case primary
        case omarchyManaged
        case available
        case active
        case exhausted
        case signedOut
        case remainingPercent
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        self.target = try c.decode(String.self, forKey: .target)
        self.accountId = try c.decodeIfPresent(String.self, forKey: .accountId) ?? self.target
        self.provider = try c.decodeIfPresent(String.self, forKey: .provider) ?? ""
        self.label = try c.decodeIfPresent(String.self, forKey: .label) ?? self.accountId
        self.auth = try c.decodeIfPresent(String.self, forKey: .auth) ?? "sub"
        self.defaultModel = try c.decodeIfPresent(String.self, forKey: .defaultModel)
        self.plan = try c.decodeIfPresent(String.self, forKey: .plan)
        self.email = try c.decodeIfPresent(String.self, forKey: .email)
        self.primary = try c.decodeIfPresent(Bool.self, forKey: .primary) ?? false
        self.omarchyManaged = try c.decodeIfPresent(Bool.self, forKey: .omarchyManaged) ?? false
        self.available = try c.decodeIfPresent(Bool.self, forKey: .available) ?? true
        self.active = try c.decodeIfPresent(Bool.self, forKey: .active) ?? false
        self.exhausted = try c.decodeIfPresent(Bool.self, forKey: .exhausted) ?? false
        self.signedOut = try c.decodeIfPresent(Bool.self, forKey: .signedOut) ?? false
        self.remainingPercent = try c.decodeIfPresent(Int.self, forKey: .remainingPercent)
    }

    public var isAPI: Bool {
        auth == "api"
    }

    public var canRemoveInApp: Bool {
        isAPI || (!primary && !omarchyManaged)
    }

    public var displayTitle: String {
        let prov: String
        switch provider.lowercased() {
        case "agy": prov = "Gemini"
        case "claude": prov = "Claude"
        case "codex": prov = "Codex"
        case "anthropic": prov = "Anthropic"
        case "openai": prov = "OpenAI"
        case "gemini": prov = "Gemini"
        case "openrouter": prov = "OpenRouter"
        case "deepseek": prov = "DeepSeek"
        case "fireworks": prov = "Fireworks"
        default: prov = provider
        }
        if isAPI || prov.isEmpty || label.lowercased() == prov.lowercased() {
            return label
        }
        return "\(prov) · \(label)"
    }

    public var statusDetail: String {
        var parts: [String] = []
        if let plan, !plan.isEmpty {
            parts.append(plan)
        }
        if !available {
            parts.append(isAPI ? "key missing" : "not installed")
        } else if signedOut {
            parts.append("signed out")
        } else if exhausted {
            parts.append("0% left")
        } else if let pct = remainingPercent {
            parts.append("\(pct)% left")
        } else if isAPI, let model = defaultModel, !model.isEmpty {
            parts.append(model)
        }
        return parts.joined(separator: " · ")
    }
}

public struct GhostListedModel: Codable, Equatable, Sendable, Identifiable {
    public let id: String
    public let name: String
    public let location: String
    public let runtime: String?
    public let auth: String?

    enum CodingKeys: String, CodingKey {
        case id
        case name
        case location = "where"
        case runtime
        case auth
    }
}

public struct GhostModelUpdateResponse: Codable, Equatable, Sendable {
    public let model: GhostAnswering
    public let accounts: [GhostAccountSummary]

    enum CodingKeys: String, CodingKey {
        case model, accounts
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        self.model = try c.decodeIfPresent(GhostAnswering.self, forKey: .model) ?? .unavailable
        self.accounts = try c.decodeIfPresent([GhostAccountSummary].self, forKey: .accounts) ?? []
    }
}

public struct GhostRuntimeSummary: Codable, Equatable, Sendable {
    public let id: String
    public var runtime: String { id }
    public let available: Bool?
    public let active: Bool?
    public let exhausted: Bool?
    public let signedOut: Bool?
    public let remainingPercent: Int?
    public let name: String?

    enum CodingKeys: String, CodingKey {
        case id, runtime, available, active, exhausted, signedOut, remainingPercent, name
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        let decodedId = try c.decodeIfPresent(String.self, forKey: .id)
        let decodedRuntime = try c.decodeIfPresent(String.self, forKey: .runtime)
        self.id = decodedId ?? decodedRuntime ?? ""
        self.available = try c.decodeIfPresent(Bool.self, forKey: .available)
        self.active = try c.decodeIfPresent(Bool.self, forKey: .active)
        self.exhausted = try c.decodeIfPresent(Bool.self, forKey: .exhausted)
        self.signedOut = try c.decodeIfPresent(Bool.self, forKey: .signedOut)
        self.remainingPercent = try c.decodeIfPresent(Int.self, forKey: .remainingPercent)
        self.name = try c.decodeIfPresent(String.self, forKey: .name)
    }

    public func encode(to encoder: Encoder) throws {
        var c = encoder.container(keyedBy: CodingKeys.self)
        try c.encode(id, forKey: .id)
        try c.encodeIfPresent(available, forKey: .available)
        try c.encodeIfPresent(active, forKey: .active)
        try c.encodeIfPresent(exhausted, forKey: .exhausted)
        try c.encodeIfPresent(signedOut, forKey: .signedOut)
        try c.encodeIfPresent(remainingPercent, forKey: .remainingPercent)
        try c.encodeIfPresent(name, forKey: .name)
    }
}

public struct GhostSummary: Codable, Equatable, Sendable {
    public let owner: String?
    public let machine: String?
    public let model: GhostAnswering
    public let modelOrder: [String]
    public let runtimes: [GhostRuntimeSummary]
    public let accounts: [GhostAccountSummary]
    public let decisionModel: GhostAnswering

    enum CodingKeys: String, CodingKey {
        case owner, machine, model, modelOrder, runtimes, accounts, decisionModel
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        self.owner = try c.decodeIfPresent(String.self, forKey: .owner)
        self.machine = try c.decodeIfPresent(String.self, forKey: .machine)
        self.model = try c.decodeIfPresent(GhostAnswering.self, forKey: .model) ?? .unavailable
        self.modelOrder = try c.decodeIfPresent([String].self, forKey: .modelOrder) ?? []
        self.runtimes = try c.decodeIfPresent([GhostRuntimeSummary].self, forKey: .runtimes) ?? []
        self.accounts = try c.decodeIfPresent([GhostAccountSummary].self, forKey: .accounts) ?? []
        self.decisionModel = try c.decodeIfPresent(GhostAnswering.self, forKey: .decisionModel) ?? .unavailable
    }
}

public struct GhostStatus: Codable, Equatable, Sendable {
    public let version: String
    public let startedAt: String?
    public let restartNeeded: Bool

    enum CodingKeys: String, CodingKey {
        case version, startedAt, restartNeeded
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        self.version = try c.decodeIfPresent(String.self, forKey: .version) ?? "unknown"
        self.startedAt = try c.decodeIfPresent(String.self, forKey: .startedAt)
        self.restartNeeded = try c.decodeIfPresent(Bool.self, forKey: .restartNeeded) ?? false
    }
}

// MARK: - Questions, Lanes, Transcript, Sources

public struct GhostQuestionOption: Codable, Equatable, Sendable, Identifiable {
    public var id: String { value }
    public let value: String
    public let label: String
    public let description: String?

    public init(value: String, label: String, description: String? = nil) {
        self.value = value
        self.label = label
        self.description = description
    }
}

public struct GhostQuestionItem: Codable, Equatable, Sendable, Identifiable {
    public let id: String
    public let text: String
    public let multiSelect: Bool
    public let options: [GhostQuestionOption]
    public let allowOther: Bool

    enum CodingKeys: String, CodingKey {
        case id, text, multiSelect, options, allowOther
    }

    public init(id: String, text: String, multiSelect: Bool, options: [GhostQuestionOption], allowOther: Bool) {
        self.id = id
        self.text = text
        self.multiSelect = multiSelect
        self.options = options
        self.allowOther = allowOther
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        self.id = try c.decodeIfPresent(String.self, forKey: .id) ?? "q1"
        self.text = try c.decode(String.self, forKey: .text)
        self.multiSelect = try c.decodeIfPresent(Bool.self, forKey: .multiSelect) ?? false
        self.options = try c.decodeIfPresent([GhostQuestionOption].self, forKey: .options) ?? []
        self.allowOther = try c.decodeIfPresent(Bool.self, forKey: .allowOther) ?? true
    }
}

public struct GhostQuestion: Codable, Equatable, Sendable, Identifiable {
    public let id: String
    public let text: String
    public let options: [GhostQuestionOption]
    public let multiSelect: Bool
    public let allowOther: Bool
    public let questions: [GhostQuestionItem]
    public let askedAt: String?

    enum CodingKeys: String, CodingKey {
        case id, text, options, multiSelect, allowOther, questions, askedAt
    }

    public init(
        id: String,
        text: String,
        options: [GhostQuestionOption],
        multiSelect: Bool = false,
        allowOther: Bool = true,
        questions: [GhostQuestionItem] = [],
        askedAt: String? = nil
    ) {
        self.id = id
        self.text = text
        self.options = options
        self.multiSelect = multiSelect
        self.allowOther = allowOther
        self.questions = questions
        self.askedAt = askedAt
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        self.id = try c.decode(String.self, forKey: .id)
        self.text = try c.decode(String.self, forKey: .text)
        self.options = try c.decodeIfPresent([GhostQuestionOption].self, forKey: .options) ?? []
        self.multiSelect = try c.decodeIfPresent(Bool.self, forKey: .multiSelect) ?? false
        self.allowOther = try c.decodeIfPresent(Bool.self, forKey: .allowOther) ?? true
        self.questions = try c.decodeIfPresent([GhostQuestionItem].self, forKey: .questions) ?? []
        self.askedAt = try c.decodeIfPresent(String.self, forKey: .askedAt)
    }
}

public struct GhostSourceCard: Codable, Equatable, Sendable, Identifiable {
    public let app: String
    public let id: String
    public let read: Bool
    public let title: String
    public let from: String?
    public let at: Int64?
    public let text: String?

    enum CodingKeys: String, CodingKey {
        case app, id, read, how, title, from, at, text
    }

    public init(
        app: String,
        id: String,
        read: Bool,
        title: String,
        from: String? = nil,
        at: Int64? = nil,
        text: String? = nil
    ) {
        self.app = app
        self.id = id
        self.read = read
        self.title = title
        self.from = from
        self.at = at
        self.text = text
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        self.app = try c.decode(String.self, forKey: .app)
        self.id = try c.decode(String.self, forKey: .id)
        let readFlag = try c.decodeIfPresent(Bool.self, forKey: .read) ?? false
        let how = try c.decodeIfPresent(String.self, forKey: .how)
        self.read = readFlag || how == "read"
        self.title = try c.decode(String.self, forKey: .title)
        self.from = try c.decodeIfPresent(String.self, forKey: .from)
        self.at = try c.decodeIfPresent(Int64.self, forKey: .at)
        self.text = try c.decodeIfPresent(String.self, forKey: .text)
    }

    public func encode(to encoder: Encoder) throws {
        var c = encoder.container(keyedBy: CodingKeys.self)
        try c.encode(app, forKey: .app)
        try c.encode(id, forKey: .id)
        try c.encode(read, forKey: .read)
        try c.encode(title, forKey: .title)
        try c.encodeIfPresent(from, forKey: .from)
        try c.encodeIfPresent(at, forKey: .at)
        try c.encodeIfPresent(text, forKey: .text)
    }
}

public struct GhostActiveLane: Codable, Equatable, Sendable, Identifiable {
    public var id: String { lane }
    public let lane: String
    public let asked: String?
    public let doing: String?
    public let said: String?
    public let question: GhostQuestion?
    public let followUp: [String]?
    public let steering: [String]?
}

public struct GhostOpenLane: Codable, Equatable, Sendable, Identifiable {
    public var id: String { lane }
    public let lane: String
    public let title: String
    public let preview: String
    public let updatedAt: String?
    public let ageSecs: UInt64?
    public let unread: Bool
    public let failed: Bool
    public let route: String?

    enum CodingKeys: String, CodingKey {
        case lane, title, preview, updatedAt, ageSecs, unread, failed, route
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        self.lane = try c.decode(String.self, forKey: .lane)
        self.title = try c.decodeIfPresent(String.self, forKey: .title) ?? self.lane
        self.preview = try c.decodeIfPresent(String.self, forKey: .preview) ?? ""
        self.updatedAt = try c.decodeIfPresent(String.self, forKey: .updatedAt)
        self.ageSecs = try c.decodeIfPresent(UInt64.self, forKey: .ageSecs)
        self.unread = try c.decodeIfPresent(Bool.self, forKey: .unread) ?? false
        self.failed = try c.decodeIfPresent(Bool.self, forKey: .failed) ?? false
        self.route = try c.decodeIfPresent(String.self, forKey: .route)
    }
}

public struct GhostConversation: Codable, Equatable, Sendable {
    public let preview: String?
    public let updatedAt: String?
    public let messageCount: Int
    public let unread: Bool
    public let failed: Bool
    public let running: Bool
    public let runningCount: Int
    public let activeLanes: [GhostActiveLane]
    public let openLanes: [GhostOpenLane]
    public let unreadLanes: [GhostOpenLane]
    public let question: GhostQuestion?

    enum CodingKeys: String, CodingKey {
        case preview, updatedAt, messageCount, unread, failed, running, runningCount
        case activeLanes, openLanes, unreadLanes, question
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        self.preview = try c.decodeIfPresent(String.self, forKey: .preview)
        self.updatedAt = try c.decodeIfPresent(String.self, forKey: .updatedAt)
        self.messageCount = try c.decodeIfPresent(Int.self, forKey: .messageCount) ?? 0
        self.unread = try c.decodeIfPresent(Bool.self, forKey: .unread) ?? false
        self.failed = try c.decodeIfPresent(Bool.self, forKey: .failed) ?? false
        self.running = try c.decodeIfPresent(Bool.self, forKey: .running) ?? false
        self.runningCount = try c.decodeIfPresent(Int.self, forKey: .runningCount) ?? 0
        self.activeLanes = try c.decodeIfPresent([GhostActiveLane].self, forKey: .activeLanes) ?? []
        self.openLanes = try c.decodeIfPresent([GhostOpenLane].self, forKey: .openLanes) ?? []
        self.unreadLanes = try c.decodeIfPresent([GhostOpenLane].self, forKey: .unreadLanes) ?? []
        self.question = try c.decodeIfPresent(GhostQuestion.self, forKey: .question)
    }
}

public struct GhostDaemonState: Codable, Equatable, Sendable {
    public let at: Int64?
    public let model: GhostAnswering?
    public let running: Bool
    public let runningCount: Int
    public let doing: String?
    public let question: GhostQuestion?
    public let questionLane: String?
    public let unread: Bool
    public let unreadCount: Int
    public let openLanesCount: Int
    public let lanesRev: UInt64?
    public let failed: Bool
    public let restartNeeded: Bool

    enum CodingKeys: String, CodingKey {
        case at, model, running, runningCount, doing, question, questionLane
        case unread, unreadCount, openLanesCount, lanesRev, failed, restartNeeded
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        self.at = try c.decodeIfPresent(Int64.self, forKey: .at)
        self.model = try c.decodeIfPresent(GhostAnswering.self, forKey: .model)
        self.running = try c.decodeIfPresent(Bool.self, forKey: .running) ?? false
        self.runningCount = try c.decodeIfPresent(Int.self, forKey: .runningCount) ?? 0
        self.doing = try c.decodeIfPresent(String.self, forKey: .doing)
        self.question = try c.decodeIfPresent(GhostQuestion.self, forKey: .question)
        self.questionLane = try c.decodeIfPresent(String.self, forKey: .questionLane)
        self.unread = try c.decodeIfPresent(Bool.self, forKey: .unread) ?? false
        self.unreadCount = try c.decodeIfPresent(Int.self, forKey: .unreadCount) ?? 0
        self.openLanesCount = try c.decodeIfPresent(Int.self, forKey: .openLanesCount) ?? 0
        self.lanesRev = try c.decodeIfPresent(UInt64.self, forKey: .lanesRev)
        self.failed = try c.decodeIfPresent(Bool.self, forKey: .failed) ?? false
        self.restartNeeded = try c.decodeIfPresent(Bool.self, forKey: .restartNeeded) ?? false
    }
}

public struct GhostTranscriptPart: Codable, Equatable, Sendable {
    public let type: String
    public let text: String?
    public let name: String?
    public let summary: String?
    public let cited: [GhostSourceCard]?
    public let also: [GhostSourceCard]?
}

public struct GhostTranscriptMessage: Codable, Equatable, Sendable, Identifiable {
    public var id: String { entryId ?? "\(role)-\(at ?? "")-\(plainText.prefix(24))" }
    public let entryId: String?
    public let role: String
    public let lane: String?
    public let at: String?
    public let content: [GhostTranscriptPart]
    public let errorMessage: String?

    enum CodingKeys: String, CodingKey {
        case entryId, role, lane, at, content, errorMessage
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        self.entryId = try c.decodeIfPresent(String.self, forKey: .entryId)
        self.role = try c.decodeIfPresent(String.self, forKey: .role) ?? "assistant"
        self.lane = try c.decodeIfPresent(String.self, forKey: .lane)
        self.at = try c.decodeIfPresent(String.self, forKey: .at)
        self.content = try c.decodeIfPresent([GhostTranscriptPart].self, forKey: .content) ?? []
        self.errorMessage = try c.decodeIfPresent(String.self, forKey: .errorMessage)
    }

    public var plainText: String {
        content.compactMap { part in
            part.type == "text" ? part.text : nil
        }.joined(separator: "\n")
    }

    public var sources: [GhostSourceCard] {
        content.flatMap { part in
            part.type == "sources" ? (part.cited ?? []) : []
        }
    }
}

public struct GhostTranscriptPage: Codable, Equatable, Sendable {
    public let messages: [GhostTranscriptMessage]
    public let total: Int
    public let offset: Int
    public let truncated: Bool
    public let readThrough: String?

    enum CodingKeys: String, CodingKey {
        case messages, total, offset, truncated, readThrough
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        self.messages = try c.decodeIfPresent([GhostTranscriptMessage].self, forKey: .messages) ?? []
        self.total = try c.decodeIfPresent(Int.self, forKey: .total) ?? self.messages.count
        self.offset = try c.decodeIfPresent(Int.self, forKey: .offset) ?? 0
        self.truncated = try c.decodeIfPresent(Bool.self, forKey: .truncated) ?? false
        self.readThrough = try c.decodeIfPresent(String.self, forKey: .readThrough)
    }
}

// MARK: - SSE Events

public enum GhostTurnEvent: Equatable, Sendable {
    case start(lane: String?, runningCount: Int?, deduplicated: Bool)
    case textStart(contentIndex: Int)
    case textDelta(contentIndex: Int, delta: String)
    case textEnd(contentIndex: Int, content: String)
    case toolStart(id: String?, toolName: String, command: String?)
    case toolEnd(id: String?, toolName: String, isError: Bool, summary: String?)
    case question(GhostQuestion)
    case sources(cited: [GhostSourceCard], also: [GhostSourceCard])
    case queued(lane: String, followUp: Int?)
    case chooseLane(auditId: String, recommended: String?)
    case done(deduplicated: Bool)
    case error(reason: String?, message: String)
    case unknown(type: String)

    public static func decode(from data: Data) throws -> GhostTurnEvent {
        let obj = try JSONSerialization.jsonObject(with: data, options: []) as? [String: Any]
        guard let dict = obj, let type = dict["type"] as? String else {
            return .unknown(type: "")
        }
        let decoder = JSONDecoder()
        switch type {
        case "start":
            return .start(
                lane: dict["lane"] as? String,
                runningCount: dict["runningCount"] as? Int,
                deduplicated: (dict["deduplicated"] as? Bool) ?? false
            )
        case "text_start":
            return .textStart(contentIndex: (dict["contentIndex"] as? Int) ?? 0)
        case "text_delta":
            return .textDelta(
                contentIndex: (dict["contentIndex"] as? Int) ?? 0,
                delta: (dict["delta"] as? String) ?? ""
            )
        case "text_end":
            return .textEnd(
                contentIndex: (dict["contentIndex"] as? Int) ?? 0,
                content: (dict["content"] as? String) ?? ""
            )
        case "tool_execution_start":
            let args = dict["arguments"] as? [String: Any]
            return .toolStart(
                id: dict["id"] as? String,
                toolName: (dict["toolName"] as? String) ?? "tool",
                command: args?["command"] as? String
            )
        case "tool_execution_end":
            return .toolEnd(
                id: dict["id"] as? String,
                toolName: (dict["toolName"] as? String) ?? "tool",
                isError: (dict["isError"] as? Bool) ?? false,
                summary: dict["summary"] as? String
            )
        case "question":
            let payload: Data
            if let nested = dict["question"] {
                payload = try JSONSerialization.data(withJSONObject: nested)
            } else {
                payload = data
            }
            let question = try decoder.decode(GhostQuestion.self, from: payload)
            return .question(question)
        case "sources":
            struct SourcesEnvelope: Decodable {
                let cited: [GhostSourceCard]?
                let also: [GhostSourceCard]?
            }
            let env = try decoder.decode(SourcesEnvelope.self, from: data)
            return .sources(cited: env.cited ?? [], also: env.also ?? [])
        case "queued":
            return .queued(
                lane: (dict["lane"] as? String) ?? "main",
                followUp: dict["followUp"] as? Int
            )
        case "choose_lane":
            return .chooseLane(
                auditId: (dict["auditId"] as? String) ?? "",
                recommended: dict["recommended"] as? String
            )
        case "done":
            return .done(deduplicated: (dict["deduplicated"] as? Bool) ?? false)
        case "error":
            return .error(
                reason: dict["reason"] as? String,
                message: (dict["errorMessage"] as? String) ?? (dict["message"] as? String) ?? "Turn failed."
            )
        default:
            return .unknown(type: type)
        }
    }
}

public enum GhostInvalidationEvent: Equatable, Sendable {
    case ping
    case changed(rev: UInt64?)
    case other(type: String)

    public static func decode(from data: Data) -> GhostInvalidationEvent {
        guard let dict = (try? JSONSerialization.jsonObject(with: data)) as? [String: Any] else {
            return .other(type: "")
        }
        let type = (dict["type"] as? String) ?? ""
        if type == "ping" {
            return .ping
        }
        if type == "changed" {
            let rev = (dict["rev"] as? NSNumber)?.uint64Value
            return .changed(rev: rev)
        }
        return .other(type: type)
    }
}

// MARK: - For You Models

public struct ForYouOpenTarget: Codable, Equatable, Sendable {
    public let kind: String
    public let app: String?
    public let id: String?
    public let url: String?
    public let path: String?
}

public struct ForYouItem: Codable, Equatable, Sendable, Identifiable {
    public let id: String
    public let kind: String
    public let source: String
    public let title: String
    public let from: String
    public let snippet: String
    public let due: String?
    public let at: Int64
    public let action: String
    public let priority: Double
    public let confidence: Double
    public let safetyRisk: Double
    public let actions: [String]
    public let recommendedAction: String?
    public let open: ForYouOpenTarget?

    enum CodingKeys: String, CodingKey {
        case id, kind, source, title, from, snippet, due, at, action
        case priority, confidence, safetyRisk, actions, recommendedAction, open
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        self.id = try c.decode(String.self, forKey: .id)
        self.kind = try c.decodeIfPresent(String.self, forKey: .kind) ?? "item"
        self.source = try c.decodeIfPresent(String.self, forKey: .source) ?? "external"
        self.title = try c.decode(String.self, forKey: .title)
        self.from = try c.decodeIfPresent(String.self, forKey: .from) ?? ""
        self.snippet = try c.decodeIfPresent(String.self, forKey: .snippet) ?? ""
        self.due = try c.decodeIfPresent(String.self, forKey: .due)
        self.at = try c.decodeIfPresent(Int64.self, forKey: .at) ?? 0
        self.action = try c.decodeIfPresent(String.self, forKey: .action) ?? "fyi"
        self.priority = try c.decodeIfPresent(Double.self, forKey: .priority) ?? 1.0
        self.confidence = try c.decodeIfPresent(Double.self, forKey: .confidence) ?? 0.0
        self.safetyRisk = try c.decodeIfPresent(Double.self, forKey: .safetyRisk) ?? 0.0
        self.actions = try c.decodeIfPresent([String].self, forKey: .actions) ?? []
        self.recommendedAction = try c.decodeIfPresent(String.self, forKey: .recommendedAction)
        self.open = try c.decodeIfPresent(ForYouOpenTarget.self, forKey: .open)
    }
}

public struct ForYouActionEntry: Codable, Equatable, Sendable, Identifiable {
    public let id: String
    public let itemId: String?
    public let source: String?
    public let action: String
    public let title: String
    public let from: String?
    public let undone: Bool
    public let canUndo: Bool
    public let at: Int64?

    enum CodingKeys: String, CodingKey {
        case id, itemId, source, action, title, from, undone, canUndo, at
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        self.id = try c.decode(String.self, forKey: .id)
        self.itemId = try c.decodeIfPresent(String.self, forKey: .itemId)
        self.source = try c.decodeIfPresent(String.self, forKey: .source)
        self.action = try c.decodeIfPresent(String.self, forKey: .action) ?? ""
        self.title = try c.decodeIfPresent(String.self, forKey: .title) ?? ""
        self.from = try c.decodeIfPresent(String.self, forKey: .from)
        self.undone = try c.decodeIfPresent(Bool.self, forKey: .undone) ?? false
        self.canUndo = try c.decodeIfPresent(Bool.self, forKey: .canUndo) ?? false
        self.at = try c.decodeIfPresent(Int64.self, forKey: .at)
    }
}

public struct ForYouSnapshot: Codable, Equatable, Sendable {
    public let updatedAt: String?
    public let filtered: Int
    public let total: Int
    public let items: [ForYouItem]
    public let recentActions: [ForYouActionEntry]
    public let unavailable: Bool

    enum CodingKeys: String, CodingKey {
        case updatedAt, filtered, total, items, recentActions, unavailable
    }

    public init(
        updatedAt: String? = nil,
        filtered: Int = 0,
        total: Int = 0,
        items: [ForYouItem] = [],
        recentActions: [ForYouActionEntry] = [],
        unavailable: Bool = false
    ) {
        self.updatedAt = updatedAt
        self.filtered = filtered
        self.total = total
        self.items = items
        self.recentActions = recentActions
        self.unavailable = unavailable
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        self.updatedAt = try c.decodeIfPresent(String.self, forKey: .updatedAt)
        self.filtered = try c.decodeIfPresent(Int.self, forKey: .filtered) ?? 0
        self.total = try c.decodeIfPresent(Int.self, forKey: .total) ?? 0
        self.items = try c.decodeIfPresent([ForYouItem].self, forKey: .items) ?? []
        self.recentActions = try c.decodeIfPresent([ForYouActionEntry].self, forKey: .recentActions) ?? []
        self.unavailable = try c.decodeIfPresent(Bool.self, forKey: .unavailable) ?? false
    }
}
