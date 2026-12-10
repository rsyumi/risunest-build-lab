#if canImport(ActivityKit)
import ActivityKit
import Foundation

/// One Live Activity per running generation. The widget extension compiles this
/// same file, so the app and the widget decode the same state.
@available(iOS 16.1, *)
public struct RisuNestGenerationAttributes: ActivityAttributes {
    public struct ContentState: Codable, Hashable {
        /// The chat stage, 1 to 4 while running and 0 before the first stage.
        public var stage: Int
        public var characters: Int
        /// Updates delivered to the system, including this one.
        public var updates: Int
        public var updatedAt: Date
        /// "done" or "failed" once the generation ends.
        public var outcome: String?
        public var endedAt: Date?

        public init(stage: Int, characters: Int, updates: Int, updatedAt: Date, outcome: String? = nil, endedAt: Date? = nil) {
            self.stage = stage
            self.characters = characters
            self.updates = updates
            self.updatedAt = updatedAt
            self.outcome = outcome
            self.endedAt = endedAt
        }
    }

    public var label: String
    public var startedAt: Date

    public init(label: String, startedAt: Date) {
        self.label = label
        self.startedAt = startedAt
    }
}
#endif
