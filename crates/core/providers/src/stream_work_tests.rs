//! The work of reading a stream follows its size. The page or the store asks for the whole text a few times a second,
//! and a reader that builds it for every event costs the square of the length.
use crate::{anthropic, google, openai_compatible::{responses_stream, stream}};
use risunest_ir::{provider::LlmFlag, Budget, Limits, Text};

/// The bytes one read of a body can hold.
const READ: usize = 1000;
const WORK_PER_BYTE: usize = 24;

fn budget(max_work: usize) -> Budget {
    Budget::new(Limits { max_owned_bytes: 1 << 28, max_json_bytes: 1 << 26, max_text_units: 1 << 26, max_values: usize::MAX / 4,
        max_depth: 64, max_work }, Default::default()).unwrap()
}

enum Reader { Chat(stream::StreamSession), Responses(responses_stream::StreamSession), Claude(anthropic::stream::StreamSession), Gemini(google::stream::StreamSession) }

impl Reader {
    fn chat(flags: Vec<LlmFlag>) -> Self {
        let context = stream::StreamContext { flags, multi_gen: false, extract_json: None };
        let options = stream::SessionOptions { simplified_tool_use: false, deepseek_thinking_enabled: false };
        Self::Chat(stream::StreamSession::new(context, options, &budget(1 << 20)).unwrap())
    }

    fn push(&mut self, part: &[u8], budget: &Budget) {
        match self {
            Self::Chat(reader) => { reader.push(part, budget).unwrap(); }
            Self::Responses(reader) => { reader.push(part, budget).unwrap(); }
            Self::Claude(reader) => reader.push(part, 1 << 22, 1 << 22, budget).unwrap(),
            Self::Gemini(reader) => { reader.push(part, 1 << 22, 1 << 22, budget).unwrap(); }
        }
    }

    fn text(&self, budget: &Budget) -> Text {
        match self {
            Self::Chat(reader) => reader.snapshot(budget).unwrap(),
            Self::Responses(reader) => reader.snapshot(budget).unwrap(),
            Self::Claude(reader) => reader.snapshot(budget).unwrap(),
            Self::Gemini(reader) => reader.snapshot(budget).unwrap(),
        }
    }
}

type Case = (&'static str, fn() -> Reader, &'static str);

const CASES: &[Case] = &[
    ("chat text", || Reader::chat(vec![]), r#"{"choices":[{"index":0,"delta":{"content":"abcd"}}]}"#),
    ("chat text of two characters", || Reader::chat(vec![]), r#"{"choices":[{"index":0,"delta":{"content":"가나"}}]}"#),
    ("chat reasoning", || Reader::chat(vec![]), r#"{"choices":[{"index":0,"delta":{"content":"","reasoning_content":"abcd"}}]}"#),
    ("chat thinking in the text", || Reader::chat(vec![LlmFlag::DeepSeekThinkingOutput]), r#"{"choices":[{"index":0,"delta":{"content":"abcd"}}]}"#),
    ("chat tool arguments", || Reader::chat(vec![]),
        r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"arguments":"abcd"}}]}}]}"#),
    ("responses text", || Reader::Responses(responses_stream::StreamSession::new(None)), r#"{"type":"response.output_text.delta","delta":"abcd"}"#),
    ("responses tool arguments", || Reader::Responses(responses_stream::StreamSession::new(None)),
        r#"{"type":"response.function_call_arguments.delta","item_id":"fc_1","delta":"abcd"}"#),
    ("claude text", || Reader::Claude(anthropic::stream::StreamSession::new()),
        r#"{"type":"content_block_delta","delta":{"type":"text_delta","text":"abcd"}}"#),
    ("gemini text", || Reader::Gemini(google::stream::StreamSession::new(false, false)),
        r#"{"candidates":[{"content":{"parts":[{"text":"abcd"}]}}]}"#),
];

#[test]
fn the_work_of_a_long_stream_follows_its_length() {
    for (name, open, event) in CASES {
        for count in [500, 8_000] {
            let body = format!("data: {event}\n\n").repeat(count);
            let budget = budget(body.len() * WORK_PER_BYTE);
            let mut reader = open();
            for part in body.as_bytes().chunks(READ) { reader.push(part, &budget); }
            let shown = reader.text(&budget);
            let pieces = shown.as_unicode().unwrap().matches(if event.contains("가나") { "가나" } else { "abcd" }).count();
            assert_eq!(pieces, if event.contains("arguments") { 0 } else { count }, "{name}");
        }
    }
}

/// An image arrives as one line of some megabytes, over many reads.
#[test]
fn an_unfinished_line_is_not_read_again_for_every_part() {
    let image = "A".repeat(400_000);
    let cases: [(&str, Reader, String); 2] = [
        ("chat", Reader::chat(vec![]), format!(r#"data: {{"choices":[{{"index":0,"delta":{{"content":"abcd","images":["{image}"]}}}}]}}"#)),
        ("gemini", Reader::Gemini(google::stream::StreamSession::new(false, false)),
            format!(r#"data: {{"candidates":[{{"content":{{"parts":[{{"text":"abcd"}},{{"inlineData":{{"data":"{image}"}}}}]}}}}]}}"#)),
    ];
    for (name, mut reader, line) in cases {
        let body = format!("{line}\n\n");
        let budget = budget(body.len() * WORK_PER_BYTE);
        for part in body.as_bytes().chunks(READ) { reader.push(part, &budget); }
        assert_eq!(reader.text(&budget).as_unicode(), Some("abcd"), "{name}");
    }
}
