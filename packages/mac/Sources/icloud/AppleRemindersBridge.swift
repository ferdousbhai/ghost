import EventKit
import Foundation
import GhostCore

enum AppleRemindersBridge {
    static func run(subargs: [String], parsed: ICloudParsedArgs) async throws {
        guard let sub = subargs.first else {
            throw ICloudCLIError.usage(
                message: "Missing reminders verb.",
                hint: "Try: icloud reminders list"
            )
        }
        let args = Array(subargs.dropFirst())

        if sub == "open" {
            try parsed.validateAllowed(command: "reminders open", helpCommand: "icloud reminders --help")
            guard let id = args.first?.trimmingCharacters(in: .whitespacesAndNewlines), !id.isEmpty else {
                throw ICloudCLIError.usage(
                    message: "Missing reminder id for 'reminders open'.",
                    hint: "Try: icloud reminders open <id>"
                )
            }
            try openItem(id: id, parsed: parsed)
            return
        }

        switch sub {
        case "list", "add", "edit":
            break
        case "today":
            throw ICloudCLIError.usage(
                message: "Unknown reminders verb 'today'.",
                hint: "Try: icloud reminders list --due-before tomorrow"
            )
        case "complete":
            let sample = args.first ?? "<id>"
            throw ICloudCLIError.usage(
                message: "Unknown reminders verb 'complete'. Nothing was changed.",
                hint: "Try: icloud reminders edit \(sample) --done"
            )
        case "uncomplete":
            let sample = args.first ?? "<id>"
            throw ICloudCLIError.usage(
                message: "Unknown reminders verb 'uncomplete'. Nothing was changed.",
                hint: "Try: icloud reminders edit \(sample) --undone"
            )
        case "create":
            throw ICloudCLIError.usage(
                message: "Unknown reminders verb 'create'. Nothing was created.",
                hint: "Try: icloud reminders add \"<title>\" [--list <name>] [--due <when>]"
            )
        default:
            throw ICloudCLIError.usage(
                message: "Unknown reminders verb '\(sub)'. Nothing was changed.",
                hint: "Try: icloud reminders --help"
            )
        }

        let store = EKEventStore()
        let granted = try await store.requestFullAccessToReminders()
        guard granted else {
            throw ICloudCLIError.tccDenied(app: "Reminders")
        }

        switch sub {
        case "list":
            try parsed.validateAllowed(
                flags: ["--done", "--include-done", "--all"],
                options: ["--list", "--due-before", "--due-after", "--limit"],
                command: "reminders list",
                helpCommand: "icloud reminders --help"
            )
            let onlyDone = parsed.flags.contains("--done")
            let includeDone = parsed.flags.contains("--include-done") || parsed.flags.contains("--all")
            let limit = parsed.intOption("--limit", default: 50)
            let calendars = try resolveCalendars(store: store, listName: parsed.options["--list"])

            let dueBeforeMs: Int64?
            if let raw = parsed.options["--due-before"], !raw.isEmpty {
                guard let parsedWhen = ICloudDateParser.parseWhen(raw) else {
                    throw ICloudCLIError.usage(
                        message: "Invalid --due-before '\(raw)'.",
                        hint: "Try: --due-before tomorrow  or  --due-before 2026-12-31"
                    )
                }
                dueBeforeMs = Int64(parsedWhen.date.timeIntervalSince1970 * 1000.0)
            } else {
                dueBeforeMs = nil
            }

            let dueAfterMs: Int64?
            if let raw = parsed.options["--due-after"], !raw.isEmpty {
                guard let parsedWhen = ICloudDateParser.parseWhen(raw) else {
                    throw ICloudCLIError.usage(
                        message: "Invalid --due-after '\(raw)'.",
                        hint: "Try: --due-after today  or  --due-after 2026-12-25"
                    )
                }
                dueAfterMs = Int64(parsedWhen.date.timeIntervalSince1970 * 1000.0)
            } else {
                dueAfterMs = nil
            }

            let predicate: NSPredicate
            if onlyDone || includeDone {
                predicate = store.predicateForReminders(in: calendars)
            } else {
                predicate = store.predicateForIncompleteReminders(
                    withDueDateStarting: nil,
                    ending: nil,
                    calendars: calendars
                )
            }

            var reminders = await fetchReminderDTOs(store: store, matching: predicate)
            if onlyDone && !includeDone {
                reminders = reminders.filter(\.done)
            }
            if let before = dueBeforeMs {
                reminders = reminders.filter { dto in
                    guard let dueAt = dto.dueAt else { return false }
                    return dueAt < before
                }
            }
            if let after = dueAfterMs {
                reminders = reminders.filter { dto in
                    guard let dueAt = dto.dueAt else { return false }
                    return dueAt >= after
                }
            }

            let sorted = Array(sortReminders(reminders).prefix(limit))
            emitSources(sorted)
            let summary = ICloudFormatter.listSummary(count: sorted.count, singular: "reminder", limit: limit)
            try CLIOutput.emit(
                data: sorted,
                summary: summary,
                ids: sorted.map(\.id),
                count: sorted.count,
                parsed: parsed
            ) {
                guard !sorted.isEmpty else { return "No matches (0)." }
                var lines = sorted.map { r in
                    let mark = r.done ? "[x]" : "[ ]"
                    let due = r.due.map { " (due \($0))" } ?? ""
                    return "\(mark) \(r.title)\(due) [\(r.list)] (\(r.id))"
                }
                lines.append(summary)
                return lines.joined(separator: "\n")
            }

        case "add":
            try parsed.validateAllowed(
                flags: ["--dry-run"],
                options: ["--title", "--list", "--due", "--notes", "--priority"],
                command: "reminders add",
                helpCommand: "icloud reminders --help"
            )
            let positionalTitle = args.joined(separator: " ").trimmingCharacters(in: .whitespacesAndNewlines)
            let optTitle = parsed.options["--title"]?.trimmingCharacters(in: .whitespacesAndNewlines) ?? ""
            let title = !optTitle.isEmpty ? optTitle : positionalTitle
            guard !title.isEmpty else {
                throw ICloudCLIError.usage(
                    message: "Missing reminder title for 'reminders add'. Nothing was created.",
                    hint: "Try: icloud reminders add \"Buy milk\" [--list Groceries] [--due tomorrow]"
                )
            }

            let targetList: EKCalendar
            if let listName = parsed.options["--list"]?.trimmingCharacters(in: .whitespacesAndNewlines), !listName.isEmpty {
                guard let matched = store.calendars(for: .reminder).first(where: {
                    $0.title.caseInsensitiveCompare(listName) == .orderedSame
                }) else {
                    throw ICloudCLIError.notFound(
                        message: "Reminders list not found: \(listName). Nothing was created.",
                        hint: "Try: icloud reminders list"
                    )
                }
                targetList = matched
            } else if let fallback = store.defaultCalendarForNewReminders() ?? store.calendars(for: .reminder).first {
                targetList = fallback
            } else {
                throw ICloudCLIError.executionFailed(message: "No Reminders list available.", hint: nil)
            }

            let dueComponents: DateComponents?
            if let dueRaw = parsed.options["--due"]?.trimmingCharacters(in: .whitespacesAndNewlines), !dueRaw.isEmpty {
                guard let comps = parseDueComponents(dueRaw) else {
                    throw ICloudCLIError.usage(
                        message: "Invalid --due value '\(dueRaw)'. Nothing was created.",
                        hint: "Try: --due \"2026-12-26 09:00\" | \"tomorrow\" | \"2026-12-26T09:00:00Z\""
                    )
                }
                dueComponents = comps
            } else {
                dueComponents = nil
            }

            var priorityVal: Int?
            if let rawPrio = parsed.options["--priority"] {
                guard let parsedPrio = ICloudReminderItem.ekPriority(from: rawPrio) else {
                    throw ICloudCLIError.usage(
                        message: "Invalid --priority '\(rawPrio)'. Nothing was created.",
                        hint: "Try: --priority high | medium | low"
                    )
                }
                priorityVal = parsedPrio
            }

            if parsed.isDryRun {
                let preview = ICloudDryRunReminderWrite(
                    action: "add",
                    title: title,
                    list: targetList.title,
                    due: parsed.options["--due"],
                    done: false
                )
                try CLIOutput.emit(data: preview, summary: "Dry run: would add reminder '\(title)' (nothing created)", parsed: parsed) {
                    "Dry run: would add reminder '\(title)' in \(targetList.title). Nothing was created."
                }
                return
            }

            let reminder = EKReminder(eventStore: store)
            reminder.title = title
            reminder.notes = parsed.options["--notes"]
            reminder.calendar = targetList
            if let priorityVal {
                reminder.priority = priorityVal
            }
            if let dueComponents {
                reminder.dueDateComponents = dueComponents
            }

            try store.save(reminder, commit: true)
            let dto = makeDTO(reminder)
            let result = ICloudReminderWriteResult(
                id: dto.id,
                title: dto.title,
                list: dto.list,
                done: dto.done,
                changed: true,
                deepLink: dto.deepLink
            )
            try CLIOutput.emit(data: result, summary: "Added reminder '\(dto.title)'", ids: [dto.id], count: 1, parsed: parsed) {
                "Added reminder: \(dto.title) [\(dto.list)] (\(dto.id))"
            }

        case "edit":
            try parsed.validateAllowed(
                flags: ["--done", "--undone", "--no-due", "--dry-run"],
                options: ["--title", "--due", "--notes", "--priority"],
                command: "reminders edit",
                helpCommand: "icloud reminders --help"
            )
            guard let id = args.first?.trimmingCharacters(in: .whitespacesAndNewlines), !id.isEmpty else {
                throw ICloudCLIError.usage(
                    message: "Missing reminder id for 'reminders edit'. Nothing was changed.",
                    hint: "Try: icloud reminders edit <id> --done"
                )
            }
            let setDone = parsed.flags.contains("--done")
            let setUndone = parsed.flags.contains("--undone")
            if setDone && setUndone {
                throw ICloudCLIError.usage(
                    message: "Cannot pass both --done and --undone. Nothing was changed.",
                    hint: "Try: icloud reminders edit \(id) --done"
                )
            }
            let newTitle = parsed.options["--title"]?.trimmingCharacters(in: .whitespacesAndNewlines)
            let newNotes = parsed.options["--notes"]
            let newDueRaw = parsed.options["--due"]?.trimmingCharacters(in: .whitespacesAndNewlines)
            let clearDue = parsed.flags.contains("--no-due")
            let newPriorityRaw = parsed.options["--priority"]

            guard setDone || setUndone || (newTitle != nil && !newTitle!.isEmpty) || newNotes != nil || newDueRaw != nil || clearDue || newPriorityRaw != nil else {
                throw ICloudCLIError.usage(
                    message: "Specify at least one field to change (--done, --undone, --title, --due, --no-due, --notes, --priority). Nothing was changed.",
                    hint: "Try: icloud reminders edit \(id) --done"
                )
            }

            var newDueComps: DateComponents?
            if let newDueRaw, !newDueRaw.isEmpty {
                guard let comps = parseDueComponents(newDueRaw) else {
                    throw ICloudCLIError.usage(
                        message: "Invalid --due value '\(newDueRaw)'. Nothing was changed.",
                        hint: "Try: --due \"2026-12-26 09:00\" | \"tomorrow\""
                    )
                }
                newDueComps = comps
            }

            var newPriorityVal: Int?
            if let newPriorityRaw {
                guard let parsedPrio = ICloudReminderItem.ekPriority(from: newPriorityRaw) else {
                    throw ICloudCLIError.usage(
                        message: "Invalid --priority '\(newPriorityRaw)'. Nothing was changed.",
                        hint: "Try: --priority high | medium | low"
                    )
                }
                newPriorityVal = parsedPrio
            }

            guard let reminder = await findReminder(store: store, id: id) else {
                throw ICloudCLIError.notFound(
                    message: "Reminder not found: \(id). Nothing was changed.",
                    hint: "Try: icloud reminders list --include-done"
                )
            }

            if parsed.isDryRun {
                let targetDone: Bool? = setDone ? true : (setUndone ? false : nil)
                let preview = ICloudDryRunReminderWrite(
                    action: "edit",
                    id: reminder.calendarItemIdentifier,
                    title: newTitle ?? reminder.title,
                    list: reminder.calendar?.title,
                    due: newDueRaw,
                    done: targetDone
                )
                try CLIOutput.emit(data: preview, summary: "Dry run: would edit reminder \(id) (nothing changed)", parsed: parsed) {
                    "Dry run: would edit reminder '\(reminder.title ?? id)'. Nothing was changed."
                }
                return
            }

            var changed = false
            if setDone && !reminder.isCompleted {
                reminder.isCompleted = true
                reminder.completionDate = Date()
                changed = true
            } else if setUndone && reminder.isCompleted {
                reminder.isCompleted = false
                reminder.completionDate = nil
                changed = true
            }
            if let newTitle, !newTitle.isEmpty, reminder.title != newTitle {
                reminder.title = newTitle
                changed = true
            }
            if let newNotes, reminder.notes != newNotes {
                reminder.notes = newNotes.isEmpty ? nil : newNotes
                changed = true
            }
            if clearDue && reminder.dueDateComponents != nil {
                reminder.dueDateComponents = nil
                changed = true
            } else if let newDueComps {
                reminder.dueDateComponents = newDueComps
                changed = true
            }
            if let newPriorityVal, reminder.priority != newPriorityVal {
                reminder.priority = newPriorityVal
                changed = true
            }

            if changed {
                try store.save(reminder, commit: true)
            }

            let dto = makeDTO(reminder)
            let result = ICloudReminderWriteResult(
                id: dto.id,
                title: dto.title,
                list: dto.list,
                done: dto.done,
                changed: changed,
                deepLink: dto.deepLink
            )
            let summary = dto.done ? "Completed reminder '\(dto.title)'" : "Updated reminder '\(dto.title)'"
            try CLIOutput.emit(data: result, summary: summary, ids: [dto.id], count: 1, parsed: parsed) {
                "\(summary) (\(dto.id))"
            }

        default:
            break
        }
    }

    static func openItem(id: String, parsed: ICloudParsedArgs) throws {
        let url: URL
        if id.hasPrefix("x-apple-reminderkit://"), let direct = URL(string: id) {
            url = direct
        } else if let built = MacDeepLink.reminder(identifier: id) {
            url = built
        } else {
            throw ICloudCLIError.usage(
                message: "Invalid reminder identifier: \(id)",
                hint: "Try: icloud reminders list"
            )
        }
        try ProcessRunner.openURL(url)
        let result = ICloudOpenResult(id: id, url: url.absoluteString, opened: true)
        try CLIOutput.emit(data: result, summary: "Opened \(url.absoluteString)", ids: [id], count: 1, parsed: parsed) {
            "Opened \(url.absoluteString)"
        }
    }

    private static func resolveCalendars(store: EKEventStore, listName: String?) throws -> [EKCalendar]? {
        guard let listName, !listName.isEmpty else { return nil }
        let matched = store.calendars(for: .reminder).filter {
            $0.title.caseInsensitiveCompare(listName) == .orderedSame
        }
        guard !matched.isEmpty else {
            throw ICloudCLIError.notFound(
                message: "Reminders list not found: \(listName)",
                hint: "Try: icloud reminders list"
            )
        }
        return matched
    }

    private static func fetchReminderDTOs(store: EKEventStore, matching predicate: NSPredicate) async -> [ICloudReminderItem] {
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

    private static func makeDTO(_ reminder: EKReminder) -> ICloudReminderItem {
        let id = reminder.calendarItemIdentifier
        let comps = reminder.dueDateComponents
        let allDay = comps != nil && comps?.hour == nil
        let dueDate: Date? = comps.flatMap { Calendar.current.date(from: $0) }
        let dueText = dueDate.map { ICloudDateParser.formatReminderDue($0, allDay: allDay) }
        let dueAt = dueDate.map { Int64($0.timeIntervalSince1970 * 1000.0) }

        return ICloudReminderItem(
            id: id,
            title: reminder.title ?? "(Untitled)",
            list: reminder.calendar?.title ?? "Reminders",
            due: dueText,
            dueAt: dueAt,
            allDay: allDay,
            priority: ICloudReminderItem.priorityString(from: reminder.priority),
            notes: ICloudFormatter.clipSnippet(reminder.notes),
            done: reminder.isCompleted,
            deepLink: MacDeepLink.reminder(identifier: id)?.absoluteString
        )
    }

    private static func sortReminders(_ items: [ICloudReminderItem]) -> [ICloudReminderItem] {
        items.sorted { lhs, rhs in
            if lhs.done != rhs.done {
                return !lhs.done
            }
            switch (lhs.dueAt, rhs.dueAt) {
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
        guard let parsed = ICloudDateParser.parseWhen(raw) else { return nil }
        let cal = Calendar.current
        if parsed.isAllDay {
            return cal.dateComponents([.year, .month, .day], from: parsed.date)
        }
        return cal.dateComponents([.year, .month, .day, .hour, .minute, .second, .timeZone], from: parsed.date)
    }

    private static func emitSources(_ reminders: [ICloudReminderItem]) {
        let entries = reminders.compactMap { r -> GhostSourceEntry? in
            GhostSourceEntry(
                app: "icloud",
                id: "reminders:\(r.id)",
                how: .listed,
                title: r.title,
                from: r.list,
                at: r.dueAt,
                text: r.notes
            )
        }
        GhostSourcesWriter.appendFromEnvironment(entries)
    }
}
