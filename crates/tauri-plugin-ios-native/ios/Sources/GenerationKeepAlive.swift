import AVFoundation
import Foundation
#if canImport(ActivityKit)
import ActivityKit
#endif

/// Keeps the app scheduled in the background while a generation runs by playing a
/// near-silent loop through a playback session that mixes with other audio.
/// Every method runs on the main queue.
final class GenerationAudioKeepAlive {
    static let shared = GenerationAudioKeepAlive()

    private var holders = Set<String>()
    private var player: AVAudioPlayer?
    private var observers: [NSObjectProtocol] = []
    private var starts = 0
    private var interruptions = 0
    private var lastError: String?
    private var monitor: Timer?
    private var checks = 0
    private var checksPlaying = 0

    private init() {
        let center = NotificationCenter.default
        observers.append(center.addObserver(forName: AVAudioSession.interruptionNotification, object: nil, queue: .main) { [weak self] note in
            guard let self = self else { return }
            let type = note.userInfo?[AVAudioSessionInterruptionTypeKey] as? UInt
            if type == AVAudioSession.InterruptionType.began.rawValue { self.interruptions += 1 }
            if type == AVAudioSession.InterruptionType.ended.rawValue { self.play() }
        })
        observers.append(center.addObserver(forName: AVAudioSession.mediaServicesWereResetNotification, object: nil, queue: .main) { [weak self] _ in
            self?.player = nil
            self?.play()
        })
    }

    func holds(_ id: String) -> Bool { holders.contains(id) }

    func hold(_ id: String) {
        holders.insert(id)
        play()
    }

    func release(_ id: String) {
        guard holders.remove(id) != nil, holders.isEmpty else { return }
        stop()
    }

    func releaseAll() {
        guard !holders.isEmpty else { return }
        holders.removeAll()
        stop()
    }

    var snapshot: [String: Any] {
        let session = AVAudioSession.sharedInstance()
        return [
            "holders": holders.count,
            "playing": player?.isPlaying ?? false,
            "category": session.category.rawValue,
            "mixes": session.categoryOptions.contains(.mixWithOthers),
            "otherAudioPlaying": session.isOtherAudioPlaying,
            "starts": starts,
            "interruptions": interruptions,
            "checks": checks,
            "checksPlaying": checksPlaying,
            "error": lastError.map { $0 as Any } ?? NSNull(),
        ]
    }

    private func play() {
        guard !holders.isEmpty else { return }
        do {
            let session = AVAudioSession.sharedInstance()
            try session.setCategory(.playback, mode: .default, options: [.mixWithOthers])
            try session.setActive(true)
            if player == nil {
                let created = try AVAudioPlayer(data: Self.loop())
                created.numberOfLoops = -1
                created.volume = 0.01
                created.prepareToPlay()
                player = created
            }
            if player?.play() == true {
                starts += 1
            } else {
                lastError = "play"
            }
            if monitor == nil {
                // Checked natively, since the page may be stopped while the app runs.
                monitor = Timer.scheduledTimer(withTimeInterval: 5, repeats: true) { [weak self] _ in
                    guard let self = self else { return }
                    let playing = self.player?.isPlaying ?? false
                    self.checks += 1
                    if playing { self.checksPlaying += 1 }
                    let other = AVAudioSession.sharedInstance().isOtherAudioPlaying
                    NSLog("%@", "RisuNestKeepAlive check=\(self.checks) playing=\(playing) other=\(other)")
                }
            }
        } catch {
            lastError = "\((error as NSError).domain):\((error as NSError).code)"
        }
    }

    private func stop() {
        monitor?.invalidate()
        monitor = nil
        player?.stop()
        do {
            try AVAudioSession.sharedInstance().setActive(false, options: .notifyOthersOnDeactivation)
        } catch {
            lastError = "\((error as NSError).domain):\((error as NSError).code)"
        }
    }

    /// One second of 8 kHz mono 16-bit PCM stepping one unit around zero.
    private static func loop() -> Data {
        let rate = 8000
        var data = Data()
        func append<T: FixedWidthInteger>(_ value: T) {
            withUnsafeBytes(of: value.littleEndian) { data.append(contentsOf: $0) }
        }
        data.append(contentsOf: Array("RIFF".utf8))
        append(UInt32(36 + rate * 2))
        data.append(contentsOf: Array("WAVEfmt ".utf8))
        append(UInt32(16))
        append(UInt16(1))
        append(UInt16(1))
        append(UInt32(rate))
        append(UInt32(rate * 2))
        append(UInt16(2))
        append(UInt16(16))
        data.append(contentsOf: Array("data".utf8))
        append(UInt32(rate * 2))
        for sample in 0..<rate { append(Int16(sample % 2 == 0 ? 1 : -1)) }
        return data
    }
}

#if canImport(ActivityKit)
/// Shows each running generation as a Live Activity. Every method runs on the main queue.
@available(iOS 16.2, *)
final class GenerationLiveActivities {
    static let shared = GenerationLiveActivities()

    private typealias State = RisuNestGenerationAttributes.ContentState
    private var activities: [String: Activity<RisuNestGenerationAttributes>] = [:]
    private var states: [String: State] = [:]
    private var lastSent: [String: Date] = [:]
    private var requested = 0
    private var sent = 0
    private var lastError: String?

    func start(_ id: String, label: String) {
        guard ActivityAuthorizationInfo().areActivitiesEnabled else {
            lastError = "disabled"
            return
        }
        let now = Date()
        let state = State(stage: 0, characters: 0, updates: 1, updatedAt: now)
        do {
            let activity = try Activity.request(
                attributes: RisuNestGenerationAttributes(label: label, startedAt: now),
                content: ActivityContent(state: state, staleDate: nil),
                pushType: nil
            )
            activities[id] = activity
            states[id] = state
            lastSent[id] = now
            requested += 1
        } catch {
            lastError = "\((error as NSError).domain):\((error as NSError).code)"
        }
    }

    func update(_ id: String, stage: Int?, characters: Int?) {
        guard let activity = activities[id], var state = states[id] else { return }
        if let stage = stage { state.stage = max(state.stage, min(stage, 4)) }
        if let characters = characters { state.characters = characters }
        states[id] = state
        let now = Date()
        // The system budgets updates, so frequent progress keeps only the latest value.
        if let last = lastSent[id], now.timeIntervalSince(last) < 1 { return }
        state.updates += 1
        state.updatedAt = now
        states[id] = state
        lastSent[id] = now
        sent += 1
        Task { await activity.update(ActivityContent(state: state, staleDate: nil)) }
    }

    func end(_ id: String, success: Bool) {
        guard let activity = activities.removeValue(forKey: id), var state = states.removeValue(forKey: id) else { return }
        lastSent.removeValue(forKey: id)
        let now = Date()
        state.outcome = success ? "done" : "failed"
        state.endedAt = now
        state.updatedAt = now
        state.updates += 1
        sent += 1
        Task {
            await activity.end(ActivityContent(state: state, staleDate: nil), dismissalPolicy: .after(now.addingTimeInterval(15)))
        }
    }

    func endAll() {
        for id in Array(activities.keys) { end(id, success: false) }
    }

    var snapshot: [String: Any] {
        [
            "enabled": ActivityAuthorizationInfo().areActivitiesEnabled,
            "active": activities.count,
            "states": activities.values.map { String(describing: $0.activityState) },
            "systemActivities": Activity<RisuNestGenerationAttributes>.activities.count,
            "requested": requested,
            "sent": sent,
            "characters": states.values.map { $0.characters },
            "error": lastError.map { $0 as Any } ?? NSNull(),
        ]
    }
}
#endif
