import EventKit
import Foundation
import GhostCore

enum AppleCalendarBridge {
    struct CalendarEventDTO: Codable {
        let id: String
        let title: String
        let calendar: String
        let startISO: String
        let endISO: String
        let isAllDay: Bool
        let location: String?
        let notes: String?
        let startAtMs: Int64
        let deepLink: String?
    }

    static func run(subargs: [String], parsed: ParsedArgs) async throws {
        guard let sub = subargs.first else {
            throw CLIError.usage("Usage: ghost-apple calendar <list|today|create|open> ...")
        }
        let args = Array(subargs.dropFirst())

        if sub == "open" {
            guard let id = args.first, !id.isEmpty else {
                throw CLIError.usage("Usage: ghost-apple calendar open <event-id> [--json]")
            }
            let url: URL
            if id.hasPrefix("ical://"), let direct = URL(string: id) {
                url = direct
            } else if let built = MacDeepLink.calendarEvent(identifier: id) {
                url = built
            } else {
                throw CLIError.usage("Invalid calendar event identifier: \(id)")
            }
            try ProcessRunner.openURL(url)
            if parsed.isJSON {
                try CLIOutput.printJSON(["ok": "true", "url": url.absoluteString])
            } else {
                print("Opened \(url.absoluteString)")
            }
            return
        }

        let store = EKEventStore()
        let granted = try await store.requestFullAccessToEvents()
        guard granted else {
            throw CLIError.executionFailed("Calendar access denied by TCC. Grant Calendar access to ghost-apple in System Settings > Privacy & Security.")
        }

        let formatter = ISO8601DateFormatter()
        formatter.formatOptions = [.withInternetDateTime]

        switch sub {
        case "today":
            let cal = Calendar.current
            let start = cal.startOfDay(for: Date())
            guard let end = cal.date(byAdding: .day, value: 1, to: start) else {
                throw CLIError.executionFailed("Failed to compute end of day.")
            }
            let events = fetchEvents(store: store, start: start, end: end, formatter: formatter)
            emitSources(events)
            try render(events: events, json: parsed.isJSON)

        case "list":
            let days = max(1, min(parsed.intOption("--days", default: 7), 365))
            let start = Date()
            guard let end = Calendar.current.date(byAdding: .day, value: days, to: start) else {
                throw CLIError.executionFailed("Failed to compute date window.")
            }
            let events = fetchEvents(store: store, start: start, end: end, formatter: formatter)
            emitSources(events)
            try render(events: events, json: parsed.isJSON)

        case "create":
            guard let title = parsed.options["--title"], !title.isEmpty,
                  let startStr = parsed.options["--start"],
                  let startDate = parseISO8601(startStr)
            else {
                throw CLIError.usage("Usage: ghost-apple calendar create --title <t> --start <iso8601> [--end <iso8601>] [--calendar <name>] [--notes <text>] [--json]")
            }
            let endDate: Date
            if let endStr = parsed.options["--end"] {
                guard let parsedEnd = parseISO8601(endStr) else {
                    throw CLIError.usage("Invalid --end ISO-8601 timestamp: \(endStr)")
                }
                endDate = parsedEnd
            } else {
                endDate = startDate.addingTimeInterval(3600)
            }

            let event = EKEvent(eventStore: store)
            event.title = title
            event.startDate = startDate
            event.endDate = endDate
            event.notes = parsed.options["--notes"]

            if let calName = parsed.options["--calendar"], !calName.isEmpty {
                if let matched = store.calendars(for: .event).first(where: { $0.title.caseInsensitiveCompare(calName) == .orderedSame }) {
                    event.calendar = matched
                } else {
                    throw CLIError.executionFailed("Calendar not found: \(calName)")
                }
            } else {
                event.calendar = store.defaultCalendarForNewEvents
            }

            try store.save(event, span: .thisEvent)
            let dto = makeDTO(event, formatter: formatter)
            emitSources([dto])
            if parsed.isJSON {
                try CLIOutput.printJSON(dto)
            } else {
                print("Created event: \(dto.title) (\(dto.startISO)) [\(dto.id)]")
            }

        default:
            throw CLIError.usage("Unknown calendar subcommand: \(sub)")
        }
    }

    private static func fetchEvents(store: EKEventStore, start: Date, end: Date, formatter: ISO8601DateFormatter) -> [CalendarEventDTO] {
        let predicate = store.predicateForEvents(withStart: start, end: end, calendars: nil)
        return store.events(matching: predicate)
            .sorted { $0.startDate < $1.startDate }
            .map { makeDTO($0, formatter: formatter) }
    }

    private static func makeDTO(_ event: EKEvent, formatter: ISO8601DateFormatter) -> CalendarEventDTO {
        let eventID = event.eventIdentifier ?? UUID().uuidString
        return CalendarEventDTO(
            id: eventID,
            title: event.title ?? "(Untitled)",
            calendar: event.calendar?.title ?? "Calendar",
            startISO: formatter.string(from: event.startDate),
            endISO: formatter.string(from: event.endDate),
            isAllDay: event.isAllDay,
            location: event.location,
            notes: event.notes,
            startAtMs: Int64(event.startDate.timeIntervalSince1970 * 1000.0),
            deepLink: MacDeepLink.calendarEvent(identifier: eventID)?.absoluteString
        )
    }

    private static func parseISO8601(_ raw: String) -> Date? {
        let f1 = ISO8601DateFormatter()
        f1.formatOptions = [.withInternetDateTime, .withFractionalSeconds]
        if let d = f1.date(from: raw) { return d }
        let f2 = ISO8601DateFormatter()
        f2.formatOptions = [.withInternetDateTime]
        return f2.date(from: raw)
    }

    private static func render(events: [CalendarEventDTO], json: Bool) throws {
        if json {
            try CLIOutput.printJSON(events)
        } else if events.isEmpty {
            print("No calendar events in range.")
        } else {
            for e in events {
                print("\(e.startISO) | \(e.title) [\(e.calendar)]")
            }
        }
    }

    private static func emitSources(_ events: [CalendarEventDTO]) {
        let entries = events.compactMap { e -> GhostSourceEntry? in
            GhostSourceEntry(
                app: "apple-calendar",
                id: e.deepLink ?? "cal:\(e.id)",
                how: .listed,
                title: e.title,
                from: e.calendar,
                at: e.startAtMs,
                text: e.location ?? e.notes
            )
        }
        GhostSourcesWriter.appendFromEnvironment(entries)
    }
}
