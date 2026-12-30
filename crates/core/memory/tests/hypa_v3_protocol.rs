use risunest_ir::chat::{PromptMessage, Role};
use risunest_ir::rng::Tape;
use risunest_ir::stage::{Effect, EmbedRequest, HostReply, HostRequest, MemoryInput, MemoryOutput, MemoryStage, StageError, Step, SubRequest, TokenCounter, TokenInput};
use risunest_ir::{json, Budget, Limits, OwnedVec, Text, Value};
use risunest_memory::hanurai::{Retrieval, RetrievalOutput, ScoredDocument};
use risunest_memory::hypa_v2::{SummaryOutput, SummaryService};
use risunest_memory::hypa_v3::{HypaV3, HypaV3Config, HypaV3PreparedHistory, TaskLimits};
use std::borrow::Cow;
use std::sync::{atomic::{AtomicBool, Ordering}, Arc, Mutex};

fn limited(cancel: Arc<AtomicBool>) -> Budget {
    Budget::new(Limits { max_owned_bytes: 16 << 20, max_json_bytes: 1 << 20, max_text_units: 1 << 20,
        max_values: 100_000, max_depth: 128, max_work: 10_000_000 }, cancel).unwrap()
}
fn budget() -> Budget { limited(Arc::new(AtomicBool::new(false))) }
fn text(value: &str, budget: &Budget) -> Text { Text::from_str(value, budget).unwrap() }
fn object(properties: Vec<(&str, Value)>, budget: &Budget) -> Value {
    let mut value = Value::Object(OwnedVec::new(budget).unwrap());
    for (key, property) in properties { value.define(text(key, budget), property, budget).unwrap(); }
    value
}
fn array(values: Vec<Value>, budget: &Budget) -> Value {
    let mut array = OwnedVec::new(budget).unwrap();
    for value in values { array.push(value).unwrap(); }
    Value::Array(array)
}
fn summary(memos: Vec<Value>, budget: &Budget) -> Value {
    object(vec![("text", Value::Text(text("Stored.", budget))), ("chatMemos", array(memos, budget))], budget)
}
fn stored(summaries: Vec<Value>, budget: &Budget) -> Value { object(vec![("summaries", array(summaries, budget))], budget) }

#[test]
fn window_plan_uses_absolute_positions_and_the_first_surviving_duplicate() {
    use risunest_memory::hypa_v3::HistoryWindowMemos;
    let budget = budget();
    let metadata = || {
        let mut memos = HistoryWindowMemos::default();
        memos.push(0, "old".into());
        memos.reset(1);
        memos.push(2, "earlier".into());
        memos.reset(3);
        memos.push(4, String::new());
        // Absolute row 5 is disabled. Only enabled string IDs participate.
        memos.push(6, "두".into());
        memos.push(7, "later".into());
        memos.push(8, "두".into());
        memos
    };
    let summaries = stored(vec![
        summary(vec![Value::Text(text("later", &budget)), Value::Text(text("두", &budget))], &budget),
        summary(vec![Value::Text(text("earlier", &budget)), Value::Text(text("later", &budget))], &budget),
        summary(vec![Value::Text(text("removed", &budget))], &budget),
    ], &budget);
    let cleaned = metadata().plan(Some(&summaries), false, &budget).unwrap();
    assert_eq!(cleaned.extend_to, Some(6));
    assert_eq!(cleaned.effective_memos, ["두", "later", "두"]);
    // The deleted message of the last summary is passed over for the latest one that still exists.
    let preserved = metadata().plan(Some(&summaries), true, &budget).unwrap();
    assert_eq!(preserved.extend_to, Some(7));
    let deleted = stored(vec![summary(vec![Value::Text(text("earlier", &budget))], &budget), summary(vec![], &budget)], &budget);
    assert_eq!(metadata().plan(Some(&deleted), true, &budget).unwrap().extend_to, None);
    assert_eq!(metadata().into_effective_memos(), preserved.effective_memos);
}

#[test]
fn window_plan_falls_back_to_the_marker_for_empty_or_malformed_summaries() {
    use risunest_memory::hypa_v3::HistoryWindowMemos;
    let budget = budget();
    assert_eq!(HistoryWindowMemos::default().plan(None, false, &budget).unwrap().extend_to, Some(0));
    let known = || summary(vec![Value::Text(text("known", &budget))], &budget);
    for data in [
        Value::Null,
        stored(vec![], &budget),
        stored(vec![summary(vec![Value::Text(text("gone", &budget))], &budget)], &budget),
        stored(vec![summary(vec![], &budget)], &budget),
        stored(vec![summary(vec![Value::Null, Value::Text(text("known", &budget))], &budget)], &budget),
        stored(vec![summary(vec![Value::Number(1.0)], &budget), known()], &budget),
        stored(vec![known(), object(vec![], &budget)], &budget),
    ] {
        let mut metadata = HistoryWindowMemos::default();
        metadata.reset(2);
        metadata.push(4, "known".into());
        assert_eq!(metadata.plan(Some(&data), false, &budget).unwrap().extend_to, Some(2));
    }
}

#[test]
fn window_plan_goes_on_after_a_summary_of_the_greeting() {
    use risunest_memory::hypa_v3::HistoryWindowMemos;
    let b = budget();
    let id = |name: &str| Value::Text(text(name, &b));
    let plan = |marker: Option<usize>, summaries: Vec<Value>, preserve| {
        let mut metadata = HistoryWindowMemos::default();
        if let Some(index) = marker { metadata.reset(index); }
        for (index, id) in ["first", "second", "third"].into_iter().enumerate() { metadata.push(index + 4, id.into()); }
        let plan = metadata.plan(Some(&stored(summaries, &b)), preserve, &b).unwrap();
        (plan.extend_to, plan.greeting)
    };
    let greeting = || summary(vec![Value::Null, id("first")], &b);
    let second = || summary(vec![id("second")], &b);
    assert_eq!(plan(None, vec![greeting()], false), (Some(4), true));
    assert_eq!(plan(None, vec![greeting(), second()], false), (Some(5), true));
    assert_eq!(plan(None, vec![summary(vec![Value::Null], &b)], false), (Some(0), true));
    // After a marker the prompt has no greeting, so cleanup removes that summary and keeps the next.
    assert_eq!(plan(Some(3), vec![greeting()], false), (Some(3), false));
    assert_eq!(plan(Some(3), vec![greeting(), second()], false), (Some(5), false));
    assert_eq!(plan(Some(3), vec![greeting()], true), (Some(4), false));
}

#[test]
fn summary_boundary_rejects_ambiguous_prelude_memos_even_before_a_valid_summary() {
    use risunest_memory::hypa_v3::HistoryWindowMemos;
    let b = budget();
    let mut metadata = HistoryWindowMemos::default();
    for (index, id) in ["first", "NewChatExample", "last", "tail"].into_iter().enumerate() {
        metadata.push(index, id.into());
    }
    let id = |name: &str| Value::Text(text(name, &b));
    let first = || summary(vec![id("first")], &b);
    let last = || summary(vec![id("last")], &b);
    for summaries in [
        vec![summary(vec![Value::Null], &b), last()],
        vec![summary(vec![Value::Null, Value::Null, id("first")], &b), last()],
        vec![summary(vec![id("first"), Value::Null], &b), last()],
        vec![first(), summary(vec![Value::Null, id("last")], &b)],
        vec![summary(vec![Value::Null, id(""), id("first")], &b), last()],
        vec![summary(vec![Value::Null, id("first"), id("first")], &b), last()],
        vec![summary(vec![Value::Null, id("NewChatExample")], &b)],
    ] {
        let saved = stored(summaries, &b);
        assert_eq!(metadata.summary_boundary(&saved, false, 1.0, &b).unwrap(), None, "{saved:?}");
    }
}

/// Every dependency call and every resume it receives, in order.
type Log = Arc<Mutex<Vec<&'static str>>>;
fn leaf(kind: &str, budget: &Budget) -> Result<HostRequest, StageError> {
    Ok(match kind {
        "token" => HostRequest::PluginTokenizer { text: Text::from_str("probe", budget)? },
        "summary" => HostRequest::Llm(SubRequest { mode: Text::from_str("memory", budget)?, messages: Vec::new(),
            options: Value::Undefined, collect_plugin_stream: false }),
        _ => HostRequest::Embed(EmbedRequest { model: Text::from_str("probe", budget)?, texts: Vec::new() }),
    })
}
fn failed(reply: HostReply, name: &'static str) -> StageError {
    match reply {
        HostReply::Failed { message } => StageError::Host(message.units().collect()),
        HostReply::Cancelled => StageError::Cancelled,
        _ => StageError::Invalid(Cow::Borrowed(name)),
    }
}

/// Counts every message as three tokens. `fail_on` makes the n-th call (1-based) fail.
struct Tokens { log: Log, suspend: bool, calls: usize, fail_on: Option<(usize, StageError)> }
impl TokenCounter for Tokens {
    fn count(&mut self, input: TokenInput<'_>, budget: &Budget) -> Result<Step<u32>, StageError> {
        let TokenInput::Message(_) = input else { panic!("HypaV3 counts complete messages") };
        self.log.lock().unwrap().push("token");
        self.calls += 1;
        if self.fail_on.as_ref().is_some_and(|(at, _)| *at == self.calls) { return Err(self.fail_on.take().unwrap().1); }
        if self.suspend { Ok(Step::NeedsHost(leaf("token", budget)?)) } else { Ok(Step::Done(3)) }
    }
    fn resume(&mut self, reply: HostReply, _: &Budget) -> Result<Step<u32>, StageError> {
        self.log.lock().unwrap().push("token-resume");
        match reply { HostReply::Tokens(ids) => Ok(Step::Done(ids.len() as u32)), other => Err(failed(other, "probe-token-reply")) }
    }
}
struct Summaries { log: Log, suspend: bool, fail: Option<StageError> }
impl SummaryService for Summaries {
    fn summarize(&mut self, _: Text, budget: &Budget) -> Result<Step<SummaryOutput>, StageError> {
        self.log.lock().unwrap().push("summary");
        if let Some(error) = self.fail.take() { return Err(error); }
        if self.suspend { Ok(Step::NeedsHost(leaf("summary", budget)?)) } else { Ok(Step::Done(SummaryOutput::Success(text("S", budget)))) }
    }
    fn resume(&mut self, reply: HostReply, budget: &Budget) -> Result<Step<SummaryOutput>, StageError> {
        self.log.lock().unwrap().push("summary-resume");
        match reply { HostReply::Value(_) => Ok(Step::Done(SummaryOutput::Success(text("S", budget)))), other => Err(failed(other, "probe-summary-reply")) }
    }
}
/// Scores every prepared document 1.
struct Search { log: Log, suspend: bool, documents: Vec<Text>, preparing: bool }
impl Search {
    fn scored(&self, budget: &Budget) -> RetrievalOutput {
        RetrievalOutput::Scored(self.documents.iter().map(|document| ScoredDocument { document: Some(document.copy(budget).unwrap()), score: 1.0 }).collect())
    }
}
impl Retrieval for Search {
    fn prepare(&mut self, documents: Vec<Text>, budget: &Budget) -> Result<Step<RetrievalOutput>, StageError> {
        self.log.lock().unwrap().push("prepare");
        self.documents = documents;
        self.preparing = true;
        if !self.suspend { return Ok(Step::Done(RetrievalOutput::Prepared)); }
        let texts = self.documents.iter().map(|document| document.copy(budget).unwrap()).collect();
        Ok(Step::NeedsHost(HostRequest::Embed(EmbedRequest { model: text("probe", budget), texts })))
    }
    fn query(&mut self, _: Text, budget: &Budget) -> Result<Step<RetrievalOutput>, StageError> {
        self.log.lock().unwrap().push("query");
        self.preparing = false;
        if self.suspend { Ok(Step::NeedsHost(leaf("retrieval", budget)?)) } else { Ok(Step::Done(self.scored(budget))) }
    }
    fn resume(&mut self, reply: HostReply, budget: &Budget) -> Result<Step<RetrievalOutput>, StageError> {
        self.log.lock().unwrap().push("retrieval-resume");
        match reply {
            HostReply::Embeddings(_) if self.preparing => Ok(Step::Done(RetrievalOutput::Prepared)),
            HostReply::Embeddings(_) => Ok(Step::Done(self.scored(budget))),
            other => Err(failed(other, "probe-retrieval-reply")),
        }
    }
}

fn config(budget: &Budget) -> HypaV3Config {
    HypaV3Config { max_response: 0.0, memory_tokens_ratio: 0.5, extra_summarization_ratio: 0.0, max_chats_per_summary: 2.0,
        recent_memory_ratio: 0.3, similar_memory_ratio: 0.3, enable_similarity_correction: true, preserve_orphaned_memory: false,
        do_not_summarize_user_message: false, summary_chunk_separator: text("\\n\\n", budget), query_chat_count: 2.0,
        use_experimental_impl: false, summary_limits: None, embedding_limits: None, contextual_embedding: false, prepared: None }
}
type Stage = HypaV3<Tokens, Search, Summaries, Tape>;
fn failing(config: HypaV3Config, stored: Option<Value>, suspend: bool, log: &Log, tokens: Option<(usize, StageError)>, summary: Option<StageError>) -> Stage {
    HypaV3::new(config, stored, Tokens { log: log.clone(), suspend, calls: 0, fail_on: tokens },
        Search { log: log.clone(), suspend, documents: Vec::new(), preparing: false }, Summaries { log: log.clone(), suspend, fail: summary },
        Tape::new(vec![0.25]))
}
fn build(config: HypaV3Config, stored: Option<Value>, suspend: bool, log: &Log) -> Stage { failing(config, stored, suspend, log, None, None) }
/// Two summarized batches, then a recent, similar (with a correction summary) and random selection: every
/// dependency kind is called and every phase runs.
fn history(budget: &Budget) -> MemoryInput {
    let chats = ["a", "b", "c", "d", "e", "f"].iter().map(|content| {
        let mut message = PromptMessage::new(Role::User, text(content, budget));
        message.memo = Some(text(content, budget));
        message
    }).collect();
    MemoryInput { chats, current_tokens: 20.0, max_context_tokens: 20.0 }
}
const SEQUENCE: [&str; 17] = ["token", "token", "token", "summary", "token", "token", "summary", "token", "prepare", "summary",
    "query", "query", "query", "token", "token", "token", "token"];
fn reply(request: &HostRequest) -> HostReply {
    match request {
        HostRequest::PluginTokenizer { .. } => HostReply::Tokens(vec![0.0, 0.0, 0.0]),
        HostRequest::Llm(_) => HostReply::Value(Value::Undefined),
        HostRequest::Embed(_) => HostReply::Embeddings(Vec::new()),
        _ => panic!("unexpected host request"),
    }
}
fn kind(request: &HostRequest) -> &'static str {
    match request { HostRequest::PluginTokenizer { .. } => "token", HostRequest::Llm(_) => "summary", _ => "retrieval" }
}
fn complete(stage: &mut Stage, mut step: Result<Step<MemoryOutput>, StageError>, budget: &Budget) -> MemoryOutput {
    for _ in 0..64 {
        match step.unwrap() { Step::Done(output) => return output, Step::NeedsHost(request) => step = stage.resume(reply(&request), budget) }
    }
    panic!("the stage kept requesting host work");
}
fn advance(stage: &mut Stage, position: usize, budget: &Budget) -> HostRequest {
    let mut step = stage.run(history(budget), budget).unwrap();
    for _ in 0..position { let Step::NeedsHost(request) = step else { panic!() }; step = stage.resume(reply(&request), budget).unwrap(); }
    let Step::NeedsHost(request) = step else { panic!("no pending call at {position}") };
    request
}

#[test]
fn contextual_similarity_keeps_duplicate_chunk_positions() {
    use risunest_memory::hypa_v1::*;

    struct EmptyCache;
    impl ImmediateCache for EmptyCache {
        fn read_batch(&mut self, _: &[CacheKey], b: &Budget) -> Result<OwnedVec<Option<CacheRow>>, CacheError> {
            Ok(OwnedVec::new(b).unwrap())
        }
        fn write_batch(&mut self, _: &EmbeddingTarget, _: &[CacheWrite], _: &Budget) -> Result<(), CacheError> { Ok(()) }
    }
    fn vectors(values: &[f64], b: &Budget) -> Result<Step<EmbeddingBatch>, StageError> {
        let mut batch = OwnedVec::new(b)?;
        for &value in values {
            let mut vector = OwnedVec::new(b)?;
            vector.push(value)?;
            batch.push(Some(EmbeddingVector::F64(vector)))?;
        }
        Ok(Step::Done(batch))
    }
    struct Service;
    impl EmbeddingService for Service {
        fn embed_document_groups(&mut self, _: EmbeddingTarget, groups: OwnedVec<OwnedVec<Text>>, b: &Budget)
            -> Result<Step<EmbeddingBatch>, StageError> {
            let groups = groups.as_slice().iter().map(|group|
                group.as_slice().iter().map(|chunk| chunk.as_unicode().unwrap()).collect::<Vec<_>>()).collect::<Vec<_>>();
            assert_eq!(groups, [["x", "x"], ["y", "z"]]);
            vectors(&[0.1, 1.0, 0.9, 0.8], b)
        }
        fn embed(&mut self, request: EmbeddingRequest, b: &Budget) -> Result<Step<EmbeddingBatch>, StageError> {
            assert_eq!(request.purpose, EmbeddingPurpose::Query);
            vectors(&[1.0], b)
        }
        fn resume(&mut self, _: HostReply, _: &Budget) -> Result<Step<EmbeddingBatch>, StageError> { unreachable!() }
    }

    let b = budget();
    let target = EmbeddingTarget::capture(&text("voyageContext3", &b), None, &text("", &b), &text("", &b), &b).unwrap();
    let retrieval = HypaV1Retrieval::new(target, EmptyCache, Service, 8).unwrap().for_summary_chunks();
    let entry = |content: &str, memo: &str| object(vec![("text", Value::Text(text(content, &b))),
        ("chatMemos", array(vec![Value::Text(text(memo, &b))], &b))], &b);
    let data = stored(vec![entry("x\n\nx", "b"), entry(" y\n\n \n\nz ", "d")], &b);
    // Only one parent fits. Child ranks 1 and 4 beat 2 and 3, unless both x positions reuse the first score.
    let settings = HypaV3Config { contextual_embedding: true, memory_tokens_ratio: 0.3, query_chat_count: 1.0,
        recent_memory_ratio: 0.0, similar_memory_ratio: 1.0, ..config(&b) };
    let mut stage = HypaV3::new(settings, Some(data), Tokens { log: Arc::default(), suspend: false, calls: 0, fail_on: None },
        retrieval, Summaries { log: Arc::default(), suspend: false, fail: None }, Tape::new(Vec::new()));
    let Step::Done(output) = stage.run(history(&b), &b).unwrap() else { panic!("inline retrieval") };
    assert!(output.error.is_none());
    assert_eq!(output.chats[0].content.as_unicode(), Some("<Past Events Summary>\nx\n\nx\n</Past Events Summary>"));
}

#[test]
fn experimental_contextual_similarity_groups_chunks_and_embeds_each_query_alone() {
    use risunest_memory::hypa_v1::*;
    use std::collections::HashMap;

    type Rows = Arc<Mutex<HashMap<CacheKey, Vec<u32>>>>;
    struct Cache(Rows);
    impl ImmediateCache for Cache {
        fn read_batch(&mut self, keys: &[CacheKey], b: &Budget) -> Result<OwnedVec<Option<CacheRow>>, CacheError> {
            let rows = self.0.lock().unwrap();
            let mut found = OwnedVec::new(b).unwrap();
            for key in keys {
                found.push(rows.get(key).map(|bits| {
                    let mut copy = OwnedVec::new(b).unwrap();
                    copy.extend(bits).unwrap();
                    CacheRow { key: *key, dimensions: bits.len(), bits: copy }
                })).unwrap();
            }
            Ok(found)
        }
        fn write_batch(&mut self, _: &EmbeddingTarget, writes: &[CacheWrite], _: &Budget) -> Result<(), CacheError> {
            let mut rows = self.0.lock().unwrap();
            for write in writes { rows.insert(write.key.unwrap(), write.bits.as_slice().to_vec()); }
            Ok(())
        }
    }
    /// Embeds by a fixed table and records what each request held.
    struct Service(Log);
    impl Service {
        fn vectors(texts: &[&str], b: &Budget) -> Result<Step<EmbeddingBatch>, StageError> {
            let mut batch = OwnedVec::new(b)?;
            for text in texts {
                let mut vector = OwnedVec::new(b)?;
                for value in match *text { "x" => [1.0, 0.0], "e" => [0.0, 1.0], "z" => [0.0, 1.0], _ => [-1.0, 0.0] } { vector.push(value)?; }
                batch.push(Some(EmbeddingVector::F64(vector)))?;
            }
            Ok(Step::Done(batch))
        }
    }
    impl EmbeddingService for Service {
        fn embed_document_groups(&mut self, _: EmbeddingTarget, groups: OwnedVec<OwnedVec<Text>>, b: &Budget) -> Result<Step<EmbeddingBatch>, StageError> {
            self.0.lock().unwrap().push("groups");
            let groups: Vec<Vec<_>> = groups.as_slice().iter().map(|group| group.as_slice().iter().map(|chunk| chunk.as_unicode().unwrap()).collect()).collect();
            assert_eq!(groups, [vec!["x", "x"], vec!["y", "z"]]);
            Self::vectors(&groups.concat(), b)
        }
        fn embed(&mut self, request: EmbeddingRequest, b: &Budget) -> Result<Step<EmbeddingBatch>, StageError> {
            self.0.lock().unwrap().push("queries");
            assert_eq!(request.purpose, EmbeddingPurpose::Query);
            let EmbeddingInput::Batch(texts) = &request.input else { panic!("experimental queries travel together") };
            let texts: Vec<_> = texts.as_slice().iter().map(|text| text.as_unicode().unwrap()).collect();
            assert_eq!(texts, ["e", "f"]);
            Self::vectors(&texts, b)
        }
        fn resume(&mut self, _: HostReply, _: &Budget) -> Result<Step<EmbeddingBatch>, StageError> { unreachable!() }
    }

    let b = budget();
    let entry = |content: &str, memo: &str| object(vec![("text", Value::Text(text(content, &b))),
        ("chatMemos", array(vec![Value::Text(text(memo, &b))], &b))], &b);
    let rows = Rows::default();
    for (sent, requests) in [("cold", vec!["groups", "queries"]), ("warm", vec![])] {
        let target = EmbeddingTarget::capture(&text("voyageContext3", &b), None, &text("", &b), &text("", &b), &b).unwrap()
            .for_experimental_summary(50);
        let log: Log = Arc::default();
        let retrieval = HypaV1Retrieval::new(target, Cache(rows.clone()), Service(log.clone()), 8).unwrap();
        // One parent fits. The newest chat asks for y, the one before it for z.
        let settings = HypaV3Config { use_experimental_impl: true, contextual_embedding: true, memory_tokens_ratio: 0.3,
            recent_memory_ratio: 0.0, similar_memory_ratio: 1.0, ..config(&b) };
        let data = stored(vec![entry("x\n\nx", "b"), entry(" y\n\n \n\nz ", "d")], &b);
        let mut stage = HypaV3::new(settings, Some(data), Tokens { log: Arc::default(), suspend: false, calls: 0, fail_on: None },
            retrieval, Summaries { log: Arc::default(), suspend: false, fail: None }, Tape::new(Vec::new()));
        let Step::Done(output) = stage.run(history(&b), &b).unwrap() else { panic!("{sent}: inline retrieval") };
        assert!(output.error.is_none(), "{sent}: {:?}", output.error);
        assert_eq!(output.chats[0].content.as_unicode(), Some("<Past Events Summary>\n y\n\n \n\nz \n</Past Events Summary>"), "{sent}");
        assert_eq!(*log.lock().unwrap(), requests, "{sent}");
        assert_eq!(rows.lock().unwrap().len(), 6, "{sent}: a repeated chunk keeps both positions");
    }
}

#[test]
fn stage_is_single_use_and_routes_each_reply_to_the_pending_dependency() {
    let b = budget();
    let log: Log = Arc::default();
    let mut idle = build(config(&b), None, true, &log);
    assert!(matches!(idle.resume(HostReply::Tokens(Vec::new()), &b), Err(StageError::Invalid(name)) if name == "hypa-v3-not-suspended"));
    for suspend in [false, true] {
        let log: Log = Arc::default();
        let mut once = build(config(&b), None, suspend, &log);
        let step = once.run(history(&b), &b);
        let output = complete(&mut once, step, &b);
        assert!(output.error.is_none());
        assert_eq!(output.effects.len(), 1);
        assert_eq!(*log.lock().unwrap(), if suspend { SEQUENCE.iter().flat_map(|call| [*call, match *call {
            "token" => "token-resume", "summary" => "summary-resume", _ => "retrieval-resume" }]).collect() } else { SEQUENCE.to_vec() });
        assert!(matches!(once.run(history(&b), &b), Err(StageError::Invalid(name)) if name == "hypa-v3-already-started"));
        assert!(matches!(once.resume(HostReply::Tokens(Vec::new()), &b), Err(StageError::Invalid(name)) if name == "hypa-v3-not-suspended"));
    }
    // The reply goes to the dependency that asked; the stage neither inspects nor reroutes it.
    for (position, wrong) in [(0, HostReply::Embeddings(Vec::new())), (3, HostReply::Tokens(Vec::new())), (8, HostReply::Value(Value::Undefined))] {
        let log: Log = Arc::default();
        let mut routed = build(config(&b), None, true, &log);
        let request = advance(&mut routed, position, &b);
        let expected = match kind(&request) { "token" => "probe-token-reply", "summary" => "probe-summary-reply", _ => "probe-retrieval-reply" };
        match routed.resume(wrong, &b) {
            Err(StageError::Invalid(name)) => assert_eq!((position < 8, name.as_ref()), (true, expected)),
            // Two summaries were received before the last call, so the run ends with them.
            Ok(Step::Done(output)) => {
                assert_eq!((position, output.error.as_ref().and_then(Text::as_unicode)), (8, Some(format!("[HypaV3] {expected}").as_str())));
                assert_eq!(output.effects.len(), 1);
            }
            _ => panic!("{position}: a misrouted reply ends the run"),
        }
        assert!(matches!(routed.resume(reply(&request), &b), Err(StageError::Invalid(name)) if name == "hypa-v3-not-suspended"));
    }
}

#[test]
fn cancellation_while_pending_reaches_no_dependency_and_publishes_nothing() {
    for (position, pending) in [(0, "token"), (3, "summary"), (8, "retrieval"), (9, "summary"), (10, "retrieval"), (16, "token")] {
        let cancel = Arc::new(AtomicBool::new(false));
        let b = limited(cancel.clone());
        let log: Log = Arc::default();
        let mut cancelled = build(config(&b), None, true, &log);
        let request = advance(&mut cancelled, position, &b);
        assert_eq!(kind(&request), pending);
        let calls = log.lock().unwrap().len();
        cancel.store(true, Ordering::Relaxed);
        assert!(matches!(cancelled.resume(reply(&request), &b), Err(StageError::Cancelled)));
        assert_eq!(log.lock().unwrap().len(), calls, "the pending {pending} dependency never receives the reply");
        cancel.store(false, Ordering::Relaxed);
        assert!(matches!(cancelled.resume(reply(&request), &b), Err(StageError::Invalid(name)) if name == "hypa-v3-not-suspended"));
    }
}

#[test]
fn caught_failures_return_memory_once_and_other_failures_end_the_run() {
    let b = budget();
    let boom = || StageError::Host(text("boom", &budget()).units().collect());
    // A host failure in the summary `try` returns the working memory with the error.
    let log: Log = Arc::default();
    let mut caught = failing(config(&b), Some(stored(vec![summary(vec![Value::Text(text("a", &b))], &b)], &b)), false, &log, None, Some(boom()));
    let Ok(Step::Done(output)) = caught.run(history(&b), &b) else { panic!("returned error") };
    assert_eq!(output.error.as_ref().and_then(Text::as_unicode), Some("[HypaV3] Summarization failed: Error: boom"));
    assert_eq!(output.effects.len(), 1, "the memory is published once");
    assert!(matches!(caught.resume(HostReply::Value(Value::Undefined), &b), Err(StageError::Invalid(name)) if name == "hypa-v3-not-suspended"));
    // Other summary failures are terminal: no output, no stored change.
    let log: Log = Arc::default();
    let mut limited_summary = failing(config(&b), None, false, &log, None, Some(StageError::Limit(Cow::Borrowed("probe"))));
    assert!(matches!(limited_summary.run(history(&b), &b), Err(StageError::Limit(name)) if name == "probe"));
    // A count of newly generated memory can fail on a tokenizer capability that only the run reaches.
    let log: Log = Arc::default();
    let mut config_for_owned = config(&b);
    config_for_owned.similar_memory_ratio = 0.0;
    config_for_owned.recent_memory_ratio = 1.0;
    let mut owned = failing(config_for_owned, None, false, &log,
        Some((6, StageError::Unsupported(Cow::Borrowed("tokenizer-unicode-version")))), None);
    let Ok(Step::Done(output)) = owned.run(history(&b), &b) else { panic!("the owned run returns its partial memory") };
    assert_eq!(output.error.as_ref().and_then(Text::as_unicode), Some("[HypaV3] Tokenizer could not count memory: tokenizer-unicode-version"));
    let [Effect::ChatField { value, .. }] = output.effects.as_slice() else { panic!("completed summaries") };
    assert_eq!(value.get(b"summaries", &b).unwrap().and_then(Value::array).map(<[Value]>::len), Some(2));

    // A failure TS throws away the run for keeps the summaries the run already made.
    for (error, message) in [(boom(), "[HypaV3] boom"), (StageError::Limit(Cow::Borrowed("probe")), "[HypaV3] probe"),
        (StageError::Invalid(Cow::Borrowed("probe")), "[HypaV3] probe")] {
        let mut kept = config(&b);
        kept.similar_memory_ratio = 0.0;
        kept.recent_memory_ratio = 1.0;
        let mut stage = failing(kept, None, false, &Log::default(), Some((6, error)), None);
        let Ok(Step::Done(output)) = stage.run(history(&b), &b) else { panic!("{message}: the paid summaries stay") };
        assert_eq!(output.error.as_ref().and_then(Text::as_unicode), Some(message));
        let [Effect::ChatField { value, .. }] = output.effects.as_slice() else { panic!("{message}: one stored-memory effect") };
        assert_eq!(value.get(b"summaries", &b).unwrap().and_then(Value::array).map(<[Value]>::len), Some(2), "{message}");
    }

    // A tokenizer host failure outside the similarity `try` propagates as TS throws it; inside, it returns memory.
    let log: Log = Arc::default();
    let mut thrown = failing(config(&b), None, false, &log, Some((1, boom())), None);
    assert!(matches!(thrown.run(history(&b), &b), Err(StageError::Host(message)) if String::from_utf16(&message).unwrap() == "[HypaV3] boom"));
    let log: Log = Arc::default();
    // The seventh count is the first similar candidate.
    let mut similar = failing(config(&b), None, false, &log, Some((7, boom())), None);
    let Ok(Step::Done(output)) = similar.run(history(&b), &b) else { panic!("returned error") };
    assert_eq!(output.error.as_ref().and_then(Text::as_unicode), Some("[HypaV3] Similarity search failed: Error: boom"));
    assert_eq!(output.effects.len(), 1);
    assert_eq!(log.lock().unwrap().len(), 14, "the run ends at the failed similar candidate count");
    // A user abort reaches a pending summary or retrieval as its cancellation, which TS's signal throws inside the same
    // `try`: the summaries made before it are returned with the abort. A tokenizer has no signal, so its cancellation
    // ends the run.
    let aborted = "AbortError: signal is aborted without reason";
    for (position, pending, section, summaries) in [(6, "summary", "Summarization", 1), (8, "retrieval", "Similarity search", 2),
        (9, "summary", "Summarization", 2), (10, "retrieval", "Similarity search", 2)] {
        let log: Log = Arc::default();
        let mut stage = build(config(&b), None, true, &log);
        let request = advance(&mut stage, position, &b);
        assert_eq!(kind(&request), pending);
        let Ok(Step::Done(output)) = stage.resume(HostReply::Cancelled, &b) else { panic!("{position}: returned error") };
        assert_eq!(output.error.as_ref().and_then(Text::as_unicode), Some(format!("[HypaV3] {section} failed: {aborted}").as_str()));
        let [Effect::ChatField { value, .. }] = output.effects.as_slice() else { panic!("{position}: one stored-memory effect") };
        assert_eq!(value.get(b"summaries", &b).unwrap().and_then(Value::array).map(<[Value]>::len), Some(summaries), "{position}");
        assert!(matches!(stage.resume(HostReply::Cancelled, &b), Err(StageError::Invalid(name)) if name == "hypa-v3-not-suspended"));
    }
    let log: Log = Arc::default();
    let mut tokenizer = build(config(&b), None, true, &log);
    assert_eq!(kind(&advance(&mut tokenizer, 0, &b)), "token");
    assert!(matches!(tokenizer.resume(HostReply::Cancelled, &b), Err(StageError::Cancelled)));
}

#[test]
fn experimental_limits_that_start_no_task_end_the_run_before_its_request() {
    let b = budget();
    let limits = |per_minute, concurrent| Some(TaskLimits { per_minute, concurrent });
    let build_with = |change: &dyn Fn(&mut HypaV3Config), log: &Log| {
        let mut settings = config(&b);
        settings.use_experimental_impl = true;
        change(&mut settings);
        build(settings, None, false, log)
    };
    // Without a saved summary the experimental form reserves no memory tokens until the history is over the limit.
    let over = || { let mut input = history(&b); input.current_tokens = 21.0; input };
    let rate = "[HypaV3] maxConcurrentTasks must be less than tasksPerMinute";
    for (value, message) in [(limits(1.0, 2.0), rate), (limits(0.0, 1.0), rate),
        (limits(1.0, 0.0), "[HypaV3] The number of concurrent requests must be greater than 0.")] {
        let log: Log = Arc::default();
        let Ok(Step::Done(output)) = build_with(&|c| c.summary_limits = value, &log).run(over(), &b) else { panic!("{value:?}") };
        assert_eq!(output.error.as_ref().and_then(Text::as_unicode), Some(message));
        assert!(output.effects.is_empty() && !log.lock().unwrap().contains(&"summary"), "{value:?}: nothing was requested");
        // The summaries are paid for when the embedding limits are read.
        let log: Log = Arc::default();
        let Ok(Step::Done(output)) = build_with(&|c| c.embedding_limits = value, &log).run(over(), &b) else { panic!("{value:?}") };
        assert_eq!(output.error.as_ref().and_then(Text::as_unicode), Some(message));
        let [Effect::ChatField { value, .. }] = output.effects.as_slice() else { panic!("the paid summaries stay") };
        assert_eq!(value.get(b"summaries", &b).unwrap().and_then(Value::array).map(<[Value]>::len), Some(2));
        assert!(!log.lock().unwrap().contains(&"prepare"));
    }
    // Nothing to summarize reads no summary limits, and without similar memory the embedding limits are not read.
    let log: Log = Arc::default();
    let mut idle = build_with(&|c| {
        c.summary_limits = limits(1.0, 2.0);
        c.embedding_limits = limits(1.0, 2.0);
        c.similar_memory_ratio = 0.0;
    }, &log);
    let Ok(Step::Done(output)) = idle.run(history(&b), &b) else { panic!("no summary needed") };
    assert!(output.error.is_none(), "{:?}", output.error);
}

const REGEX_SEPARATORS: [(&str, &str); 8] = [
    (r"\d", "I1II2III"), ("/x/i", "IXIIxIII"), ("/x/u", "IxIIxIII"), ("[a]", "IaIIaIII"),
    ("a|b", "IaIIbIII"), ("x+", "IxIIxxxIII"), (r"\01", "I\x01II\x01III"), (r"\x41", "IAIIAIII"),
];

#[test]
fn summary_separator_patterns_prepare_the_expected_chunks() {
    // A search of the last one passes a limit.
    let (stuck, long) = (format!("(?:{}a)*[b-z]", "()".repeat(2000)), "a".repeat(3000));
    let extra: [(&str, &str, &[&str]); 4] = [
        (r"\n+", " Dawn \n Noon\n\n\nDusk ", &["Dawn", "Noon", "Dusk"]),
        (r"(?=Scene)", "Scene 1Scene 2Scene 3", &["Scene 1", "Scene 2", "Scene 3"]),
        ("[", "Dawn\nMist\n\nNoon\n\nDusk", &["Dawn\nMist", "Noon", "Dusk"]),
        (stuck.as_str(), long.as_str(), &[long.as_str()]),
    ];
    for (separator, source, expected) in extra.into_iter().chain(REGEX_SEPARATORS.map(|(pattern, s)| (pattern, s, &["I", "II", "III"] as &[&str]))) {
        let b = budget();
        let mut settings = config(&b);
        settings.summary_chunk_separator = text(separator, &b);
        let mut record = summary(["a", "b", "c", "d"].map(|memo| Value::Text(text(memo, &b))).into(), &b);
        record.define(text("text", &b), Value::Text(text(source, &b)), &b).unwrap();
        let mut stage = build(settings, Some(stored(vec![record], &b)), true, &Log::default());
        let mut step = stage.run(history(&b), &b).unwrap();
        while let Step::NeedsHost(request @ HostRequest::PluginTokenizer { .. }) = step {
            step = stage.resume(reply(&request), &b).unwrap();
        }
        let Step::NeedsHost(HostRequest::Embed(request)) = step else { panic!("missing retrieval for {separator:?}") };
        let chunks: Vec<_> = request.texts.iter().map(|chunk| chunk.as_unicode().unwrap()).collect();
        assert_eq!(chunks, expected, "retrieval chunks for {separator:?}");
    }
}

#[test]
fn declines_and_the_ratio_error_come_before_any_dependency_call() {
    let b = budget();
    let run = |config: HypaV3Config, stored: Option<Value>| {
        let log: Log = Arc::default();
        let mut stage = build(config, stored, true, &log);
        let result = stage.run(history(&b), &b);
        assert!(log.lock().unwrap().is_empty(), "no dependency call before the result");
        result
    };
    let declined = |result: Result<Step<MemoryOutput>, StageError>, field: &str| {
        assert!(matches!(&result, Err(StageError::Invalid(name)) if name == field), "{field}: {:?}", result.as_ref().err());
    };
    let with = |change: &dyn Fn(&mut HypaV3Config)| -> HypaV3Config { let mut config = config(&b); change(&mut config); config };
    let Ok(Step::Done(output)) = run(with(&|c| {
        c.use_experimental_impl = true;
        c.similar_memory_ratio = 0.0;
        c.prepared = Some(HypaV3PreparedHistory::Boundary {
            effective_memos: vec![text("a", &b)], boundary_memo: text("a", &b), history_start_index: 1,
        });
    }), None) else { panic!("experimental boundary") };
    assert_eq!(output.error.as_ref().and_then(Text::as_unicode), Some("[HypaV3] Prepared history is unsupported by experimental Hypa V3"));
    assert!(output.effects.is_empty());
    for experimental in [false, true] {
        let Ok(Step::Done(output)) = run(with(&|c| {
            c.use_experimental_impl = experimental;
            c.recent_memory_ratio = 0.7;
            c.similar_memory_ratio = 0.4;
            c.max_chats_per_summary = 0.0;
        }), Some(Value::Number(1.0))) else { panic!("ratio error") };
        assert_eq!(output.error.as_ref().and_then(Text::as_unicode),
            Some("[HypaV3] The sum of Recent Memory Ratio and Similar Memory Ratio is greater than 1."));
        assert!(output.effects.is_empty());
        assert_eq!((output.chats.len(), output.current_tokens), (6, 20.0));
    }
    for value in [0.0, -1.0, 1.5, f64::NAN, f64::INFINITY] {
        declined(run(with(&|c: &mut HypaV3Config| c.max_chats_per_summary = value), None), "hypa-v3-max-chats-per-summary");
    }
    for value in [-1.0, 0.5, f64::NAN] { declined(run(with(&|c: &mut HypaV3Config| c.query_chat_count = value), None), "hypa-v3-query-chat-count"); }
    assert!(matches!(run(with(&|c: &mut HypaV3Config| c.contextual_embedding = true), None),
        Err(StageError::Invalid(name)) if name == "hypa-v3-contextual-embedding"));
    // Supported expressions must still fail before the first dependency if the compiled pattern would exceed its limit.
    let alternatives = "x|".repeat(risunest_regex::engine::DEFAULT_COMPILE_LIMITS.max_pattern_units / 2 + 1);
    for (separator, _) in REGEX_SEPARATORS {
        let long = match separator.strip_prefix('/') {
            Some(body) => format!("/{alternatives}{body}"),
            None => format!("{alternatives}{separator}"),
        };
        let result = run(with(&|c: &mut HypaV3Config| c.summary_chunk_separator = text(&long, &b)), None);
        assert!(matches!(result, Err(StageError::Limit(name)) if name == "regex-pattern-units"), "{separator}");
    }
    // Both similarity checks apply only when similar memory is selected.
    let contextual = with(&|c: &mut HypaV3Config| { c.contextual_embedding = true; c.similar_memory_ratio = 0.0 });
    let pattern = with(&|c: &mut HypaV3Config| { c.summary_chunk_separator = text("\\d", &b); c.similar_memory_ratio = 0.0 });
    for config in [contextual, pattern] {
        let log: Log = Arc::default();
        let mut stage = build(config, None, false, &log);
        assert!(matches!(stage.run(history(&b), &b), Ok(Step::Done(output)) if output.error.is_none()));
    }
    let entry = |properties: Vec<(&str, Value)>| object(properties, &b);
    let stored_cases = [
        Value::Text(text("x", &b)),
        array(Vec::new(), &b),
        entry(vec![("summary", array(Vec::new(), &b))]),
        entry(vec![("summaries", entry(vec![]))]),
        stored(vec![Value::Null], &b),
        stored(vec![array(Vec::new(), &b)], &b),
        stored(vec![entry(vec![("text", Value::Text(text("t", &b)))])], &b),
        stored(vec![entry(vec![("text", Value::Text(text("t", &b))), ("chatMemos", Value::Text(text("a", &b)))])], &b),
    ];
    for value in stored_cases {
        assert!(matches!(run(config(&b), Some(value)), Err(StageError::Invalid(name)) if name == risunest_memory::record::UNREADABLE_RECORD));
    }
    // A summary text of another type reads as text and stays as stored.
    for (value, shown, kept) in [(Value::Number(12.5), "12.5", "12.5"), (Value::Undefined, "", "null"), (array(Vec::new(), &b), "", "[]")] {
        let entry = entry(vec![("text", value), ("chatMemos", array(vec![Value::Text(text("a", &b))], &b)), ("isImportant", Value::Bool(true))]);
        let log: Log = Arc::default();
        let mut stage = build(config(&b), Some(stored(vec![entry], &b)), false, &log);
        let mut input = history(&b);
        input.max_context_tokens = 1000.0;
        let Ok(Step::Done(output)) = stage.run(input, &b) else { panic!("{kept}") };
        assert!(output.chats.iter().any(|chat| chat.content.as_unicode().unwrap().contains(&format!("<Past Events Summary>\n{shown}\n</Past Events Summary>"))), "{shown}");
        let Some(Effect::ChatField { value, .. }) = output.effects.first() else { panic!() };
        let saved = json::stringify(value, &b).unwrap().unwrap();
        let saved = saved.as_unicode().unwrap();
        assert!(if kept == "null" { !saved.contains("\"text\":\"\"") } else { saved.contains(&format!("\"text\":{kept}")) }, "{saved}");
    }
    // A falsy record is no record.
    for value in [Value::Null, Value::Bool(false), Value::Number(0.0), Value::Text(text("", &b))] {
        let log: Log = Arc::default();
        let mut stage = build(config(&b), Some(value), false, &log);
        assert!(matches!(stage.run(history(&b), &b), Ok(Step::Done(output)) if output.error.is_none()));
    }
}

#[test]
fn prepared_history_deducts_only_the_prompt_prelude_and_keeps_the_saved_summary() {
    use risunest_memory::hypa_v3::HistoryWindowMemos;
    let b = budget();
    let mut metadata = HistoryWindowMemos::default();
    for (index, id) in ["covered", "c", "d", "e", "f"].into_iter().enumerate() {
        metadata.push(index, id.into());
    }
    let saved = stored(vec![summary(vec![Value::Null, Value::Text(text("covered", &b))], &b)], &b);
    assert_eq!(metadata.summary_boundary(&saved, false, 4.0, &b).unwrap(), Some((1, "covered")));
    let mut settings = config(&b);
    settings.recent_memory_ratio = 1.0;
    settings.similar_memory_ratio = 0.0;
    settings.prepared = Some(HypaV3PreparedHistory::Boundary {
        boundary_memo: text("covered", &b), effective_memos: vec![text("covered", &b)], history_start_index: 0,
    });
    let mut stage = build(settings, Some(saved), false, &Log::default());
    let mut input = history(&b);
    input.chats[1].role = Role::Assistant;
    input.chats[1].memo = None;
    input.max_context_tokens = 100.0;
    let Step::Done(output) = stage.run_with_history(input, OwnedVec::new(&b).unwrap(), 2, &b).unwrap() else { panic!("inline memory") };
    assert!(output.error.is_none());
    assert_eq!(output.current_tokens, 17.0); // 20 minus two prelude rows, plus the summary.
    assert_eq!(output.chats.iter().map(|row| String::from_utf16(&row.content.units().collect::<Vec<_>>()).unwrap()).collect::<Vec<_>>(),
        ["<Past Events Summary>\nStored.\n</Past Events Summary>", "c", "d", "e", "f"]);
}

#[test]
fn indexed_history_uses_absolute_rows_for_selection_and_enabled_ordinals_for_the_prompt() {
    use risunest_memory::hypa_v3::{EffectiveMemos, HistoryWindowMemos};
    #[derive(Debug)]
    struct Index { greeting: bool, floor: usize }
    impl EffectiveMemos for Index {
        fn first_enabled_position(&self, memo: &str) -> Option<(usize, usize)> {
            let ordinal = ["a", "covered", "c", "d", "e", "f"].iter().position(|&id| id == memo)?;
            Some((ordinal + 2, ordinal))
        }
        fn enabled_count(&self) -> usize { 6 }
        fn greeting(&self) -> bool { self.greeting }
        fn floor(&self) -> usize { self.floor }
    }

    let b = budget();
    let saved = stored(vec![
        summary(vec![Value::Null, Value::Text(text("covered", &b))], &b),
        summary(vec![Value::Text(text("gone", &b)), Value::Text(text("e", &b))], &b),
    ], &b);
    for reset in [Index { greeting: false, floor: 0 }, Index { greeting: true, floor: 2 }] {
        assert_eq!(HistoryWindowMemos::indexed_summary_boundary(&reset, &saved, false, 4.0, &b).unwrap(), None);
    }
    let index = Index { greeting: true, floor: 0 };
    assert_eq!(HistoryWindowMemos::indexed_plan(&index, Some(&saved), false, &b).unwrap(), Some(3));
    assert_eq!(HistoryWindowMemos::indexed_plan(&index, Some(&saved), true, &b).unwrap(), Some(6));
    assert_eq!(HistoryWindowMemos::indexed_summary_boundary(&index, &saved, true, 2.0, &b).unwrap(), None);
    let (start, id) = HistoryWindowMemos::indexed_summary_boundary(&index, &saved, false, 4.0, &b).unwrap().unwrap();
    assert_eq!((start, id.as_str()), (4, "covered"));
    let mut settings = config(&b);
    settings.recent_memory_ratio = 1.0;
    settings.similar_memory_ratio = 0.0;
    settings.prepared = Some(HypaV3PreparedHistory::Indexed {
        index: Arc::new(index), boundary_memo: Some(text(&id, &b)), history_start_index: 0,
    });
    let mut stage = build(settings, Some(saved), false, &Log::default());
    assert_eq!(stage.summary_boundary(), Some(2));
    let mut input = history(&b);
    input.chats[1].memo = None;
    input.max_context_tokens = 100.0;
    let Step::Done(output) = stage.run_with_history(input, OwnedVec::new(&b).unwrap(), 2, &b).unwrap() else { panic!("inline memory") };
    assert!(output.error.is_none());
    assert_eq!(output.chats.iter().map(|row| row.content.as_unicode().unwrap()).collect::<Vec<_>>(),
        ["<Past Events Summary>\nStored.\n</Past Events Summary>", "c", "d", "e", "f"]);

    let mut settings = config(&b);
    settings.prepared = Some(HypaV3PreparedHistory::Indexed {
        index: Arc::new(Index { greeting: true, floor: 0 }), boundary_memo: Some(text(&id, &b)), history_start_index: 2,
    });
    let stale = stored(vec![summary(vec![Value::Text(text("gone", &b))], &b)], &b);
    let mut stage = build(settings, Some(stale), true, &Log::default());
    let Ok(Step::Done(output)) = stage.run(history(&b), &b) else { panic!("stale index") };
    assert_eq!(output.error.as_ref().and_then(Text::as_unicode), Some("[HypaV3] Prepared history summary boundary became stale"));
    assert!(output.effects.is_empty());
}

#[test]
fn a_selected_boundary_gives_the_result_of_every_message() {
    use risunest_ir::history::{PreparedHistory, PreparedMeta};
    use risunest_memory::hypa_v3::EffectiveMemos;

    // The stored rows: an ID and whether the row is enabled.
    const ROWS: [(&str, bool); 9] = [("a", true), ("b", true), ("off", false), ("c", true), ("d", true), ("e", true), ("f", true), ("g", true), ("h", true)];
    #[derive(Debug)]
    struct Index;
    impl EffectiveMemos for Index {
        fn first_enabled_position(&self, memo: &str) -> Option<(usize, usize)> {
            let row = ROWS.iter().position(|&(id, enabled)| enabled && id == memo)?;
            Some((row, ROWS[..row].iter().filter(|(_, enabled)| *enabled).count()))
        }
        fn enabled_count(&self) -> usize { 8 }
        fn greeting(&self) -> bool { true }
    }
    /// The marker, the greeting and the enabled rows from `first` on. Only the marker was not charged.
    #[derive(Debug)]
    struct Pages(Vec<(Option<&'static str>, String, Option<u32>)>);
    impl Pages {
        fn from(first: usize) -> Self {
            let mut rows = vec![(Some("NewChat"), "[Start a new chat]".to_owned(), None), (None, "Greeting.".to_owned(), Some(4))];
            rows.extend(ROWS.iter().enumerate().filter(|(at, row)| *at >= first && row.1)
                .map(|(at, (id, _))| (Some(*id), format!("Message {id}."), Some(5 + at as u32))));
            Self(rows)
        }
        fn charged(&self) -> f64 { self.0.iter().map(|row| f64::from(row.2.unwrap_or(0))).sum() }
    }
    impl PreparedHistory for Pages {
        fn len(&self) -> usize { self.0.len() }
        fn meta(&self, i: usize, b: &Budget) -> Result<PreparedMeta, StageError> {
            Ok(PreparedMeta { role: Role::User, memo: self.0[i].0.map(|id| text(id, b)), raw_memo: None, first_count: self.0[i].2 })
        }
        fn row(&self, i: usize, b: &Budget) -> Result<PromptMessage, StageError> {
            let mut row = PromptMessage::new(Role::User, text(&self.0[i].1, b));
            row.memo = self.meta(i, b)?.memo;
            Ok(row)
        }
    }
    struct Asked(Arc<Mutex<Vec<String>>>);
    impl SummaryService for Asked {
        fn summarize(&mut self, input: Text, budget: &Budget) -> Result<Step<SummaryOutput>, StageError> {
            self.0.lock().unwrap().push(input.as_unicode().unwrap().to_owned());
            Ok(Step::Done(SummaryOutput::Success(text("S", budget))))
        }
        fn resume(&mut self, _: HostReply, _: &Budget) -> Result<Step<SummaryOutput>, StageError> { panic!("inline summary") }
    }

    let run = |tweak: fn(&mut HypaV3Config), summaries: &[&[Option<&str>]], max_context: f64, index: bool| {
        let b = budget();
        let mut settings = config(&b);
        tweak(&mut settings);
        let saved = (!summaries.is_empty()).then(|| stored(summaries.iter().map(|memos| summary(memos.iter()
            .map(|memo| memo.map_or(Value::Null, |memo| Value::Text(text(memo, &b)))).collect(), &b)).collect(), &b));
        let (log, asked) = (Log::default(), Arc::<Mutex<Vec<String>>>::default());
        let mut stage = HypaV3::new(settings, saved, Tokens { log: log.clone(), suspend: false, calls: 0, fail_on: None },
            Search { log, suspend: false, documents: Vec::new(), preparing: false }, Asked(asked.clone()), Tape::new(vec![0.25; 64]));
        if index { stage = stage.with_paged_index(Arc::new(Index)); }
        let start = stage.select_paged_boundary(&b).unwrap();
        let pages = Pages::from(start.unwrap_or_default());
        let tokens = 20.0 + pages.charged();
        let output = match stage.run_paged(Arc::new(pages), tokens, max_context, 2, &b) {
            Ok(Step::Done(output)) => output,
            other => panic!("inline memory: {other:?}"),
        };
        let chats = output.chats.iter().map(|row| (row.content.as_unicode().unwrap().to_owned(), row.memo.as_ref().map(|memo| memo.as_unicode().unwrap().to_owned())))
            .collect::<Vec<_>>();
        let effects = output.effects.iter().map(|effect| {
            let Effect::ChatField { value, .. } = effect else { panic!("summary record") };
            json::stringify(value, &b).unwrap().unwrap().as_unicode().unwrap().to_owned()
        }).collect::<Vec<_>>();
        let error = output.error.map(|error| error.as_unicode().unwrap().to_owned());
        let asked = std::mem::take(&mut *asked.lock().unwrap());
        // A failed run returns no messages, and the prompt does not read its tokens.
        ((error.is_none().then_some((chats, output.current_tokens)), error, effects, asked), start)
    };
    let standard: fn(&mut HypaV3Config) = |_| {};
    let covering: &[&[Option<&str>]] = &[&[None, Some("a"), Some("b")], &[Some("c")]];
    let stale: &[&[Option<&str>]] = &[&[Some("a"), Some("b")], &[Some("gone"), Some("c")]];
    let mut summarized = false;
    for (name, tweak, summaries, expected) in [
        ("no summary", standard, &[] as &[&[Option<&str>]], None),
        ("a summary", standard, covering, Some(4)),
        ("a stale summary", standard, stale, Some(2)),
        ("a stale summary that stays", |config| config.preserve_orphaned_memory = true, stale, Some(4)),
        ("only stale summaries", standard, &[&[Some("gone")]], None),
        ("a tail as long as the query", standard, &[&[Some("e"), Some("f")]], Some(7)),
        ("a shorter tail", standard, &[&[Some("f"), Some("g")]], None),
        ("a query of every message", |config| config.query_chat_count = 0.0, covering, None),
        ("the experimental mode", |config| {
            (config.use_experimental_impl, config.recent_memory_ratio, config.similar_memory_ratio) = (true, 1.0, 0.0);
        }, covering, None),
        ("skipped user messages", |config| config.do_not_summarize_user_message = true, covering, Some(4)),
    ] {
        for max_context in [20.0, 40.0, 60.0, 80.0, 100.0, 1000.0] {
            let (complete, unasked) = run(tweak, summaries, max_context, false);
            let (selected, start) = run(tweak, summaries, max_context, true);
            assert_eq!((unasked, start), (None, expected), "{name}");
            assert_eq!(selected, complete, "{name}, {max_context}");
            summarized |= start.is_some() && complete.1.is_none() && complete.3.iter().any(|input| input.contains("Message d."));
        }
    }
    assert!(summarized, "a selected tail is summarized further");
}

#[test]
fn experimental_window_keeps_offscreen_memos_and_resumes_after_the_last_surviving_summary() {
    let b = budget();
    let saved = stored(vec![
        summary(vec![Value::Text(text("earlier", &b)), Value::Text(text("b", &b))], &b),
        summary(vec![Value::Text(text("deleted", &b)), Value::Text(text("d", &b))], &b),
    ], &b);
    let mut settings = config(&b);
    settings.use_experimental_impl = true;
    settings.recent_memory_ratio = 1.0;
    settings.similar_memory_ratio = 0.0;
    settings.prepared = Some(HypaV3PreparedHistory::Window {
        effective_memos: ["earlier", "a", "b", "c", "d", "e", "f"].iter().map(|id| text(id, &b)).collect(),
        greeting: false,
    });
    let mut stage = build(settings, Some(saved), false, &Log::default());
    let mut input = history(&b);
    input.max_context_tokens = 100.0;
    let Step::Done(output) = stage.run_with_history(input, OwnedVec::new(&b).unwrap(), 0, &b).unwrap() else { panic!("inline memory") };
    assert!(output.error.is_none());
    assert_eq!(output.current_tokens, 17.0);
    assert_eq!(output.chats.iter().map(|row| row.content.as_unicode().unwrap()).collect::<Vec<_>>(),
        ["<Past Events Summary>\nStored.\n</Past Events Summary>", "c", "d", "e", "f"]);
    let [Effect::ChatField { value, .. }] = output.effects.as_slice() else { panic!("summary record") };
    let rows = value.get(b"summaries", &b).unwrap().unwrap().array().unwrap();
    assert_eq!(rows.len(), 1);
    assert!(matches!(rows[0].get(b"chatMemos", &b).unwrap().unwrap().array().unwrap(),
        [Value::Text(first), Value::Text(last)] if first.equals_ascii(b"earlier") && last.equals_ascii(b"b")));
}

#[test]
fn a_stale_prepared_boundary_returns_its_error_before_any_dependency_call() {
    let b = budget();
    let prepared = |boundary: &str| HypaV3PreparedHistory::Boundary { boundary_memo: text(boundary, &b),
        effective_memos: Vec::new(), history_start_index: 2 };
    for (memos, boundary) in [(vec![Value::Text(text("b", &b))], "a"), (Vec::new(), "a"), (vec![Value::Number(1.0)], "1")] {
        let log: Log = Arc::default();
        let mut config = config(&b);
        config.prepared = Some(prepared(boundary));
        config.preserve_orphaned_memory = true;
        let mut stage = build(config, Some(stored(vec![summary(memos, &b)], &b)), true, &log);
        let Ok(Step::Done(output)) = stage.run(history(&b), &b) else { panic!("stale boundary") };
        assert_eq!(output.error.as_ref().and_then(Text::as_unicode), Some("[HypaV3] Prepared history summary boundary became stale"));
        assert!(output.effects.is_empty() && log.lock().unwrap().is_empty());
    }
}

#[test]
fn paged_tail_charges_all_retained_message_vectors_until_handoff() {
    use risunest_ir::history::{PreparedHistory, PreparedMeta};

    #[derive(Debug)]
    struct Pages(usize);
    impl PreparedHistory for Pages {
        fn len(&self) -> usize { self.0 }
        fn meta(&self, _: usize, _: &Budget) -> Result<PreparedMeta, StageError> {
            Ok(PreparedMeta { role: Role::Assistant, memo: None, raw_memo: None, first_count: Some(1) })
        }
        fn row(&self, _: usize, b: &Budget) -> Result<PromptMessage, StageError> {
            let mut row = PromptMessage::new(Role::Assistant, text("answer", b));
            row.thoughts = Some((0..(80 << 10) / std::mem::size_of::<Text>()).map(|_| text("", b)).collect());
            Ok(row)
        }
    }

    for count in [1, 2] {
        let b = budget();
        let held = b.reserve_owned((16 << 20) - (128 << 10)).unwrap();
        let mut stage = build(config(&b), None, false, &Log::default());
        let result = stage.run_paged(Arc::new(Pages(count)), count as f64, 20.0, 0, &b);
        if count == 1 {
            let Ok(Step::Done(output)) = result else { panic!("one row should fit") };
            assert!(!output.chats.last().unwrap().thoughts.as_ref().unwrap().is_empty());
        } else {
            assert!(matches!(result, Err(StageError::Limit(_))));
        }
        drop(stage);
        drop(held);
        assert_eq!(b.owned_bytes(), Budget::context_bytes());
    }
}

#[test]
fn paged_summary_pins_typed_memos_and_keeps_the_paid_prefix_on_a_later_read_failure() {
    use risunest_ir::history::{PreparedHistory, PreparedMeta};

    #[derive(Debug)]
    struct Pages { paid: AtomicBool, fail_at: usize }
    impl PreparedHistory for Pages {
        fn len(&self) -> usize { 6 }
        fn meta(&self, i: usize, b: &Budget) -> Result<PreparedMeta, StageError> {
            if i < 2 && self.paid.load(Ordering::Relaxed) { return Err(StageError::Invalid("expired-page".into())); }
            Ok(PreparedMeta { role: Role::User, memo: Some(text(&i.to_string(), b)),
                raw_memo: (i == 0).then_some(Value::Number(0.0)), first_count: Some(3) })
        }
        fn row(&self, i: usize, b: &Budget) -> Result<PromptMessage, StageError> {
            if i == self.fail_at { return Err(StageError::Invalid("short-read".into())); }
            let mut row = PromptMessage::new(Role::User, text("message", b));
            row.memo = self.meta(i, b)?.memo;
            Ok(row)
        }
    }

    for fail_at in [2, 4] {
        let b = budget();
        let mut settings = config(&b);
        settings.similar_memory_ratio = 0.0;
        settings.recent_memory_ratio = 1.0;
        let mut stage = build(settings, None, true, &Log::default());
        let pages = Arc::new(Pages { paid: AtomicBool::new(false), fail_at });
        let mut step = stage.run_paged(pages.clone(), 20.0, 20.0, 0, &b).unwrap();
        let mut sent = 0;
        let output = loop {
            match step {
                Step::Done(output) => break output,
                Step::NeedsHost(request) => {
                    if matches!(request, HostRequest::Llm(_)) {
                        sent += 1;
                        pages.paid.store(true, Ordering::Relaxed);
                    }
                    step = stage.resume(reply(&request), &b).unwrap();
                }
            }
        };
        assert_eq!(output.error.unwrap().as_unicode(), Some("[HypaV3] short-read"));
        assert_eq!(sent, fail_at / 2);
        let [Effect::ChatField { value, .. }] = output.effects.as_slice() else { panic!("paid summaries") };
        let summaries = value.get(b"summaries", &b).unwrap().unwrap().array().unwrap();
        assert_eq!(summaries.len(), sent);
        assert!(matches!(summaries[0].get(b"chatMemos", &b).unwrap().unwrap().array().unwrap(),
            [Value::Number(0.0), Value::Text(memo)] if memo.equals_ascii(b"1")));
    }
}

#[test]
fn ordinary_history_keeps_typed_memos_in_summaries_and_boundary_lookup() {
    let b = budget();
    let log: Log = Arc::default();
    let settings = || {
        let mut settings = config(&b);
        settings.similar_memory_ratio = 0.0;
        settings.recent_memory_ratio = 1.0;
        settings
    };
    let memos = || {
        let mut memos = OwnedVec::new(&b).unwrap();
        memos.push((0, Value::Number(7.0))).unwrap();
        memos
    };
    let chats = || {
        let mut input = history(&b);
        input.chats[0].memo = Some(text("7", &b));
        input.chats[1].memo = Some(text("7", &b));
        input
    };
    let mut stage = build(settings(), None, false, &log);
    let Step::Done(output) = stage.run_with_memos(chats(), memos(), &b).unwrap() else { panic!("inline summary") };
    let [Effect::ChatField { value, .. }] = output.effects.as_slice() else { panic!("summary record") };
    let first = &value.get(b"summaries", &b).unwrap().unwrap().array().unwrap()[0];
    assert!(matches!(first.get(b"chatMemos", &b).unwrap().unwrap().array().unwrap(),
        [Value::Number(7.0), Value::Text(memo)] if memo.equals_ascii(b"7")));

    let existing = stored(vec![summary(vec![Value::Number(7.0)], &b)], &b);
    let mut stage = build(settings(), Some(existing), false, &log);
    let mut input = chats();
    input.current_tokens = 0.0;
    let Step::Done(output) = stage.run_with_memos(input, memos(), &b).unwrap() else { panic!("stored summary") };
    assert!(output.error.is_none());
    assert_eq!(output.chats[1].content.as_unicode(), Some("b"));
}
