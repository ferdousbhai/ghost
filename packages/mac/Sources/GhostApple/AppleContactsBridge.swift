import Contacts
import Foundation
import GhostCore

enum AppleContactsBridge {
    struct ContactDTO: Codable {
        let id: String
        let name: String
        let organization: String?
        let emails: [String]
        let phones: [String]
    }

    static func run(subargs: [String], parsed: ParsedArgs) async throws {
        guard let sub = subargs.first, sub == "search" else {
            throw CLIError.usage("Usage: ghost-apple contacts search <query> [--limit N] [--json]")
        }
        let query = subargs.dropFirst().joined(separator: " ").trimmingCharacters(in: .whitespacesAndNewlines)
        guard !query.isEmpty else {
            throw CLIError.usage("Usage: ghost-apple contacts search <query> [--limit N] [--json]")
        }
        let limit = max(1, min(parsed.intOption("--limit", default: 25), 200))

        let store = CNContactStore()
        let granted = try await store.requestAccess(for: .contacts)
        guard granted else {
            throw CLIError.executionFailed("Contacts access denied by TCC. Grant Contacts access to ghost-apple in System Settings > Privacy & Security.")
        }

        let keys: [CNKeyDescriptor] = [
            CNContactIdentifierKey as CNKeyDescriptor,
            CNContactGivenNameKey as CNKeyDescriptor,
            CNContactFamilyNameKey as CNKeyDescriptor,
            CNContactOrganizationNameKey as CNKeyDescriptor,
            CNContactEmailAddressesKey as CNKeyDescriptor,
            CNContactPhoneNumbersKey as CNKeyDescriptor,
        ]

        var matched = try store.unifiedContacts(
            matching: CNContact.predicateForContacts(matchingName: query),
            keysToFetch: keys
        )

        // Fallback scan for email / phone / organization queries.
        if matched.isEmpty {
            let needle = query.lowercased()
            let request = CNContactFetchRequest(keysToFetch: keys)
            try store.enumerateContacts(with: request) { contact, stop in
                let emails = contact.emailAddresses.map { ($0.value as String).lowercased() }
                let phones = contact.phoneNumbers.map { $0.value.stringValue.lowercased() }
                let org = contact.organizationName.lowercased()
                if emails.contains(where: { $0.contains(needle) })
                    || phones.contains(where: { $0.contains(needle) })
                    || org.contains(needle) {
                    matched.append(contact)
                    if matched.count >= limit {
                        stop.pointee = true
                    }
                }
            }
        }

        let dtos = matched.prefix(limit).map { c -> ContactDTO in
            let fullName = [c.givenName, c.familyName]
                .filter { !$0.isEmpty }
                .joined(separator: " ")
            let displayName = fullName.isEmpty ? (c.organizationName.isEmpty ? "(Unnamed)" : c.organizationName) : fullName
            return ContactDTO(
                id: c.identifier,
                name: displayName,
                organization: c.organizationName.isEmpty ? nil : c.organizationName,
                emails: c.emailAddresses.map { $0.value as String },
                phones: c.phoneNumbers.map { $0.value.stringValue }
            )
        }

        let entries = dtos.compactMap { c -> GhostSourceEntry? in
            let detail = (c.emails + c.phones).joined(separator: ", ")
            return GhostSourceEntry(
                app: "apple-contacts",
                id: "contact:\(c.id)",
                how: .listed,
                title: c.name,
                from: c.organization,
                at: nil,
                text: detail.isEmpty ? nil : detail
            )
        }
        GhostSourcesWriter.appendFromEnvironment(entries)

        if parsed.isJSON {
            try CLIOutput.printJSON(dtos)
        } else if dtos.isEmpty {
            print("No contacts matched \"\(query)\".")
        } else {
            for c in dtos {
                let info = (c.emails + c.phones).joined(separator: ", ")
                print("\(c.name)\(info.isEmpty ? "" : " — \(info)")")
            }
        }
    }
}
