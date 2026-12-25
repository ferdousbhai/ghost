import EventKit
import Foundation
import GhostCore

enum AppleRemindersBridge {
    static func run(subargs: [String], parsed: ParsedArgs) async throws {
        guard let sub = subargs.first else {
            throw CLIError.usage("Usage: ghost-apple reminders <list|today|add|complete|uncomplete|open> ...")
        }
        let args = Array(subargs.dropFirst())

        if sub == "open" {
            guard let id = args.first, !id.isEmpty else {
                throw CLIError.usage("Usage: ghost-apple reminders open <id> [--json]")
            }
            let url: URL
            if id.hasPrefix("x-apple-reminderkit://"), let direct = URL(string: id) {
                url = direct
            } else if let built = MacDeepLink.reminder(identifier: id) {
                url = built
            } else {
                throw CLIError.usage("Invalid reminder identifier: \(id)")
            }
            try ProcessRunner.openURL(url)
            let result = AppleActionResult(ok: true, action: "open", target: url.absoluteString, detail: nil)
            if parsed.isJSON {
                try CLIOutput.printJSON(result)
            } else {
                print("Opened \(url.absoluteString)")
            }
            return
        }

        let store = EKEventStore()
        let granted = try await store.requestFullAccessToReminders()
        guard granted else {
            throw CLIError.executionFailed("Reminders access denied by TCC. Grant Reminders access to ghost-apple in System Settings > Privacy & Security.")
        }

        switch sub {
        case "list":
            let includeAll = parsed.flags.contains("--all")
            let calendars = try resolveCalendars(store: store, listName: parsed.options["--list"])
            let predicate: NSPredicate
            if includeAll {
                predicate = store.predicateForReminders(in: calendars)
            } else {
                predicate = store.predicateForIncompleteReminders(
                    withDueDateStarting: nil,
                    ending: nil,
                    calendars: calendars
                )
            }
            let reminders = sortReminders(await fetchReminderDTOs(store: store, matching: predicate))
            emitSources(reminders)
            try render(reminders: reminders, json: parsed.isJSON)

        case "today":
            let cal = Calendar.current
            let startOfDay = cal.startOfDay(for: Date())
            guard let startOfTomorrow = cal.date(byAdding: .day, value: 1, to: startOfDay) else {
                throw CLIError.executionFailed("Failed to compute end of day.")
            }
            let endOfTodayMs = Int64(startOfTomorrow.timeIntervalSince1970 * 1000.0)
            let predicate = store.predicateForIncompleteReminders(
                withDueDateStarting: nil,
                ending: startOfTomorrow,
                calendars: nil
            )
            let fetched = await fetchReminderDTOs(store: store, matching: predicate)
            let dueTodayOrOverdue = sortReminders(fetched.filter { dto in
                guard let dueMs = dto.dueAtMs else { return false }
                return dueMs < endOfTodayMs
            })
            emitSources(dueTodayOrOverdue)
            try render(reminders: dueTodayOrOverdue, json: parsed.isJSON)

        case "add":
            guard let title = parsed.options["--title"]?.trimmingCharacters(in: .whitespacesAndNewlines),
                  !title.isEmpty
            else {
                throw CLIError.usage("Usage: ghost-apple reminders add --title <t> [--list <name>] [--due <iso8601>] [--notes <text>] [--priority <0-9>] [--json]")
            }

            let reminder = EKReminder(eventStore: store)
            reminder.title = title
            reminder.notes = parsed.options["--notes"]
            if parsed.options["--priority"] != nil {
                reminder.priority = max(0, min(parsed.intOption("--priority", default: 0), 9))
            }

            if let listName = parsed.options["--list"], !listName.isEmpty {
                guard let matched = store.calendars(for: .reminder).first(where: {
                    $0.title.caseInsensitiveCompare(listName) == .orderedSame
                }) else {
                    throw CLIError.executionFailed("Reminders list not found: \(listName)")
                }
                reminder.calendar = matched
            } else if let fallback = store.defaultCalendarForNewReminders() ?? store.calendars(for: .reminder).first {
                reminder.calendar = fallback
            } else {
                throw CLIError.executionFailed("No Reminders list available.")
            }

            if let dueRaw = parsed.options["--due"], !dueRaw.isEmpty {
                guard let components = parseDueComponents(dueRaw) else {
                    throw CLIError.usage("Invalid --due ISO-8601 date/timestamp: \(dueRaw)")
                }
                reminder.dueDateComponents = components
            }

            try store.save(reminder, commit: true)
            let dto = makeDTO(reminder)
            emitSources([dto])
            if parsed.isJSON {
                try CLIOutput.printJSON(dto)
            } else {
                let due = dto.dueISO.map { " (due \($0))" } ?? ""
                print("Added reminder: \(dto.title)\(due) [\(dto.list)] (\(dto.id))")
            }

        case "complete", "uncomplete":
            guard let id = args.first?.trimmingCharacters(in: .whitespacesAndNewlines), !id.isEmpty else {
                throw CLIError.usage("Usage: ghost-apple reminders \(sub) <id> [--json]")
            }
            guard let reminder = await findReminder(store: store, id: id) else {
                throw CLIError.executionFailed("Reminder not found: \(id)")
            }
            let markCompleted = (sub == "complete")
            reminder.isCompleted = markCompleted
            reminder.completionDate = markCompleted ? Date() : nil
            try store.save(reminder, commit: true)

            let dto = makeDTO(reminder)
            let result = AppleReminderActionResult(
                ok: true,
                action: sub,
                id: dto.id,
                isCompleted: dto.isCompleted,
                reminder: dto
            )
            if parsed.isJSON {
                try CLIOutput.printJSON(result)
            } else if markCompleted {
                print("Completed reminder: \(dto.title) [\(dto.id)]")
            } else {
                print("Marked reminder incomplete: \(dto.title) [\(dto.id)]")
            }

        default:
            throw CLIError.usage("Unknown reminders subcommand: \(sub)")
        }
    }

    private static func resolveCalendars(store: EKEventStore, listName: String?) throws -> [EKCalendar]? {
        guard let listName, !listName.isEmpty else { return nil }
        let matched = store.calendars(for: .reminder).filter {
            $0.title.caseInsensitiveCompare(listName) == .orderedSame
        }
        guard !matched.isEmpty else {
            throw CLIError.executionFailed("Reminders list not found: \(listName)")
        }
        return matched
    }

    private static func fetchReminderDTOs(store: EKEventStore, matching predicate: NSPredicate) async -> [AppleReminderDTO] {
        await withCheckedContinuation { continuation in
            _ = store.fetchReminders(matching: predicate) { reminders in
                let dtos = (reminders ?? []).map { makeDTO($0) }
                continuation.resume(returning: dtos)
            }
        }
    }

    private static func findReminder(store: EKEventStore, id: String) async -> EKReminder? {
        if let direct = store.calendarItem(withIdentifier: id) as? EKReminder {
            return direct
        }
        if let external = store.calendarItems(withExternalIdentifier: id).first(where: { $0 is EKReminder }) as? EKReminder {
            return external
        }
        let predicate = store.predicateForReminders(in: nil)
        let resolvedID: String? = await withCheckedContinuation { continuation in
            _ = store.fetchReminders(matching: predicate) { reminders in
                let match = (reminders ?? []).first { rem in
                    rem.calendarItemIdentifier == id || rem.calendarItemExternalIdentifier == id
                }
                continuation.resume(returning: match?.calendarItemIdentifier)
            }
        }
        guard let resolvedID else { return nil }
        return store.calendarItem(withIdentifier: resolvedID) as? EKReminder
    }

    private static func makeDTO(_ reminder: EKReminder) -> AppleReminderDTO {
        let formatter = ISO8601DateFormatter()
        formatter.formatOptions = [.withInternetDateTime]

        let id = reminder.calendarItemIdentifier
        let dueDate: Date? = reminder.dueDateComponents.flatMap { Calendar.current.date(from: $0) }
        let dueISO = dueDate.map { formatter.string(from: $0) }
        let dueAtMs = dueDate.map { Int64($0.timeIntervalSince1970 * 1000.0) }
        let completedAtMs = reminder.completionDate.map { Int64($0.timeIntervalSince1970 * 1000.0) }

        return AppleReminderDTO(
            id: id,
            title: reminder.title ?? "(Untitled)",
            list: reminder.calendar?.title ?? "Reminders",
            notes: reminder.notes,
            dueISO: dueISO,
            dueAtMs: dueAtMs,
            priority: reminder.priority,
            isCompleted: reminder.isCompleted,
            completedAtMs: completedAtMs,
            deepLink: MacDeepLink.reminder(identifier: id)?.absoluteString
        )
    }

    private static func sortReminders(_ items: [AppleReminderDTO]) -> [AppleReminderDTO] {
        items.sorted { lhs, rhs in
            if lhs.isCompleted != rhs.isCompleted {
                return !lhs.isCompleted
            }
            switch (lhs.dueAtMs, rhs.dueAtMs) {
            case (let a?, let b?) where a != b:
                return a < b
            case (_?, nil):
                return true
            case (nil, _?):
                return false
            default:
                return lhs.title.localizedCaseInsensitiveCompare(rhs.title) == .orderedAscending
            }
        }
    }

    private static func parseDueComponents(_ raw: String) -> DateComponents? {
        let trimmed = raw.trimmingCharacters(in: .whitespacesAndNewlines)
        let f1 = ISO8601DateFormatter()
        f1.formatOptions = [.withInternetDateTime, .withFractionalSeconds]
        if let date = f1.date(from: trimmed) {
            return Calendar.current.dateComponents([.year, .month, .day, .hour, .minute, .second, .timeZone], from: date)
        }
        let f2 = ISO8601DateFormatter()
        f2.formatOptions = [.withInternetDateTime]
        if let date = f2.date(from: trimmed) {
            return Calendar.current.dateComponents([.year, .month, .day, .hour, .minute, .second, .timeZone], from: date)
        }
        // Support date-only YYYY-MM-DD (all-day reminder due date).
        let parts = trimmed.split(separator: "-")
        if parts.count == 3,
           parts[0].count == 4, parts[1].count == 2, parts[2].count == 2,
           let year = Int(parts[0]), let month = Int(parts[1]), let day = Int(parts[2]),
           (1...12).contains(month), (1...31).contains(day) {
            return DateComponents(year: year, month: month, day: day)
        }
        return nil
    }

    private static func render(reminders: [AppleReminderDTO], json: Bool) throws {
        if json {
            try CLIOutput.printJSON(reminders)
        } else if reminders.isEmpty {
            print("No reminders found.")
        } else {
            for r in reminders {
                let mark = r.isCompleted ? "[x]" : "[ ]"
                let due = r.dueISO.map { " (due \($0))" } ?? ""
                print("\(mark) \(r.title)\(due) [\(r.list)] (\(r.id))")
            }
        }
    }

    private static func emitSources(_ reminders: [AppleReminderDTO]) {
        let entries = reminders.compactMap { r -> GhostSourceEntry? in
            GhostSourceEntry(
                app: "apple-reminders",
                id: r.deepLink ?? "reminder:\(r.id)",
                how: .listed,
                title: r.title,
                from: r.list,
                at: r.dueAtMs,
                text: r.notes
            )
        }
        GhostSourcesWriter.appendFromEnvironment(entries)
    }
}
