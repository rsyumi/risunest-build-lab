//! Replays the actual TS HypaV3 observations through the public stage, immediately and with every dependency
//! suspended. Standard mode replays retrieval results. Experimental mode runs native retrieval against recorded
//! local embeddings and a cache shared across invocations. Both replay tokenizer counts and `Math.random` values,
//! check each summary request against the request TS sent and supply its recorded reply.
use risunest_ir::chat::{MessageRole, PromptMessage};
use risunest_ir::history::{PreparedBatch, PreparedBatchWriter, PreparedHistory, PreparedMeta};
use risunest_ir::stage::SubRequest;
use risunest_ir::provider::{FailureCategory, OutputShape, ProviderFailure, ProviderOutput};
use risunest_ir::rng::{Rng, Tape as RandomTape};
use risunest_ir::stage::{EmbedRequest, Effect, HostReply, HostRequest, MemoryInput, MemoryOutput, MemoryStage, StageError, Step, TextContext, TextOutput, TextProcessor, TokenCounter, TokenInput};
use risunest_ir::{json, parse_json, Budget, Error, Limits, OwnedVec, Text, Value as Ir};
use risunest_memory::hanurai::{Retrieval, RetrievalOutput, ScoredDocument};
use risunest_memory::hypa_v1::{CacheError, CacheKey, CacheRow, CacheWrite, EmbeddingBatch, EmbeddingInput,
    EmbeddingPurpose, EmbeddingRequest, EmbeddingService, EmbeddingTarget, EmbeddingVector, HypaV1Retrieval, ImmediateCache};
use risunest_memory::hypa_v3::{HypaV3, HypaV3Config, HypaV3PreparedHistory, TaskLimits};
use risunest_memory::summary::Summary;
use serde_json::{json as j, Value as J};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, VecDeque};
use std::sync::{atomic::AtomicBool, Arc, Mutex};

fn budget() -> Budget {
    Budget::new(Limits { max_owned_bytes: 64 << 20, max_json_bytes: 16 << 20, max_text_units: 4 << 20,
        max_values: 1_000_000, max_depth: 128, max_work: 100_000_000 }, Arc::new(AtomicBool::new(false))).unwrap()
}

// The fixture tags of the TS `pack`/`unpack` helpers, over IR values so stored key order survives.
fn unpack(value: &Ir, b: &Budget) -> Ir {
    match value {
        Ir::Array(items) => {
            let mut out = OwnedVec::new(b).unwrap();
            for item in items.as_slice() { out.push(unpack(item, b)).unwrap(); }
            Ir::Array(out)
        }
        Ir::Object(properties) => {
            if let [(key, tagged)] = properties.as_slice() {
                if key.equals_ascii(b"$undefined") { return Ir::Undefined; }
                if key.equals_ascii(b"$number") {
                    let Ir::Text(number) = tagged else { panic!("$number tag") };
                    return Ir::Number(match number.as_unicode().unwrap() { "-0" => -0.0, "NaN" => f64::NAN,
                        "Infinity" => f64::INFINITY, "-Infinity" => f64::NEG_INFINITY, other => other.parse().unwrap() });
                }
                if key.equals_ascii(b"$utf16") {
                    let units: Vec<u16> = tagged.array().unwrap().iter().map(|unit| match unit { Ir::Number(n) => *n as u16, _ => panic!() }).collect();
                    return Ir::Text(Text::from_units(&units, b).unwrap());
                }
            }
            let mut out = Ir::Object(OwnedVec::new(b).unwrap());
            for (key, value) in properties.as_slice() { out.define(key.copy(b).unwrap(), unpack(value, b), b).unwrap(); }
            out
        }
        Ir::Text(text) => Ir::Text(text.copy(b).unwrap()),
        Ir::Number(n) => Ir::Number(*n),
        Ir::Bool(v) => Ir::Bool(*v),
        Ir::Null => Ir::Null,
        Ir::Undefined => Ir::Undefined,
    }
}
fn pack_text(text: &Text) -> J {
    let units: Vec<u16> = text.units().collect();
    match String::from_utf16(&units) { Ok(value) => J::String(value), Err(_) => j!({"$utf16": units}) }
}
fn pack_number(n: f64) -> J {
    if n.is_nan() { j!({"$number": "NaN"}) } else if n == f64::INFINITY { j!({"$number": "Infinity"}) }
    else if n == f64::NEG_INFINITY { j!({"$number": "-Infinity"}) } else if n == 0.0 && n.is_sign_negative() { j!({"$number": "-0"}) }
    else { j!(n) }
}
fn tagged_number(value: &J) -> f64 {
    match value.get("$number").and_then(J::as_str) {
        Some("NaN") => f64::NAN, Some("-0") => -0.0, Some("Infinity") => f64::INFINITY, Some("-Infinity") => f64::NEG_INFINITY,
        Some(other) => panic!("number tag {other}"),
        None => value.as_f64().unwrap(),
    }
}
fn pack(value: &Ir) -> J {
    match value {
        Ir::Undefined => j!({"$undefined": true}),
        Ir::Null => J::Null,
        Ir::Bool(v) => J::Bool(*v),
        Ir::Number(n) => pack_number(*n),
        Ir::Text(text) => pack_text(text),
        Ir::Array(items) => J::Array(items.as_slice().iter().map(pack).collect()),
        Ir::Object(properties) => J::Object(properties.as_slice().iter()
            .map(|(key, value)| (String::from_utf16_lossy(&key.units().collect::<Vec<_>>()), pack(value))).collect()),
    }
}
fn pack_message(message: &PromptMessage, b: &Budget) -> J { pack(&message.to_value(b).unwrap()) }
// JSON has one number type; serde_json keeps integral and floating representations apart.
fn same_js_value(left: &J, right: &J) -> bool {
    match (left, right) {
        (J::Number(a), J::Number(b)) => a.as_f64().unwrap().to_bits() == b.as_f64().unwrap().to_bits(),
        (J::Array(a), J::Array(b)) => a.len() == b.len() && a.iter().zip(b).all(|(a, b)| same_js_value(a, b)),
        (J::Object(a), J::Object(b)) => a.len() == b.len() && a.iter().zip(b).all(|((ka, va), (kb, vb))| ka == kb && same_js_value(va, vb)),
        _ => left == right,
    }
}
fn host(failure: &J, b: &Budget) -> StageError {
    assert_eq!(failure["name"], "Error", "a host failure surfaces as an Error");
    StageError::Host(Text::from_str(failure["message"].as_str().unwrap(), b).unwrap().units().collect())
}
fn field<'a>(value: &'a Ir, key: &str, b: &Budget) -> Option<&'a Ir> { value.get(key.as_bytes(), b).unwrap() }
fn number(value: &Ir) -> f64 { match value { Ir::Number(n) => *n, _ => panic!("number") } }

#[derive(Clone)]
struct Tape { context: Arc<str>, events: Arc<Mutex<VecDeque<J>>> }
fn next(tape: &Tape, kind: &str) -> J {
    let event = tape.events.lock().unwrap().pop_front().unwrap_or_else(|| panic!("{}: unrecorded {kind} call", tape.context));
    assert_eq!(event["kind"], kind, "{}: dependency order changed", tape.context);
    event
}
fn leaf_request(kind: &str, b: &Budget) -> HostRequest {
    match kind {
        "tokenizer" => HostRequest::PluginTokenizer { text: Text::from_str("replay-tokenizer-leaf", b).unwrap() },
        _ => HostRequest::Embed(EmbedRequest { model: Text::from_str(kind, b).unwrap(), texts: Vec::new() }),
    }
}

/// Holds a recorded result across `yields` host round trips, so every dependency phase also runs suspended.
struct Yielding<T> { yields: u8, remaining: u8, pending: Option<Result<T, StageError>>, kind: &'static str }
impl<T> Yielding<T> {
    fn new(yields: u8, kind: &'static str) -> Self { Self { yields, remaining: 0, pending: None, kind } }
    fn deliver(&mut self, result: Result<T, StageError>, b: &Budget) -> Result<Step<T>, StageError> {
        if self.yields == 0 { return result.map(Step::Done); }
        assert!(self.pending.is_none(), "{} called while suspended", self.kind);
        self.pending = Some(result);
        self.remaining = self.yields;
        Ok(Step::NeedsHost(leaf_request(self.kind, b)))
    }
    fn resume(&mut self, b: &Budget) -> Result<Step<T>, StageError> {
        self.remaining -= 1;
        if self.remaining > 0 { Ok(Step::NeedsHost(leaf_request(self.kind, b))) }
        else { self.pending.take().expect("pending replay").map(Step::Done) }
    }
}

struct Tokens { tape: Tape, held: Yielding<u32> }
impl TokenCounter for Tokens {
    fn count(&mut self, input: TokenInput<'_>, b: &Budget) -> Result<Step<u32>, StageError> {
        let TokenInput::Message(message) = input else { panic!("HypaV3 counts complete messages") };
        let event = next(&self.tape, "tokenizeChat");
        assert!(same_js_value(&pack_message(message, b), &event["message"]), "{}: counted {} where TS counted {}", self.tape.context, pack_message(message, b), event["message"]);
        let result = match event.get("failure") { Some(failure) => Err(host(failure, b)), None => Ok(event["count"].as_u64().unwrap() as u32) };
        self.held.deliver(result, b)
    }
    fn resume(&mut self, reply: HostReply, b: &Budget) -> Result<Step<u32>, StageError> {
        assert!(matches!(reply, HostReply::Tokens(_)), "tokenizer received another dependency's reply");
        self.held.resume(b)
    }
}

/// `parseChatML`'s CBS pass over fixture text without CBS syntax (`hasCbsSyntax`), which `risuChatParser` returns as is.
struct Plain;
impl TextProcessor for Plain {
    fn process(&mut self, input: &Text, _: &TextContext, b: &Budget) -> Result<TextOutput, StageError> {
        let value = String::from_utf16_lossy(&input.units().collect::<Vec<_>>()).to_lowercase();
        assert!(!["{{", "{#", "<user>", "<char>", "<bot>"].iter().any(|syntax| value.contains(syntax)), "fixture text with CBS syntax: {value}");
        Ok(TextOutput { text: input.copy(b)?, effects: Vec::new() })
    }
    fn apply(&mut self, _: &Effect, _: &Budget) -> Result<(), StageError> { Ok(()) }
}

// Objects compare by key, since the request carries the message fields in IR order.
fn same_members(left: &J, right: &J) -> bool {
    match (left, right) {
        (J::Array(a), J::Array(b)) => a.len() == b.len() && a.iter().zip(b).all(|(a, b)| same_members(a, b)),
        (J::Object(a), J::Object(b)) => a.len() == b.len() && a.iter().all(|(key, value)| b.get(key).is_some_and(|other| same_members(value, other))),
        _ => same_js_value(left, right),
    }
}
/// Checks the adapter's request against the next recorded `requestChatData` call and answers it with what TS received:
/// the returned result, the thrown error, or the cancellation of a request the case aborted.
fn summary_reply(request: &HostRequest, tape: &Tape, b: &Budget) -> HostReply {
    if let HostRequest::LocalChat { model, messages } = request {
        let event = next(tape, "local-chat");
        assert_eq!(model.as_unicode(), event["model"].as_str(), "{}: model", tape.context);
        assert_eq!(event["config"], j!({"max_tokens": 8192, "temperature": 0, "extra_body": {"enable_thinking": false}}), "the page's options");
        let messages = J::Array(messages.iter().map(|message| pack_message(message, b)).collect());
        assert!(same_members(&messages, &event["messages"]), "{}: messages {messages} != {}", tape.context, event["messages"]);
        if event.get("aborted").is_some() { return HostReply::Cancelled; }
        let text = |value: &J| Text::from_str(value.as_str().unwrap(), b).unwrap();
        // The page stringifies the error: `String(error)`.
        return match event.get("failure") {
            Some(failure) => HostReply::Failed { message: text(&j!(format!("{}: {}", failure["name"].as_str().unwrap(), failure["message"].as_str().unwrap()))) },
            None => HostReply::Value(Ir::Text(text(&event["reply"]))),
        };
    }
    let HostRequest::Llm(sub) = request else { panic!("not a summary request") };
    let event = next(tape, "summary");
    assert_eq!(sub.mode.as_unicode(), event["model"].as_str(), "mode");
    let messages = J::Array(sub.messages.iter().map(|message| pack_message(message, b)).collect());
    assert!(same_members(&messages, &event["formated"]), "messages {messages} != {}", event["formated"]);
    assert_eq!(pack(&sub.options), event["options"], "options");
    if event.get("aborted").is_some() { return HostReply::Cancelled; }
    if let Some(failure) = event.get("failure") {
        assert_eq!(failure["name"], "Error", "a host failure surfaces as an Error");
        return HostReply::Failed { message: Text::from_str(failure["message"].as_str().unwrap(), b).unwrap() };
    }
    let reply = &event["reply"];
    let text = |value: &J| Text::from_str(value.as_str().unwrap(), b).unwrap();
    let output = |texts: Vec<Text>, shape| HostReply::Llm(Ok(ProviderOutput { texts, shape, thoughts: Vec::new(), tool_calls: Vec::new(), usage: None, finish: None }));
    match reply["type"].as_str().unwrap() {
        "success" => output(vec![text(&reply["result"])], OutputShape::Text),
        "fail" => HostReply::Llm(Err(ProviderFailure { category: FailureCategory::Http, stage: None, http_status: None,
            sdk_message: Some(text(&reply["result"])), body_failure: None })),
        "streaming" => output(vec![Text::from_str("", b).unwrap()], OutputShape::Streamed),
        "multiline" => {
            let pairs = reply["result"].as_array().unwrap();
            output(pairs.iter().map(|pair| text(&pair[1])).collect(),
                OutputShape::Multiline(pairs.iter().map(|pair| if pair[0] == "user" { MessageRole::User } else { MessageRole::Char }).collect()))
        }
        other => panic!("reply type {other}"),
    }
}

struct Search { tape: Tape, held: Yielding<RetrievalOutput> }
impl Retrieval for Search {
    fn prepare(&mut self, documents: Vec<Text>, b: &Budget) -> Result<Step<RetrievalOutput>, StageError> {
        let event = next(&self.tape, "prepare");
        assert_eq!(J::Array(documents.iter().map(pack_text).collect()), event["input"], "prepared chunks");
        let result = match event.get("failure") { Some(failure) => Err(host(failure, b)), None => Ok(RetrievalOutput::Prepared) };
        self.held.deliver(result, b)
    }
    fn query(&mut self, query: Text, b: &Budget) -> Result<Step<RetrievalOutput>, StageError> {
        let event = next(&self.tape, "query");
        assert_eq!(pack_text(&query), event["input"], "query text");
        let result = match event.get("failure") {
            Some(failure) => Err(host(failure, b)),
            None => Ok(RetrievalOutput::Scored(event["result"].as_array().unwrap().iter().map(|entry| ScoredDocument {
                document: Some(Text::from_str(entry[0].as_str().unwrap(), b).unwrap()), score: tagged_number(&entry[1]),
            }).collect())),
        };
        self.held.deliver(result, b)
    }
    fn resume(&mut self, reply: HostReply, b: &Budget) -> Result<Step<RetrievalOutput>, StageError> {
        assert!(matches!(reply, HostReply::Embeddings(_)), "retrieval received another dependency's reply");
        self.held.resume(b)
    }
}

struct LocalEmbeddings { tape: Tape, held: Yielding<EmbeddingBatch> }
impl EmbeddingService for LocalEmbeddings {
    fn embed(&mut self, request: EmbeddingRequest, b: &Budget) -> Result<Step<EmbeddingBatch>, StageError> {
        let event = next(&self.tape, "local-embedding");
        let purpose = match request.purpose { EmbeddingPurpose::Document => "document", EmbeddingPurpose::Query => "query" };
        let texts = match &request.input {
            EmbeddingInput::Scalar(text) => std::slice::from_ref(text),
            EmbeddingInput::Batch(texts) => texts.as_slice(),
        };
        assert_eq!(request.target.model().as_unicode(), Some("MiniLM"), "{}", self.tape.context);
        assert_eq!(event["purpose"], purpose, "{}", self.tape.context);
        assert_eq!(event["input"], J::Array(texts.iter().map(pack_text).collect()), "{}: {purpose} misses", self.tape.context);
        if let Some(failure) = event.get("failure") { return self.held.deliver(Err(host(failure, b)), b); }
        let mut batch = OwnedVec::new(b)?;
        for vector in event["reply"].as_array().unwrap() {
            let mut bits = OwnedVec::new(b)?;
            for component in vector.as_array().unwrap() { bits.push((tagged_number(component) as f32).to_bits())?; }
            batch.push(Some(EmbeddingVector::F32(bits)))?;
        }
        self.held.deliver(Ok(batch), b)
    }
    fn resume(&mut self, reply: HostReply, b: &Budget) -> Result<Step<EmbeddingBatch>, StageError> {
        assert!(matches!(reply, HostReply::Embeddings(_)), "{}: wrong embedding reply", self.tape.context);
        self.held.resume(b)
    }
}

struct Cache<'a> { tape: Tape, rows: &'a mut HashMap<CacheKey, Vec<u32>> }
fn key_id(key: &CacheKey) -> J { J::String(String::from_utf8(key.hex().to_vec()).unwrap()) }
impl ImmediateCache for Cache<'_> {
    fn read_batch(&mut self, keys: &[CacheKey], b: &Budget) -> Result<OwnedVec<Option<CacheRow>>, CacheError> {
        let event = next(&self.tape, "cache-read");
        assert_eq!(event["ids"], J::Array(keys.iter().map(key_id).collect()), "{}: cache read", self.tape.context);
        let mut rows = OwnedVec::new(b).unwrap();
        for key in keys {
            if let Some(data) = self.rows.get(key) {
                let mut bits = OwnedVec::new(b).unwrap();
                bits.extend(data).unwrap();
                rows.push(Some(CacheRow { key: *key, dimensions: data.len(), bits })).unwrap();
            }
        }
        Ok(rows)
    }
    fn write_batch(&mut self, target: &EmbeddingTarget, entries: &[CacheWrite], _: &Budget) -> Result<(), CacheError> {
        let event = next(&self.tape, "cache-write");
        assert_eq!(target.producer(), "hypa-v2", "{}", self.tape.context);
        let ids = entries.iter().map(|entry| key_id(entry.key.as_ref().unwrap())).collect();
        assert_eq!(event["ids"], J::Array(ids), "{}: cache write", self.tape.context);
        for (index, entry) in entries.iter().enumerate() {
            let bits = entry.bits.as_slice();
            let bytes: Vec<u8> = bits.iter().flat_map(|value| value.to_le_bytes()).collect();
            assert_eq!(event["bytes"][index], j!(bytes), "{}: stored vector {index}", self.tape.context);
            self.rows.insert(entry.key.unwrap(), bits.to_vec());
        }
        Ok(())
    }
}

struct Random(Arc<Mutex<RandomTape>>);
impl Rng for Random {
    fn random(&mut self) -> Result<f64, Error> { self.0.lock().unwrap().random() }
}

#[derive(Debug)]
struct Prepared(Vec<PromptMessage>);
impl PreparedHistory for Prepared {
    fn len(&self) -> usize { self.0.len() }

    fn row(&self, at: usize, budget: &Budget) -> Result<PromptMessage, StageError> {
        Ok(PromptMessage::from_value(self.0[at].to_value(budget)?, budget)?)
    }

    fn meta(&self, at: usize, budget: &Budget) -> Result<PreparedMeta, StageError> {
        let row = &self.0[at];
        Ok(PreparedMeta { role: row.role, memo: row.memo.as_ref().map(|memo| memo.copy(budget)).transpose()?,
            raw_memo: None, first_count: None })
    }

    fn batch(&self, _: &Budget) -> Result<Box<dyn PreparedBatchWriter>, StageError> {
        Ok(Box::new(Queue(VecDeque::new())))
    }
}

#[derive(Debug)]
struct Queue(VecDeque<SubRequest>);
impl PreparedBatchWriter for Queue {
    fn push(&mut self, request: SubRequest, _: &Budget) -> Result<(), StageError> {
        self.0.push_back(request);
        Ok(())
    }
    fn finish(self: Box<Self>, _: &Budget) -> Result<Box<dyn PreparedBatch>, StageError> { Ok(self) }
}

impl PreparedBatch for Queue {
    fn remaining(&self) -> usize { self.0.len() }
    fn take_next(&mut self, _: &Budget) -> Result<SubRequest, StageError> { Ok(self.0.pop_front().expect("queued summary")) }
}

#[test]
fn a_late_chatml_render_limit_prevents_dispatch_of_the_entire_staged_batch() {
    use risunest_memory::hypa_v2::SummaryService;

    let b = Budget::new(Limits { max_owned_bytes: 1 << 20, max_json_bytes: 1 << 16, max_text_units: 128,
        max_values: 1024, max_depth: 32, max_work: 100_000 }, Arc::new(AtomicBool::new(false))).unwrap();
    let text = |value: &str| Text::from_str(value, &b).unwrap();
    let prompt = text("<|im_start|>user\n{{slot}}{{slot}}<|im_end|>");
    let mut service = Summary::hypa_v3(&text("subModel"), &prompt, Plain, &b).unwrap();
    let mut inputs = [Ok(text("short")), Ok(text(&"x".repeat(96)))].into_iter();
    let writer = || Box::new(Queue(VecDeque::new())) as Box<dyn PreparedBatchWriter>;
    assert!(matches!(service.summarize_staged(&mut inputs, writer(), &b), Err(StageError::Limit(_))));
    let mut valid = std::iter::once(Ok(text("short")));
    let Ok(Step::NeedsHost(HostRequest::LlmStagedBatch(mut requests))) = service.summarize_staged(&mut valid, writer(), &b)
        else { panic!("the first request alone fits and the failed batch left no pending request") };
    assert_eq!(requests.take_next(&b).unwrap().messages[0].content.as_unicode(), Some("shortshort"));
}

fn complete(stage: &mut dyn MemoryStage, mut step: Result<Step<MemoryOutput>, StageError>, tape: &Tape, b: &Budget) -> Result<MemoryOutput, StageError> {
    let mut open = VecDeque::new();
    loop {
        step = match step? {
            Step::Done(output) => return Ok(output),
            Step::NeedsHost(request) => stage.resume(match request {
                HostRequest::PluginTokenizer { .. } => HostReply::Tokens(Vec::new()),
                HostRequest::Embed(_) => HostReply::Embeddings(Vec::new()),
                HostRequest::Llm(_) | HostRequest::LocalChat { .. } => summary_reply(&request, tape, b),
                // TS starts these in order too, and none after a failure or a Stop.
                HostRequest::LlmBatch(requests) => {
                    for request in requests {
                        if !matches!(tape.events.lock().unwrap().front(), Some(event) if event["kind"] == "summary") { break; }
                        open.push_back(summary_reply(&HostRequest::Llm(request), tape, b));
                    }
                    open.pop_front().expect("an issued summary")
                }
                HostRequest::LlmStagedBatch(mut batch) => {
                    while batch.remaining() > 0 && matches!(tape.events.lock().unwrap().front(), Some(event) if event["kind"] == "summary") {
                        open.push_back(summary_reply(&HostRequest::Llm(batch.take_next(b)?), tape, b));
                    }
                    open.pop_front().expect("an issued summary")
                }
                HostRequest::LlmNext => open.pop_front().expect("an issued summary"),
                _ => panic!("unexpected replay host kind"),
            }, b),
        };
    }
}

/// The summary function under `createHypaV3Preset` defaults and the case's settings.
fn summary(input: &Ir, b: &Budget) -> Summary<Plain> {
    let settings = field(input, "settings", b).unwrap();
    let setting = |key: &str, default: &str| match field(settings, key, b) { Some(Ir::Text(text)) => text.copy(b).unwrap(), _ => Text::from_str(default, b).unwrap() };
    Summary::hypa_v3(&setting("summarizationModel", "subModel"), &setting("summarizationPrompt", ""), Plain, b).unwrap()
}

/// `createHypaV3Preset` defaults under the case's settings.
fn config(input: &Ir, b: &Budget) -> HypaV3Config {
    let settings = field(input, "settings", b).unwrap();
    let ratio = |key: &str, default: f64| field(settings, key, b).map_or(default, number);
    let flag = |key: &str| matches!(field(settings, key, b), Some(Ir::Bool(true)));
    let separator = match field(settings, "summaryChunkSeparator", b) { Some(Ir::Text(text)) => text.copy(b).unwrap(), _ => Text::from_str("\\n\\n", b).unwrap() };
    let texts = |value: &Ir| value.array().unwrap().iter().map(|memo| match memo { Ir::Text(text) => text.copy(b).unwrap(), _ => panic!("memo") }).collect();
    let prepared = field(input, "prepared", b).map(|prepared| {
        let effective_memos = texts(field(prepared, "effectiveMessageMemos", b).unwrap());
        match field(prepared, "historyStartIndex", b) {
            Some(start) => HypaV3PreparedHistory::Boundary { effective_memos, history_start_index: number(start) as usize,
                boundary_memo: match field(prepared, "boundaryMemo", b) { Some(Ir::Text(text)) => text.copy(b).unwrap(), _ => panic!("boundary") } },
            None => HypaV3PreparedHistory::Window { effective_memos, greeting: false },
        }
    });
    let page_model = matches!(field(settings, "summarizationModel", b), Some(Ir::Text(model)) if !model.equals_ascii(b"subModel"));
    HypaV3Config {
        max_response: field(input, "maxResponse", b).map_or(0.0, number),
        memory_tokens_ratio: ratio("memoryTokensRatio", 0.2), extra_summarization_ratio: ratio("extraSummarizationRatio", 0.0),
        max_chats_per_summary: ratio("maxChatsPerSummary", 6.0), recent_memory_ratio: ratio("recentMemoryRatio", 0.4),
        similar_memory_ratio: ratio("similarMemoryRatio", 0.4), enable_similarity_correction: flag("enableSimilarityCorrection"),
        preserve_orphaned_memory: flag("preserveOrphanedMemory"), do_not_summarize_user_message: flag("doNotSummarizeUserMessage"),
        summary_chunk_separator: separator, query_chat_count: ratio("queryChatCount", 3.0), use_experimental_impl: flag("useExperimentalImpl"),
        summary_limits: (!page_model).then(|| TaskLimits { per_minute: ratio("summarizationRequestsPerMinute", 20.0),
            concurrent: ratio("summarizationMaxConcurrent", 1.0) }),
        embedding_limits: Some(TaskLimits { per_minute: ratio("embeddingRequestsPerMinute", 100.0), concurrent: ratio("embeddingMaxConcurrent", 1.0) }),
        contextual_embedding: false, prepared,
    }
}

const STANDARD: &[&str] = &["tokenizeChat", "summary", "local-chat", "prepare", "query"];
const EXPERIMENTAL: &[&str] = &["tokenizeChat", "summary", "local-chat", "cache-read", "cache-write", "local-embedding"];

fn replay(case: &Ir, expected: &J, id: &str, yields: u8, paged: bool) {
    let b = budget();
    assert_eq!(expected["scope"], "actual-hypav3-submodel-minilm-policy");
    let input = field(case, "input", &b).unwrap();
    let mut previous: Option<Text> = None;
    let mut cache = HashMap::new();
    let invocations = field(input, "invocations", &b).unwrap().array().unwrap();
    assert_eq!(invocations.len(), expected["invocations"].as_array().unwrap().len(), "{id}");
    for (index, invocation) in invocations.iter().enumerate() {
        let observed = &expected["invocations"][index];
        let context = format!("{id} invocation {index} yields={yields} paged={paged}");
        assert!(same_js_value(&observed["roomBefore"], &observed["roomAfter"]), "{context}: TS changed the room record");
        let stored = if field(invocation, "persistPrevious", &b).is_some() {
            // The fixture feeds the previous successful memory back through JSON, as stored data would be.
            Some(json::parse_json_text(previous.as_ref().expect("persisted memory"), &b).unwrap())
        } else {
            let mut room = unpack(field(input, "room", &b).unwrap(), &b);
            room.take(b"hypaV3Data", &b).unwrap()
        };
        let chats = unpack(field(input, "chats", &b).unwrap(), &b);
        let chats: Vec<PromptMessage> = match chats { Ir::Array(mut values) => values.as_mut_slice().iter_mut()
            .map(|value| PromptMessage::from_value(std::mem::replace(value, Ir::Undefined), &b).unwrap()).collect(), _ => panic!() };
        let config = config(input, &b);
        let start = match &config.prepared {
            Some(HypaV3PreparedHistory::Boundary { history_start_index, .. }) => *history_start_index,
            _ => 0,
        };
        let kinds = if config.use_experimental_impl { EXPERIMENTAL } else { STANDARD };
        let events = observed["events"].as_array().unwrap().iter()
            .filter(|event| kinds.contains(&event["kind"].as_str().unwrap())).cloned().collect();
        let tape = Tape { context: Arc::from(context.as_str()), events: Arc::new(Mutex::new(events)) };
        let draws: Vec<f64> = observed["random"].as_array().unwrap().iter().map(tagged_number).collect();
        let random = Arc::new(Mutex::new(RandomTape::new(draws.clone())));
        let memory_input = MemoryInput { chats, current_tokens: number(&unpack(field(invocation, "currentTokens", &b).unwrap(), &b)),
            max_context_tokens: number(&unpack(field(invocation, "maxContextTokens", &b).unwrap(), &b)) };
        let tokens = Tokens { tape: tape.clone(), held: Yielding::new(yields, "tokenizer") };
        let rng = Random(random.clone());
        let mut stage: Box<dyn MemoryStage + '_> = if config.use_experimental_impl {
            let empty = Text::from_str("", &b).unwrap();
            let model = Text::from_str("MiniLM", &b).unwrap();
            let target = EmbeddingTarget::capture(&model, None, &empty, &empty, &b).unwrap().for_experimental_summary(10);
            let store = Cache { tape: tape.clone(), rows: &mut cache };
            let local = LocalEmbeddings { tape: tape.clone(), held: Yielding::new(yields, "embedding") };
            let retrieval = HypaV1Retrieval::new(target, store, local, 1024).unwrap();
            Box::new(HypaV3::new(config, stored, tokens, retrieval, summary(input, &b), rng))
        } else {
            let search = Search { tape: tape.clone(), held: Yielding::new(yields, "retrieval") };
            Box::new(HypaV3::new(config, stored, tokens, search, summary(input, &b), rng))
        };
        let step = if paged {
            stage.run_paged(Arc::new(Prepared(memory_input.chats)), memory_input.current_tokens, memory_input.max_context_tokens, start, &b)
        } else { stage.run(memory_input, &b) };
        let result = complete(stage.as_mut(), step, &tape, &b);
        assert!(matches!(stage.resume(HostReply::Cancelled, &b), Err(StageError::Invalid(_))), "{context}: finished stage resumed");
        if let Some(event) = tape.events.lock().unwrap().front() { panic!("{context}: unconsumed observation {event}"); }
        assert_eq!(random.lock().unwrap().consumed(), draws.len(), "{context}: Math.random draws");
        let outcome = &observed["outcome"];
        match result {
            Err(StageError::Host(message)) => assert_eq!(String::from_utf16(&message).unwrap(), outcome["thrown"]["message"], "{context}"),
            Err(error) => panic!("{context}: {error:?}"),
            Ok(output) if outcome.get("thrown").is_some() => {
                // An error TS throws is returned with its message and no stored change.
                assert_eq!(output.error.as_ref().map(pack_text).as_ref(), Some(&outcome["thrown"]["message"]), "{context}");
                // TS then stores nothing. Native keeps the summaries this run was answered with.
                let paid = observed["events"].as_array().unwrap().iter()
                    .filter(|event| event["kind"] == "summary" && event["reply"]["type"] == "success" || event["kind"] == "local-chat" && event["reply"].is_string()).count();
                assert_eq!(output.effects.len(), usize::from(paid > 0), "{context}: only paid summaries are kept");
                if let [Effect::ChatField { value, .. }] = output.effects.as_slice() {
                    assert_eq!(field(value, "summaries", &b).unwrap().array().unwrap().len(), paid, "{context}");
                }
            }
            Ok(output) => {
                let returned = &outcome["returned"];
                let chats = J::Array(output.chats.iter().map(|chat| pack_message(chat, &b)).collect());
                if paged && output.error.is_some() {
                    assert!(output.chats.is_empty(), "{context}: paged errors release the input");
                } else {
                    assert!(same_js_value(&chats, &returned["chats"]), "{context}: chats {chats} != {}", returned["chats"]);
                }
                assert!(same_js_value(&pack_number(output.current_tokens), &returned["currentTokens"]), "{context}: tokens {}", output.current_tokens);
                assert_eq!(output.error.as_ref().map(pack_text).as_ref(), returned.get("error"), "{context}: error");
                match returned.get("memory") {
                    None => assert!(output.effects.is_empty(), "{context}: no memory returned"),
                    Some(memory) => {
                        let [Effect::ChatField { field, value }] = output.effects.as_slice() else { panic!("{context}: one stored-memory effect") };
                        assert_eq!(field.as_unicode(), Some("hypaV3Data"));
                        assert!(same_js_value(&pack(value), memory), "{context}: memory {} != {memory}", pack(value));
                        let persisted = json::stringify(value, &b).unwrap().unwrap();
                        assert_eq!(persisted.as_unicode(), observed["memoryJSON"].as_str(), "{context}: persisted JSON and key order");
                        if output.error.is_none() { previous = Some(persisted); }
                    }
                }
            }
        }
    }
}

#[test]
fn real_typescript_hypa_v3_policy_matches_immediate_and_suspended_native_policy() {
    let bytes = include_bytes!("../../../../tests/fixtures/rust-core/memory/hypa-v3/policy.cases.json");
    let expected: J = serde_json::from_str(include_str!("../../../../tests/fixtures/rust-core/memory/hypa-v3/policy.expected.json")).unwrap();
    assert_eq!(expected["fixtureSha256"], Sha256::digest(bytes).iter().map(|byte| format!("{byte:02x}")).collect::<String>());
    let b = budget();
    let cases = parse_json(std::str::from_utf8(bytes).unwrap(), &b).unwrap();
    assert_eq!(number(field(&cases, "schema", &b).unwrap()), expected["schema"].as_f64().unwrap());
    let cases = field(&cases, "cases", &b).unwrap().array().unwrap();
    let expected = expected["cases"].as_array().unwrap();
    assert!(!cases.is_empty());
    assert_eq!(cases.len(), expected.len());
    for (case, expected) in cases.iter().zip(expected) {
        let Some(Ir::Text(id)) = field(case, "id", &b) else { panic!("case id") };
        let id = id.as_unicode().unwrap().to_owned();
        assert_eq!(expected["id"], id.as_str());
        for yields in [0, 2] {
            for paged in [false, true] { replay(case, &expected["result"], &id, yields, paged); }
        }
    }
}
