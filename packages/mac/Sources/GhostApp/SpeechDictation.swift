import AVFoundation
import Foundation
import Speech

/// Inline push-to-talk speech dictation controller.
/// Uses Apple's on-device ANE `SpeechAnalyzer` + `SpeechTranscriber` on macOS 26+ (Xcode 26+ SDK)
/// with automatic fallback to `SFSpeechRecognizer` + `AVAudioEngine` on macOS 15.
@MainActor
public final class SpeechDictationController: ObservableObject {
    @Published public var isListening: Bool = false
    @Published public var engineLabel: String = "SFSpeechRecognizer"
    @Published public var errorMessage: String?

    private var audioEngine: AVAudioEngine?
    private var legacyRequest: SFSpeechAudioBufferRecognitionRequest?
    private var legacyTask: SFSpeechRecognitionTask?
    private var modernStopHandler: (@MainActor () async -> Void)?

    public init() {}

    public func toggle(
        onPartial: @escaping @MainActor (String) -> Void,
        onFinal: @escaping @MainActor (String) -> Void
    ) {
        if isListening {
            stop()
        } else {
            Task {
                await start(onPartial: onPartial, onFinal: onFinal)
            }
        }
    }

    public func start(
        onPartial: @escaping @MainActor (String) -> Void,
        onFinal: @escaping @MainActor (String) -> Void
    ) async {
        guard !isListening else { return }
        errorMessage = nil

        let micGranted = await AVCaptureDevice.requestAccess(for: .audio)
        guard micGranted else {
            errorMessage = "Microphone permission is required for push-to-talk dictation."
            return
        }

        let speechAuth = await requestSpeechAuthorization()
        guard speechAuth == .authorized else {
            errorMessage = "Speech recognition permission was not granted."
            return
        }

        do {
            #if compiler(>=6.2)
            if #available(macOS 26.0, *) {
                try await startSpeechAnalyzer(onPartial: onPartial, onFinal: onFinal)
                return
            }
            #endif
            try startLegacyRecognizer(onPartial: onPartial, onFinal: onFinal)
        } catch {
            errorMessage = error.localizedDescription
            stop()
        }
    }

    public func stop() {
        audioEngine?.inputNode.removeTap(onBus: 0)
        audioEngine?.stop()
        audioEngine = nil

        legacyRequest?.endAudio()
        legacyRequest = nil
        legacyTask?.cancel()
        legacyTask = nil

        if let stopModern = modernStopHandler {
            modernStopHandler = nil
            Task { await stopModern() }
        }
        isListening = false
    }

    private func requestSpeechAuthorization() async -> SFSpeechRecognizerAuthorizationStatus {
        await withCheckedContinuation { continuation in
            SFSpeechRecognizer.requestAuthorization { status in
                continuation.resume(returning: status)
            }
        }
    }

    // MARK: - macOS 26+ On-Device ANE SpeechAnalyzer

    #if compiler(>=6.2)
    @available(macOS 26.0, *)
    private func startSpeechAnalyzer(
        onPartial: @escaping @MainActor (String) -> Void,
        onFinal: @escaping @MainActor (String) -> Void
    ) async throws {
        guard SpeechTranscriber.isAvailable,
              let locale = await SpeechTranscriber.supportedLocale(equivalentTo: Locale.current)
        else {
            try startLegacyRecognizer(onPartial: onPartial, onFinal: onFinal)
            return
        }

        let transcriber = SpeechTranscriber(locale: locale, preset: .transcription)
        if let installRequest = try await AssetInventory.assetInstallationRequest(supporting: [transcriber]) {
            try await installRequest.downloadAndInstall()
        }

        guard let targetFormat = await SpeechAnalyzer.bestAvailableAudioFormat(compatibleWith: [transcriber]) else {
            try startLegacyRecognizer(onPartial: onPartial, onFinal: onFinal)
            return
        }

        let (inputSequence, inputContinuation) = AsyncStream.makeStream(of: AnalyzerInput.self)
        let analyzer = SpeechAnalyzer(modules: [transcriber])

        let engine = AVAudioEngine()
        let inputNode = engine.inputNode
        let inputFormat = inputNode.outputFormat(forBus: 0)
        let converter = AVAudioConverter(from: inputFormat, to: targetFormat)

        inputNode.installTap(onBus: 0, bufferSize: 4096, format: inputFormat) { buffer, _ in
            if let converter, inputFormat != targetFormat {
                let ratio = targetFormat.sampleRate / max(inputFormat.sampleRate, 1)
                let capacity = AVAudioFrameCount(Double(buffer.frameLength) * ratio) + 64
                guard let converted = AVAudioPCMBuffer(pcmFormat: targetFormat, frameCapacity: max(capacity, 1)) else {
                    return
                }
                var provided = false
                var convError: NSError?
                let status = converter.convert(to: converted, error: &convError) { _, outStatus in
                    if provided {
                        outStatus.pointee = .noDataNow
                        return nil
                    }
                    provided = true
                    outStatus.pointee = .haveData
                    return buffer
                }
                if convError == nil, status != .error, converted.frameLength > 0 {
                    inputContinuation.yield(AnalyzerInput(buffer: converted))
                }
            } else {
                inputContinuation.yield(AnalyzerInput(buffer: buffer))
            }
        }

        engine.prepare()
        try engine.start()

        self.audioEngine = engine
        self.isListening = true
        self.engineLabel = "SpeechAnalyzer (ANE)"

        let resultsTask = Task { [weak self] in
            var finalized = ""
            do {
                for try await result in transcriber.results {
                    let segment = String(result.text.characters)
                    if result.isFinal {
                        if !finalized.isEmpty && !segment.isEmpty {
                            finalized += " "
                        }
                        finalized += segment
                        await onFinal(finalized)
                    } else {
                        let live = finalized.isEmpty ? segment : "\(finalized) \(segment)"
                        await onPartial(live)
                    }
                }
            } catch {
                if !Task.isCancelled {
                    await MainActor.run {
                        self?.errorMessage = error.localizedDescription
                    }
                }
            }
        }

        self.modernStopHandler = {
            inputContinuation.finish()
            try? await analyzer.finalizeAndFinishThroughEndOfInput()
            resultsTask.cancel()
        }

        try await analyzer.start(inputSequence: inputSequence)
    }
    #endif

    // MARK: - macOS 15 SFSpeechRecognizer Fallback

    private func startLegacyRecognizer(
        onPartial: @escaping @MainActor (String) -> Void,
        onFinal: @escaping @MainActor (String) -> Void
    ) throws {
        guard let recognizer = SFSpeechRecognizer(locale: Locale.current), recognizer.isAvailable else {
            throw NSError(
                domain: "GhostDictation",
                code: 1,
                userInfo: [NSLocalizedDescriptionKey: "Speech recognizer is unavailable for the current locale."]
            )
        }

        let request = SFSpeechAudioBufferRecognitionRequest()
        request.shouldReportPartialResults = true
        if recognizer.supportsOnDeviceRecognition {
            request.requiresOnDeviceRecognition = true
        }

        let engine = AVAudioEngine()
        let inputNode = engine.inputNode
        let format = inputNode.outputFormat(forBus: 0)
        inputNode.installTap(onBus: 0, bufferSize: 1024, format: format) { buffer, _ in
            request.append(buffer)
        }

        engine.prepare()
        try engine.start()

        self.audioEngine = engine
        self.legacyRequest = request
        self.isListening = true
        self.engineLabel = recognizer.supportsOnDeviceRecognition ? "On-device Speech" : "Speech Recognizer"

        self.legacyTask = recognizer.recognitionTask(with: request) { [weak self] result, error in
            if let result {
                let text = result.bestTranscription.formattedString
                Task { @MainActor in
                    if result.isFinal {
                        onFinal(text)
                        self?.stop()
                    } else {
                        onPartial(text)
                    }
                }
            }
            if let error {
                Task { @MainActor in
                    if self?.isListening == true {
                        self?.errorMessage = error.localizedDescription
                        self?.stop()
                    }
                }
            }
        }
    }
}
