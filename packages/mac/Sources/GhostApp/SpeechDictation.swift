import AVFoundation
import Foundation
import GhostCore
import Speech

/// Inline push-to-talk speech dictation controller.
/// Allocates a fresh `SpeechAnalyzer` + `SpeechTranscriber` per phrase (never reusing across utterances,
/// avoiding Apple's word-drop bug on reused analyzers) and biases recognition with cached app-name hints
/// from `/Applications` and `/System/Applications`.
@MainActor
public final class SpeechDictationController: ObservableObject {
    @Published public var isListening: Bool = false
    @Published public var engineLabel: String = "SFSpeechRecognizer"
    @Published public var errorMessage: String?
    @Published public private(set) var phraseGeneration: UInt64 = 0
    @Published public private(set) var vocabularyHintCount: Int = 0

    private var lifecycle = DictationPhraseLifecycle()
    private let vocabularyCache: SpeechVocabularyCache

    private var audioEngine: AVAudioEngine?
    private var legacyRequest: SFSpeechAudioBufferRecognitionRequest?
    private var legacyTask: SFSpeechRecognitionTask?
    private var modernStopHandler: (@MainActor () async -> Void)?

    public init(vocabularyCache: SpeechVocabularyCache = SpeechVocabularyCache()) {
        self.vocabularyCache = vocabularyCache
    }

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
        // Always tear down any prior phrase completely before starting a fresh analyzer/recognizer.
        await tearDownCurrentPhrase()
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

        let phrase = lifecycle.beginPhrase()
        phraseGeneration = phrase.generation

        let vocabularyHints = vocabularyCache.hints()
        vocabularyHintCount = vocabularyHints.count

        do {
            #if compiler(>=6.2)
            if #available(macOS 26.0, *) {
                try await startFreshSpeechAnalyzer(
                    phraseID: phrase.phraseID,
                    vocabularyHints: vocabularyHints,
                    onPartial: onPartial,
                    onFinal: onFinal
                )
                return
            }
            #endif
            try startFreshLegacyRecognizer(
                phraseID: phrase.phraseID,
                vocabularyHints: vocabularyHints,
                onPartial: onPartial,
                onFinal: onFinal
            )
        } catch {
            errorMessage = error.localizedDescription
            stop()
        }
    }

    public func stop() {
        let stopModern = detachResourcesAndEndPhrase()
        if let stopModern {
            Task { await stopModern() }
        }
    }

    public func stopAndWait() async {
        await tearDownCurrentPhrase()
    }

    private func tearDownCurrentPhrase() async {
        let stopModern = detachResourcesAndEndPhrase()
        if let stopModern {
            await stopModern()
        }
    }

    private func detachResourcesAndEndPhrase() -> (@MainActor () async -> Void)? {
        lifecycle.endPhrase()

        audioEngine?.inputNode.removeTap(onBus: 0)
        audioEngine?.stop()
        audioEngine = nil

        legacyRequest?.endAudio()
        legacyRequest = nil
        legacyTask?.cancel()
        legacyTask = nil

        let stopModern = modernStopHandler
        modernStopHandler = nil
        isListening = false
        return stopModern
    }

    private func requestSpeechAuthorization() async -> SFSpeechRecognizerAuthorizationStatus {
        await withCheckedContinuation { continuation in
            SFSpeechRecognizer.requestAuthorization { status in
                continuation.resume(returning: status)
            }
        }
    }

    // MARK: - macOS 26+ Fresh-Per-Phrase On-Device ANE SpeechAnalyzer

    #if compiler(>=6.2)
    @available(macOS 26.0, *)
    private func startFreshSpeechAnalyzer(
        phraseID: UUID,
        vocabularyHints: [String],
        onPartial: @escaping @MainActor (String) -> Void,
        onFinal: @escaping @MainActor (String) -> Void
    ) async throws {
        guard SpeechTranscriber.isAvailable,
              let locale = await SpeechTranscriber.supportedLocale(equivalentTo: Locale.current)
        else {
            try startFreshLegacyRecognizer(
                phraseID: phraseID,
                vocabularyHints: vocabularyHints,
                onPartial: onPartial,
                onFinal: onFinal
            )
            return
        }

        // Fresh SpeechTranscriber + fresh SpeechAnalyzer for every phrase (never reused across utterances).
        let transcriber = SpeechTranscriber(locale: locale, preset: .transcription)
        if let installRequest = try await AssetInventory.assetInstallationRequest(supporting: [transcriber]) {
            try await installRequest.downloadAndInstall()
        }

        guard let targetFormat = await SpeechAnalyzer.bestAvailableAudioFormat(compatibleWith: [transcriber]) else {
            try startFreshLegacyRecognizer(
                phraseID: phraseID,
                vocabularyHints: vocabularyHints,
                onPartial: onPartial,
                onFinal: onFinal
            )
            return
        }

        let (inputSequence, inputContinuation) = AsyncStream.makeStream(of: AnalyzerInput.self)
        let analyzer = SpeechAnalyzer(modules: [transcriber])

        if !vocabularyHints.isEmpty {
            let context = AnalysisContext()
            context.contextualStrings[.general] = vocabularyHints
            try? await analyzer.setContext(context)
        }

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
                    let isCurrent = await MainActor.run { self?.lifecycle.isCurrent(phraseID) ?? false }
                    guard isCurrent else { break }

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
                        if self?.lifecycle.isCurrent(phraseID) == true {
                            self?.errorMessage = error.localizedDescription
                        }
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

    private func startFreshLegacyRecognizer(
        phraseID: UUID,
        vocabularyHints: [String],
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
        if !vocabularyHints.isEmpty {
            request.contextualStrings = vocabularyHints
        }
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
                    guard self?.lifecycle.isCurrent(phraseID) == true else { return }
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
                    if self?.lifecycle.isCurrent(phraseID) == true && self?.isListening == true {
                        self?.errorMessage = error.localizedDescription
                        self?.stop()
                    }
                }
            }
        }
    }
}
