import EventKit
import Foundation
import GhostCore

enum AppleCalendarBridge {
    static func run(subargs: [String], parsed: ICloudParsedArgs) async throws {
        guard let sub = subargs.first else {
            throw ICloudCLIError.usage(
                message: "Missing calendar verb.",
                hint: "Try: icloud calendar list --range week"
            )
        }
        let args = Array(subargs.dropFirst())

        if sub == "open" {
            try parsed.validateAllowed(command: "calendar open", helpCommand: "icloud calendar --help")
            guard let id = args.first?.trimmingCharacters(in: .whitespacesAndNewlines), !id.isEmpty else {
                throw ICloudCLIError.usage(
                    message: "Missing event id for 'calendar open'.",
                    hint: "Try: icloud calendar open <event-id>"
                )
            }
            try openItem(id: id, parsed: parsed)
            return
        }

        switch sub {
        case "list", "add":
            break
        case "today":
            throw ICloudCLIError.usage(
                message: "Unknown calendar verb 'today'.",
                hint: "Try: icloud calendar list --range today"
            )
        case "create":
            throw ICloudCLIError.usage(
                message: "Unknown calendar verb 'create'. Nothing was created.",
                hint: "Try: icloud calendar add --title <t> --start <iso8601>"
            )
        default:
            throw ICloudCLIError.usage(
                message: "Unknown calendar verb '\(sub)'. Nothing was changed.",
                hint: "Try: icloud calendar --help"
            )
        }

        let store = EKEventStore()
        let granted = try await store.requestFullAccessToEvents()
        guard granted else {
            throw ICloudCLIError.tccDenied(app: "Calendar")
        }

        switch sub {
        case "list":
            try parsed.validateAllowed(
                options: ["--range", "--days", "--from", "--limit"],
                command: "calendar list",
                helpCommand: "icloud calendar --help"
            )
            let cal = Calendar.current
            let startDay: Date
            if let fromRaw = parsed.options["--from"], !fromRaw.isEmpty {
                guard let parsedFrom = ICloudDateParser.parseDay(fromRaw, calendar: cal) else {
                    throw ICloudCLIError.usage(
                        message: "Invalid --from day '\(fromRaw)'.",
                        hint: "Try: --from today | tomorrow | YYYY-MM-DD"
                    )
                }
                startDay = parsedFrom
            } else {
                startDay = cal.startOfDay(for: Date())
            }

            let days: Int
            if let range = parsed.options["--range"]?.lowercased() {
                switch range {
                case "today":
                    days = 1
                case "week":
                    days = 7
                default:
                    throw ICloudCLIError.usage(
                        message: "Invalid --range '\(range)'.",
                        hint: "Try: icloud calendar list --range today  or  --range week  or  --days N"
                    )
                }
            } else if parsed.options["--days"] != nil {
                days = parsed.intOption("--days", default: 7, min: 1, max: 365)
            } else {
                days = 7
            }

            let limit = parsed.intOption("--limit", default: 50)
            guard let endDate = cal.date(byAdding: .day, value: days, to: startDay) else {
                throw ICloudCLIError.executionFailed(message: "Failed to compute calendar date window.", hint: nil)
            }

            let predicate = store.predicateForEvents(withStart: startDay, end: endDate, calendars: nil)
            let rawEvents = store.events(matching: predicate)
                .sorted { $0.startDate < $1.startDate }
            let sliced = Array(rawEvents.prefix(limit))
            let events = sliced.map { makeDTO($0, calendar: cal) }
            emitSources(events, rawEvents: sliced)
            let summary = ICloudFormatter.listSummary(count: events.count, singular: "event", limit: limit)
            try CLIOutput.emit(
                data: events,
                summary: summary,
                ids: events.map(\.id),
                count: events.count,
                parsed: parsed
            ) {
                guard !events.isEmpty else { return "No matches (0)." }
                var lines = events.map { e in
                    let loc = e.location.map { " @ \($0)" } ?? ""
                    return "\(e.start) | \(e.title) [\(e.calendar)]\(loc) (\(e.id))"
                }
                lines.append(summary)
                return lines.joined(separator: "\n")
            }

        case "add":
            try parsed.validateAllowed(
                flags: ["--dry-run"],
                options: ["--title", "--start", "--end", "--calendar", "--location", "--notes"],
                command: "calendar add",
                helpCommand: "icloud calendar --help"
            )
            guard let title = parsed.options["--title"]?.trimmingCharacters(in: .whitespacesAndNewlines),
                  !title.isEmpty,
                  let startRaw = parsed.options["--start"]?.trimmingCharacters(in: .whitespacesAndNewlines),
                  let startParsed = ICloudDateParser.parseWhen(startRaw)
            else {
                throw ICloudCLIError.usage(
                    message: "Missing or invalid --title or --start for 'calendar add'. Nothing was created.",
                    hint: "Try: icloud calendar add --title \"Dentist\" --start \"2026-12-26T10:00:00Z\""
                )
            }

            let cal = Calendar.current
            let parsedEndDate: Date?
            if let endRaw = parsed.options["--end"]?.trimmingCharacters(in: .whitespacesAndNewlines), !endRaw.isEmpty {
                guard let endParsed = ICloudDateParser.parseWhen(endRaw, calendar: cal) else {
                    throw ICloudCLIError.usage(
                        message: "Invalid --end timestamp '\(endRaw)'. Nothing was created.",
                        hint: "Try: --end \"2026-12-26T11:00:00Z\" or \"YYYY-MM-DD HH:MM\""
                    )
                }
                parsedEndDate = endParsed.date
            } else {
                parsedEndDate = nil
            }

            let displayEndDate: Date
            let eventKitEndDate: Date
            if startParsed.isAllDay {
                let bounds = ICloudDateParser.resolveAllDayBounds(
                    start: startParsed.date,
                    exclusiveEnd: parsedEndDate,
                    calendar: cal
                )
                displayEndDate = bounds.exclusiveEnd
                eventKitEndDate = bounds.eventKitInclusiveEnd
            } else {
                let resolved = parsedEndDate ?? startParsed.date.addingTimeInterval(3600)
                displayEndDate = resolved
                eventKitEndDate = resolved
            }

            let targetCalendar: EKCalendar?
            if let calName = parsed.options["--calendar"]?.trimmingCharacters(in: .whitespacesAndNewlines), !calName.isEmpty {
                guard let matched = store.calendars(for: .event).first(where: {
                    $0.title.caseInsensitiveCompare(calName) == .orderedSame || $0.calendarIdentifier == calName
                }) else {
                    throw ICloudCLIError.notFound(
                        message: "Calendar not found: \(calName). Nothing was created.",
                        hint: "Try: icloud calendar list --range week"
                    )
                }
                targetCalendar = matched
            } else {
                targetCalendar = store.defaultCalendarForNewEvents
            }

            let startStr = startParsed.isAllDay
                ? ICloudDateParser.formatDateOnly(startParsed.date, calendar: cal)
                : ICloudDateParser.formatRFC3339Local(startParsed.date)
            let endStr = startParsed.isAllDay
                ? ICloudDateParser.formatDateOnly(displayEndDate, calendar: cal)
                : ICloudDateParser.formatRFC3339Local(displayEndDate)

            if parsed.isDryRun {
                let preview = ICloudDryRunCalendarAdd(
                    title: title,
                    start: startStr,
                    end: endStr,
                    calendar: targetCalendar?.title
                )
                try CLIOutput.emit(data: preview, summary: "Dry run: would add event '\(title)' (nothing created)", parsed: parsed) {
                    "Dry run: would add event '\(title)' at \(startStr). Nothing was created."
                }
                return
            }

            let event = EKEvent(eventStore: store)
            event.title = title
            event.startDate = startParsed.date
            event.endDate = eventKitEndDate
            event.isAllDay = startParsed.isAllDay
            event.location = parsed.options["--location"]
            event.notes = parsed.options["--notes"]
            event.calendar = targetCalendar

            try store.save(event, span: .thisEvent)
            let dto = makeDTO(event, calendar: cal)
            let added = ICloudCalendarAddResult(
                id: dto.id,
                calendar: dto.calendar,
                title: dto.title,
                start: dto.start,
                end: dto.end,
                allDay: dto.allDay,
                deepLink: dto.deepLink
            )
            try CLIOutput.emit(data: added, summary: "Added event '\(added.title)' (\(added.start))", ids: [added.id], count: 1, parsed: parsed) {
                "Added event: \(added.title) (\(added.start)) [\(added.id)]"
            }

        default:
            break
        }
    }

    static func openItem(id: String, parsed: ICloudParsedArgs) throws {
        let url: URL
        if id.hasPrefix("ical://"), let direct = URL(string: id) {
            url = direct
        } else if let built = MacDeepLink.calendarEvent(identifier: id) {
            url = built
        } else {
            throw ICloudCLIError.usage(
                message: "Invalid calendar event identifier: \(id)",
                hint: "Try: icloud calendar list --range week"
            )
        }
        try ProcessRunner.openURL(url)
        let result = ICloudOpenResult(id: id, url: url.absoluteString, opened: true)
        try CLIOutput.emit(data: result, summary: "Opened \(url.absoluteString)", ids: [id], count: 1, parsed: parsed) {
            "Opened \(url.absoluteString)"
        }
    }

    private static func makeDTO(_ event: EKEvent, calendar: Calendar) -> ICloudCalendarEvent {
        let eventID = event.eventIdentifier ?? UUID().uuidString
        let startStr: String
        let endStr: String
        if event.isAllDay {
            startStr = ICloudDateParser.formatDateOnly(event.startDate, calendar: calendar)
            let exclusiveEnd = ICloudDateParser.exclusiveAllDayEnd(fromEventKitEnd: event.endDate, calendar: calendar)
            endStr = ICloudDateParser.formatDateOnly(exclusiveEnd, calendar: calendar)
        } else {
            startStr = ICloudDateParser.formatRFC3339Local(event.startDate)
            endStr = ICloudDateParser.formatRFC3339Local(event.endDate)
        }
        return ICloudCalendarEvent(
            id: eventID,
            calendarID: event.calendar?.calendarIdentifier ?? "",
            calendar: event.calendar?.title ?? "Calendar",
            title: event.title ?? "(Untitled)",
            start: startStr,
            end: endStr,
            allDay: event.isAllDay,
            location: event.location?.isEmpty == true ? nil : event.location,
            notes: ICloudFormatter.clipSnippet(event.notes),
            recurring: event.hasRecurrenceRules,
            deepLink: MacDeepLink.calendarEvent(identifier: eventID)?.absoluteString
        )
    }

    private static func emitSources(_ events: [ICloudCalendarEvent], rawEvents: [EKEvent]) {
        let entries = zip(events, rawEvents).compactMap { (dto, raw) -> GhostSourceEntry? in
            GhostSourceEntry(
                app: "icloud",
                id: "calendar:\(dto.id)",
                how: .listed,
                title: dto.title,
                from: dto.calendar,
                at: Int64(raw.startDate.timeIntervalSince1970 * 1000.0),
                text: dto.location ?? dto.notes
            )
        }
        GhostSourcesWriter.appendFromEnvironment(entries)
    }
}
