import Contacts
import Foundation
import GhostCore

enum AppleContactsBridge {
    static func run(subargs: [String], parsed: ICloudParsedArgs) async throws {
        guard let sub = subargs.first else {
            throw ICloudCLIError.usage(
                message: "Missing contacts verb.",
                hint: "Try: icloud contacts list  or  icloud contacts search \"<query>\""
            )
        }
        let args = Array(subargs.dropFirst())
        let query = args.joined(separator: " ").trimmingCharacters(in: .whitespacesAndNewlines)

        switch sub {
        case "list":
            try parsed.validateAllowed(options: ["--limit"], command: "contacts list", helpCommand: "icloud contacts --help")
        case "search":
            try parsed.validateAllowed(options: ["--limit"], command: "contacts search", helpCommand: "icloud contacts --help")
            guard !query.isEmpty else {
                throw ICloudCLIError.usage(
                    message: "Missing search query for 'contacts search'.",
                    hint: "Try: icloud contacts search \"<query>\" --limit 25"
                )
            }
        default:
            throw ICloudCLIError.usage(
                message: "Unknown contacts verb '\(sub)'.",
                hint: "Try: icloud contacts list  or  icloud contacts search \"<query>\""
            )
        }

        let limit = parsed.intOption("--limit", default: 25)
        let store = CNContactStore()
        let granted = try await store.requestAccess(for: .contacts)
        guard granted else {
            throw ICloudCLIError.tccDenied(app: "Contacts")
        }

        let keys: [CNKeyDescriptor] = [
            CNContactIdentifierKey as CNKeyDescriptor,
            CNContactGivenNameKey as CNKeyDescriptor,
            CNContactFamilyNameKey as CNKeyDescriptor,
            CNContactOrganizationNameKey as CNKeyDescriptor,
            CNContactEmailAddressesKey as CNKeyDescriptor,
            CNContactPhoneNumbersKey as CNKeyDescriptor,
        ]

        var matched: [CNContact] = []
        if query.isEmpty {
            let request = CNContactFetchRequest(keysToFetch: keys)
            request.sortOrder = .familyName
            try store.enumerateContacts(with: request) { contact, stop in
                matched.append(contact)
                if matched.count >= limit {
                    stop.pointee = true
                }
            }
        } else {
            matched = try store.unifiedContacts(
                matching: CNContact.predicateForContacts(matchingName: query),
                keysToFetch: keys
            )
            if matched.isEmpty {
                let needle = query.lowercased()
                let needleDigits = query.filter(\.isNumber)
                let request = CNContactFetchRequest(keysToFetch: keys)
                request.sortOrder = .familyName
                try store.enumerateContacts(with: request) { contact, stop in
                    let emails = contact.emailAddresses.map { ($0.value as String).lowercased() }
                    let phones = contact.phoneNumbers.map { $0.value.stringValue }
                    let org = contact.organizationName.lowercased()
                    let phoneHit = phones.contains { raw in
                        if raw.lowercased().contains(needle) { return true }
                        if needleDigits.count >= 4 {
                            return raw.filter(\.isNumber).contains(needleDigits)
                        }
                        return false
                    }
                    if emails.contains(where: { $0.contains(needle) }) || phoneHit || org.contains(needle) {
                        matched.append(contact)
                        if matched.count >= limit {
                            stop.pointee = true
                        }
                    }
                }
            }
        }

        let dtos = matched.prefix(limit).map { c -> ICloudContactItem in
            let fullName = [c.givenName, c.familyName]
                .filter { !$0.isEmpty }
                .joined(separator: " ")
            let displayName = fullName.isEmpty
                ? (c.organizationName.isEmpty ? "(Unnamed)" : c.organizationName)
                : fullName
            let phones = c.phoneNumbers.map { labeled -> ICloudContactPhone in
                let rawLabel = labeled.label.map { CNLabeledValue<NSString>.localizedString(forLabel: $0) } ?? "other"
                let cleanLabel = rawLabel.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
                return ICloudContactPhone(
                    label: cleanLabel.isEmpty ? "other" : cleanLabel,
                    value: labeled.value.stringValue
                )
            }
            return ICloudContactItem(
                id: c.identifier,
                name: displayName,
                first: c.givenName,
                last: c.familyName,
                company: c.organizationName.isEmpty ? nil : c.organizationName,
                emails: c.emailAddresses.map { $0.value as String },
                phones: phones
            )
        }

        let entries = dtos.compactMap { c -> GhostSourceEntry? in
            let detail = (c.emails + c.phones.map(\.value)).joined(separator: ", ")
            return GhostSourceEntry(
                app: "icloud",
                id: "contacts:\(c.id)",
                how: .listed,
                title: c.name,
                from: c.company,
                at: nil,
                text: detail.isEmpty ? nil : detail
            )
        }
        GhostSourcesWriter.appendFromEnvironment(entries)

        let summary = ICloudFormatter.listSummary(count: dtos.count, singular: "contact", limit: limit)
        try CLIOutput.emit(
            data: dtos,
            summary: summary,
            ids: dtos.map(\.id),
            count: dtos.count,
            parsed: parsed
        ) {
            guard !dtos.isEmpty else { return "No matches (0)." }
            var lines = dtos.map { c in
                let info = (c.emails + c.phones.map(\.value)).joined(separator: ", ")
                return "\(c.name)\(info.isEmpty ? "" : " — \(info)")"
            }
            lines.append(summary)
            return lines.joined(separator: "\n")
        }
    }
}
