import AppKit
import Carbon
import SwiftUI

/// Non-activating floating spotlight-style panel that floats over full-screen apps and dismisses on Esc or blur.
public final class FloatingBarPanel: NSPanel {
    public var onDismiss: (() -> Void)?

    public init(contentRect: NSRect) {
        super.init(
            contentRect: contentRect,
            styleMask: [.nonactivatingPanel, .borderless, .fullSizeContentView],
            backing: .buffered,
            defer: false
        )
        self.isFloatingPanel = true
        self.level = .floating
        self.collectionBehavior = [.canJoinAllSpaces, .fullScreenAuxiliary, .transient]
        self.isOpaque = false
        self.backgroundColor = .clear
        self.hasShadow = true
        self.hidesOnDeactivate = false
        self.isMovableByWindowBackground = true
        self.animationBehavior = .utilityWindow
    }

    public override var canBecomeKey: Bool { true }
    public override var canBecomeMain: Bool { false }

    public override func cancelOperation(_ sender: Any?) {
        onDismiss?()
    }
}

/// Registers the global `Option+Space` hotkey via Carbon `RegisterEventHotKey`.
public final class GlobalHotKeyManager {
    private var hotKeyRef: EventHotKeyRef?
    private var eventHandlerRef: EventHandlerRef?
    private let onTrigger: @MainActor () -> Void

    public init(onTrigger: @escaping @MainActor () -> Void) {
        self.onTrigger = onTrigger
    }

    deinit {
        unregister()
    }

    public func registerOptionSpace() {
        unregister()

        var eventType = EventTypeSpec(
            eventClass: OSType(kEventClassKeyboard),
            eventKind: UInt32(kEventHotKeyPressed)
        )
        let userData = Unmanaged.passUnretained(self).toOpaque()
        let callback: EventHandlerUPP = { _, _, rawUserData in
            guard let rawUserData else { return noErr }
            let manager = Unmanaged<GlobalHotKeyManager>.fromOpaque(rawUserData).takeUnretainedValue()
            manager.dispatchTrigger()
            return noErr
        }

        let installStatus = InstallEventHandler(
            GetApplicationEventTarget(),
            callback,
            1,
            &eventType,
            userData,
            &eventHandlerRef
        )
        guard installStatus == noErr else { return }

        let hotKeyID = EventHotKeyID(signature: OSType(0x4748_5354), id: 1) // "GHST"
        _ = RegisterEventHotKey(
            UInt32(kVK_Space),
            UInt32(optionKey),
            hotKeyID,
            GetApplicationEventTarget(),
            0,
            &hotKeyRef
        )
    }

    public func unregister() {
        if let hotKeyRef {
            _ = UnregisterEventHotKey(hotKeyRef)
            self.hotKeyRef = nil
        }
        if let eventHandlerRef {
            _ = RemoveEventHandler(eventHandlerRef)
            self.eventHandlerRef = nil
        }
    }

    private func dispatchTrigger() {
        Task { @MainActor [onTrigger] in
            onTrigger()
        }
    }
}

@MainActor
public final class FloatingBarController: NSObject, NSWindowDelegate {
    private let panel: FloatingBarPanel
    private let viewModel: GhostViewModel

    public init(viewModel: GhostViewModel) {
        self.viewModel = viewModel
        self.panel = FloatingBarPanel(contentRect: NSRect(x: 0, y: 0, width: 640, height: 420))
        super.init()

        self.panel.delegate = self
        self.panel.onDismiss = { [weak self] in
            self?.hide()
        }

        let rootView = PromptBarView(
            viewModel: viewModel,
            onDismiss: { [weak self] in self?.hide() }
        )
        let hosting = NSHostingView(rootView: rootView)
        hosting.translatesAutoresizingMaskIntoConstraints = false
        self.panel.contentView = hosting
    }

    public var isVisible: Bool {
        panel.isVisible
    }

    public func toggle() {
        if panel.isVisible {
            hide()
        } else {
            show()
        }
    }

    public func show() {
        positionUpperCenter()
        panel.orderFrontRegardless()
        panel.makeKey()
        Task { await viewModel.refreshAll() }
    }

    public func hide() {
        panel.orderOut(nil)
    }

    public func windowDidResignKey(_ notification: Notification) {
        hide()
    }

    private func positionUpperCenter() {
        let screen = NSScreen.main ?? NSScreen.screens.first
        let visible = screen?.visibleFrame ?? NSRect(x: 0, y: 0, width: 1440, height: 900)
        let width: CGFloat = 640
        let height: CGFloat = 440
        let x = visible.midX - (width / 2.0)
        let y = visible.maxY - height - 110.0
        panel.setFrame(NSRect(x: x, y: max(visible.minY + 40, y), width: width, height: height), display: true)
    }
}
