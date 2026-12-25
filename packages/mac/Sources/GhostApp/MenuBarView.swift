import AppKit
import GhostCore
import SwiftUI

public struct MenuBarLabelView: View {
    @ObservedObject var viewModel: GhostViewModel

    public init(viewModel: GhostViewModel) {
        self.viewModel = viewModel
    }

    public var body: some View {
        HStack(spacing: 3) {
            Image(systemName: viewModel.menuBarSymbolName)
            if !viewModel.forYou.items.isEmpty {
                Text("\(viewModel.forYou.items.count)")
                    .font(.caption2.monospacedDigit())
            }
        }
    }
}

public struct MenuBarView: View {
    @ObservedObject var viewModel: GhostViewModel
    let onOpenBar: () -> Void

    public init(viewModel: GhostViewModel, onOpenBar: @escaping () -> Void) {
        self.viewModel = viewModel
        self.onOpenBar = onOpenBar
    }

    public var body: some View {
        VStack(alignment: .leading, spacing: 10) {
            headerSection

            Divider()

            lanesSection

            Divider()

            forYouSection

            if !viewModel.localModels.isEmpty {
                Divider()
                localModelsSection
            }

            if !undoableActions.isEmpty {
                Divider()
                undoSection
            }

            Divider()

            footerSection
        }
        .padding(12)
        .frame(width: 380)
    }

    private var undoableActions: [ForYouActionEntry] {
        viewModel.forYou.recentActions.filter { $0.canUndo && !$0.undone }
    }

    // MARK: - Header

    private var headerSection: some View {
        HStack(spacing: 8) {
            VStack(alignment: .leading, spacing: 2) {
                HStack(spacing: 6) {
                    Circle()
                        .fill(viewModel.isConnected ? Color.green : Color.secondary)
                        .frame(width: 7, height: 7)
                    Text("Ghost")
                        .font(.headline)
                }
                Text(viewModel.modelBadgeText)
                    .font(.caption)
                    .foregroundStyle(viewModel.isANEModel ? Color.green : Color.secondary)
                    .lineLimit(1)
            }

            Spacer()

            Button {
                viewModel.refreshForYou(force: true)
                Task { await viewModel.refreshAll() }
            } label: {
                Image(systemName: "arrow.clockwise")
            }
            .buttonStyle(.borderless)
            .help("Refresh Ghost & For you")

            Button("Open Bar ⌥Space") {
                onOpenBar()
            }
            .buttonStyle(.borderedProminent)
            .controlSize(.small)
        }
    }

    // MARK: - Active & Open Lanes

    private var lanesSection: some View {
        VStack(alignment: .leading, spacing: 6) {
            HStack {
                Text("Lanes")
                    .font(.caption.weight(.semibold))
                    .foregroundStyle(.secondary)
                Spacer()
                if let count = viewModel.conversation?.runningCount, count > 0 {
                    Text("\(count) running")
                        .font(.caption2)
                        .foregroundStyle(.orange)
                }
            }

            let active = viewModel.conversation?.activeLanes ?? []
            let open = viewModel.conversation?.openLanes ?? []

            if active.isEmpty && open.isEmpty {
                Text("No active lanes")
                    .font(.caption)
                    .foregroundStyle(.tertiary)
            } else {
                ForEach(active) { lane in
                    HStack(spacing: 8) {
                        ProgressView()
                            .controlSize(.mini)
                        VStack(alignment: .leading, spacing: 1) {
                            Text(lane.lane)
                                .font(.caption.weight(.medium))
                            Text(lane.doing ?? lane.asked ?? "Working...")
                                .font(.caption2)
                                .foregroundStyle(.secondary)
                                .lineLimit(1)
                        }
                        Spacer()
                        Button("Open") {
                            viewModel.selectLane(lane.lane)
                            onOpenBar()
                        }
                        .buttonStyle(.bordered)
                        .controlSize(.mini)
                    }
                }

                ForEach(open.prefix(4)) { lane in
                    HStack(spacing: 8) {
                        Circle()
                            .fill(lane.failed ? Color.red : (lane.unread ? Color.accentColor : Color.secondary.opacity(0.35)))
                            .frame(width: 6, height: 6)
                        VStack(alignment: .leading, spacing: 1) {
                            Text(lane.title)
                                .font(.caption.weight(lane.unread ? .semibold : .regular))
                                .lineLimit(1)
                            if !lane.preview.isEmpty {
                                Text(lane.preview)
                                    .font(.caption2)
                                    .foregroundStyle(.secondary)
                                    .lineLimit(1)
                            }
                        }
                        Spacer()
                        Button("Focus") {
                            viewModel.selectLane(lane.lane)
                            onOpenBar()
                        }
                        .buttonStyle(.borderless)
                        .font(.caption2)
                    }
                }
            }
        }
    }

    // MARK: - Ranked For You Inbox

    private var forYouSection: some View {
        VStack(alignment: .leading, spacing: 6) {
            HStack {
                Text("For you")
                    .font(.caption.weight(.semibold))
                    .foregroundStyle(.secondary)
                Spacer()
                if viewModel.forYou.unavailable {
                    Text("for-youd offline")
                        .font(.caption2)
                        .foregroundStyle(.tertiary)
                } else {
                    Text("\(viewModel.forYou.items.count) open")
                        .font(.caption2)
                        .foregroundStyle(.secondary)
                }
            }

            if viewModel.forYou.items.isEmpty {
                Text(viewModel.forYou.unavailable ? "Start for-youd to triage mail, messages, and calendar items." : "All caught up.")
                    .font(.caption)
                    .foregroundStyle(.tertiary)
                    .padding(.vertical, 4)
            } else {
                ScrollView {
                    LazyVStack(alignment: .leading, spacing: 8) {
                        ForEach(viewModel.forYou.items.prefix(8)) { item in
                            forYouRow(item)
                        }
                    }
                }
                .frame(maxHeight: 230)
            }
        }
    }

    private func forYouRow(_ item: ForYouItem) -> some View {
        VStack(alignment: .leading, spacing: 4) {
            HStack(spacing: 6) {
                Text(item.source.uppercased())
                    .font(.system(size: 9, weight: .bold))
                    .padding(.horizontal, 5)
                    .padding(.vertical, 2)
                    .background(Capsule().fill(Color.accentColor.opacity(0.15)))
                    .foregroundStyle(Color.accentColor)
                if !item.from.isEmpty {
                    Text(item.from)
                        .font(.caption2)
                        .foregroundStyle(.secondary)
                        .lineLimit(1)
                }
                Spacer()
            }

            Text(item.title)
                .font(.caption.weight(.semibold))
                .lineLimit(2)

            if !item.snippet.isEmpty {
                Text(item.snippet)
                    .font(.caption2)
                    .foregroundStyle(.secondary)
                    .lineLimit(2)
            }

            HStack(spacing: 6) {
                Button("Done") {
                    viewModel.markForYouDone(item)
                }
                .buttonStyle(.bordered)
                .controlSize(.mini)

                Button("Snooze") {
                    viewModel.snoozeForYou(item, hours: 24)
                }
                .buttonStyle(.bordered)
                .controlSize(.mini)

                if item.actions.contains("archive") || item.kind == "mail" {
                    Button("Archive") {
                        viewModel.actOnForYou(item, action: "archive")
                    }
                    .buttonStyle(.bordered)
                    .controlSize(.mini)
                }

                if item.actions.contains("trash") || item.kind == "mail" {
                    Button("Trash") {
                        viewModel.actOnForYou(item, action: "trash")
                    }
                    .buttonStyle(.bordered)
                    .controlSize(.mini)
                }

                Spacer()
            }
        }
        .padding(8)
        .background(
            RoundedRectangle(cornerRadius: 8, style: .continuous)
                .fill(Color.primary.opacity(0.05))
        )
    }

    // MARK: - Pinned Local Models (models.lock)

    private var localModelsSection: some View {
        VStack(alignment: .leading, spacing: 6) {
            HStack {
                Text("Local models")
                    .font(.caption.weight(.semibold))
                    .foregroundStyle(.secondary)
                Spacer()
                if let mode = viewModel.runtimeProbe?.mode {
                    Text(mode == "in_process_coreai" ? "Core AI" : (mode == "in_process_cpu" ? "In-process CPU" : "HTTP loopback"))
                        .font(.caption2)
                        .foregroundStyle(mode == "in_process_coreai" ? Color.green : Color.secondary)
                }
            }

            ForEach(viewModel.localModels) { status in
                VStack(alignment: .leading, spacing: 4) {
                    HStack(spacing: 8) {
                        VStack(alignment: .leading, spacing: 1) {
                            Text(status.entry.name)
                                .font(.caption.weight(.medium))
                                .lineLimit(1)
                            Text(status.installed ? (status.cacheWarm ? "Installed · Warm cache" : "Installed") : ByteCountFormatter.string(fromByteCount: status.entry.bytes, countStyle: .file))
                                .font(.caption2)
                                .foregroundStyle(.secondary)
                        }
                        Spacer()
                        if viewModel.activeModelDownloadID == status.entry.id {
                            let pct = Int((viewModel.modelDownloadProgress[status.entry.id] ?? 0) * 100)
                            Text("\(pct)%")
                                .font(.caption2.monospacedDigit())
                                .foregroundStyle(.secondary)
                        } else if status.installed {
                            Button("Remove") {
                                viewModel.removeLocalModel(status.entry)
                            }
                            .buttonStyle(.bordered)
                            .controlSize(.mini)
                        } else {
                            Button(status.partialBytes > 0 ? "Resume" : "Download") {
                                viewModel.downloadLocalModel(status.entry)
                            }
                            .buttonStyle(.borderedProminent)
                            .controlSize(.mini)
                            .disabled(viewModel.activeModelDownloadID != nil)
                        }
                    }
                    if viewModel.activeModelDownloadID == status.entry.id {
                        ProgressView(value: viewModel.modelDownloadProgress[status.entry.id] ?? 0)
                            .controlSize(.mini)
                    }
                }
            }
        }
    }

    // MARK: - Undo Bar

    private var undoSection: some View {
        VStack(alignment: .leading, spacing: 4) {
            Text("Recent actions")
                .font(.caption2.weight(.semibold))
                .foregroundStyle(.secondary)
            ForEach(undoableActions.prefix(2)) { entry in
                HStack {
                    Text("\(entry.action.capitalized): \(entry.title)")
                        .font(.caption2)
                        .lineLimit(1)
                    Spacer()
                    Button("Undo") {
                        viewModel.undoForYouAction(entry)
                    }
                    .buttonStyle(.bordered)
                    .controlSize(.mini)
                }
            }
        }
    }

    // MARK: - Footer

    private var footerSection: some View {
        HStack {
            SettingsLink {
                Text("Settings...")
                    .font(.caption)
            }
            .buttonStyle(.plain)

            Spacer()

            Button("Quit Ghost") {
                NSApplication.shared.terminate(nil)
            }
            .buttonStyle(.plain)
            .font(.caption)
            .foregroundStyle(.secondary)
        }
    }
}
