import AppKit
import GhostCore
import SwiftUI

@MainActor
final class GhostAppDelegate: NSObject, NSApplicationDelegate {
    let viewModel = GhostViewModel()
    private var barController: FloatingBarController?
    private var hotKeyManager: GlobalHotKeyManager?
    private var observers: [NSObjectProtocol] = []

    func applicationDidFinishLaunching(_ notification: Notification) {
        NSApp.setActivationPolicy(.accessory)

        let controller = FloatingBarController(viewModel: viewModel)
        self.barController = controller

        let hotKey = GlobalHotKeyManager { [weak self] in
            self?.toggleBar()
        }
        hotKey.registerOptionSpace()
        self.hotKeyManager = hotKey

        NotificationService.shared.configure()
        viewModel.start()

        let openObs = NotificationCenter.default.addObserver(
            forName: .ghostOpenBarRequested,
            object: nil,
            queue: .main
        ) { [weak self] _ in
            Task { @MainActor in
                self?.showBar()
            }
        }
        let actionObs = NotificationCenter.default.addObserver(
            forName: .ghostForYouActionRequested,
            object: nil,
            queue: .main
        ) { [weak self] note in
            let itemID = note.userInfo?["itemID"] as? String
            let action = note.userInfo?["action"] as? String
            Task { @MainActor in
                if let itemID, let action {
                    self?.viewModel.handleNotificationAction(itemID: itemID, action: action)
                }
            }
        }
        observers = [openObs, actionObs]
    }

    func applicationWillTerminate(_ notification: Notification) {
        hotKeyManager?.unregister()
        viewModel.stopSubscriptions()
        for obs in observers {
            NotificationCenter.default.removeObserver(obs)
        }
        observers.removeAll()
    }

    func showBar() {
        barController?.show()
    }

    func toggleBar() {
        barController?.toggle()
    }
}

struct GhostSettingsView: View {
    @ObservedObject var viewModel: GhostViewModel
    @State private var statusMessage: String?

    var body: some View {
        Form {
            Section("Hotkey & Connection") {
                LabeledContent("Global Shortcut", value: "Option + Space (⌥Space)")
                LabeledContent("Active Model", value: viewModel.modelBadgeText)
                LabeledContent("Status", value: viewModel.isConnected ? "Connected to ghostd" : "Disconnected")
            }

            Section("On-Device Runtime & Pinned Models") {
                if let probe = viewModel.runtimeProbe {
                    LabeledContent("LiteRT-LM Mode", value: probe.mode)
                    if let ver = probe.litertNightlyVersion {
                        LabeledContent("LiteRT-LM Pin", value: ver)
                    }
                    if let coreVer = probe.coreAINightlyVersion {
                        LabeledContent("Apple Core AI Pin", value: coreVer)
                    }
                }

                if viewModel.localModels.isEmpty {
                    Text("No pinned models configured in models.lock yet.")
                        .font(.caption)
                        .foregroundStyle(.secondary)
                } else {
                    ForEach(viewModel.localModels) { status in
                        HStack {
                            VStack(alignment: .leading, spacing: 2) {
                                Text(status.entry.name)
                                    .font(.body.weight(.medium))
                                Text("\(status.entry.dest) · \(ByteCountFormatter.string(fromByteCount: status.entry.bytes, countStyle: .file))")
                                    .font(.caption)
                                    .foregroundStyle(.secondary)
                            }
                            Spacer()
                            if viewModel.activeModelDownloadID == status.entry.id {
                                ProgressView(value: viewModel.modelDownloadProgress[status.entry.id] ?? 0)
                                    .frame(width: 80)
                            } else if status.installed {
                                Button("Remove") {
                                    viewModel.removeLocalModel(status.entry)
                                }
                                .controlSize(.small)
                            } else {
                                Button(status.partialBytes > 0 ? "Resume" : "Download") {
                                    viewModel.downloadLocalModel(status.entry)
                                }
                                .controlSize(.small)
                                .disabled(viewModel.activeModelDownloadID != nil)
                            }
                        }
                    }
                }
            }

            Section("Background LaunchAgents (SMAppService)") {
                ForEach(LaunchAgentService.agents) { agent in
                    HStack {
                        VStack(alignment: .leading, spacing: 2) {
                            Text(agent.title)
                                .font(.body.weight(.medium))
                            Text(agent.summary)
                                .font(.caption)
                                .foregroundStyle(.secondary)
                        }
                        Spacer()
                        Text(LaunchAgentService.statusDescription(plistName: agent.plistName))
                            .font(.caption)
                            .foregroundStyle(.secondary)
                        Button("Register") {
                            do {
                                try LaunchAgentService.register(plistName: agent.plistName)
                                statusMessage = "Registered \(agent.plistName)."
                            } catch {
                                statusMessage = error.localizedDescription
                            }
                        }
                        .controlSize(.small)
                    }
                }
                if let statusMessage {
                    Text(statusMessage)
                        .font(.caption)
                        .foregroundStyle(.secondary)
                }
            }
        }
        .formStyle(.grouped)
        .frame(width: 540, height: 460)
    }
}

@main
struct GhostApp: App {
    @NSApplicationDelegateAdaptor(GhostAppDelegate.self) private var appDelegate

    var body: some Scene {
        MenuBarExtra {
            MenuBarView(
                viewModel: appDelegate.viewModel,
                onOpenBar: { appDelegate.showBar() }
            )
        } label: {
            MenuBarLabelView(viewModel: appDelegate.viewModel)
        }
        .menuBarExtraStyle(.window)

        Settings {
            GhostSettingsView(viewModel: appDelegate.viewModel)
        }
    }
}
