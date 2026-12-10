import ActivityKit
import SwiftUI
import WidgetKit

@main
struct RisuNestLiveActivityBundle: WidgetBundle {
    var body: some Widget {
        RisuNestGenerationActivity()
    }
}

struct RisuNestGenerationActivity: Widget {
    var body: some WidgetConfiguration {
        ActivityConfiguration(for: RisuNestGenerationAttributes.self) { context in
            LockScreenView(context: context)
                .activityBackgroundTint(Color.black.opacity(0.82))
                .activitySystemActionForegroundColor(.white)
        } dynamicIsland: { context in
            DynamicIsland {
                DynamicIslandExpandedRegion(.leading) {
                    StageMark(state: context.state)
                        .font(.title3)
                        .padding(.leading, 6)
                }
                DynamicIslandExpandedRegion(.trailing) {
                    ElapsedText(context: context)
                        .font(.subheadline.weight(.semibold).monospacedDigit())
                        .frame(maxWidth: 72, alignment: .trailing)
                        .padding(.trailing, 6)
                }
                DynamicIslandExpandedRegion(.center) {
                    Text(context.attributes.label)
                        .font(.subheadline.weight(.semibold))
                        .lineLimit(1)
                }
                DynamicIslandExpandedRegion(.bottom) {
                    DetailText(state: context.state)
                        .font(.caption.monospacedDigit())
                        .foregroundStyle(.secondary)
                        .lineLimit(1)
                }
            } compactLeading: {
                StageMark(state: context.state)
            } compactTrailing: {
                ElapsedText(context: context)
                    .font(.caption2.monospacedDigit())
                    .frame(maxWidth: 44, alignment: .trailing)
            } minimal: {
                StageMark(state: context.state)
            }
            .keylineTint(stageColor(context.state))
        }
    }
}

private struct LockScreenView: View {
    let context: ActivityViewContext<RisuNestGenerationAttributes>

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            HStack(spacing: 8) {
                StageMark(state: context.state)
                Text(context.attributes.label)
                    .font(.headline)
                    .lineLimit(1)
                Spacer(minLength: 8)
                ElapsedText(context: context)
                    .font(.subheadline.weight(.semibold).monospacedDigit())
                    .frame(maxWidth: 80, alignment: .trailing)
            }
            DetailText(state: context.state)
                .font(.caption.monospacedDigit())
                .foregroundStyle(.secondary)
        }
        .foregroundStyle(.white)
        .padding(16)
    }
}

private struct StageMark: View {
    let state: RisuNestGenerationAttributes.ContentState

    var body: some View {
        Image(systemName: symbol)
            .foregroundStyle(stageColor(state))
    }

    private var symbol: String {
        switch state.outcome {
        case "done": return "checkmark.circle.fill"
        case "failed": return "exclamationmark.triangle.fill"
        default: return "ellipsis.bubble.fill"
        }
    }
}

/// Counts on the device, so it keeps moving while the app cannot send updates.
private struct ElapsedText: View {
    let context: ActivityViewContext<RisuNestGenerationAttributes>

    var body: some View {
        if let end = context.state.endedAt {
            Text(Self.format(end.timeIntervalSince(context.attributes.startedAt)))
        } else {
            Text(timerInterval: context.attributes.startedAt...Date.distantFuture, countsDown: false)
                .multilineTextAlignment(.trailing)
        }
    }

    private static func format(_ seconds: TimeInterval) -> String {
        let total = max(0, Int(seconds))
        return String(format: "%d:%02d", total / 60, total % 60)
    }
}

private struct DetailText: View {
    let state: RisuNestGenerationAttributes.ContentState

    var body: some View {
        Text("\(state.characters.formatted()) · #\(state.updates) · \(state.updatedAt.formatted(date: .omitted, time: .standard))")
    }
}

private func stageColor(_ state: RisuNestGenerationAttributes.ContentState) -> Color {
    switch state.outcome {
    case "done": return Color(red: 0.133, green: 0.773, blue: 0.369)
    case "failed": return Color(red: 0.937, green: 0.267, blue: 0.267)
    default: break
    }
    switch state.stage {
    case 1: return Color(red: 0.376, green: 0.647, blue: 0.980)
    case 2: return Color(red: 0.859, green: 0.153, blue: 0.467)
    case 3: return Color(red: 0.204, green: 0.827, blue: 0.600)
    case 4: return Color(red: 0.545, green: 0.361, blue: 0.965)
    default: return .gray
    }
}
