//! Replays the committed TypeScript observations (`tests/fixtures/rust-core/providers/web-llm`), which
//! `benchmarks/rust-core-oracles/providers-web-llm.oracle.test.ts` records from the real `requestChatDataMain` with the
//! page's model runner replaced.

use super::{project, PREVIEW_RESULT};
use crate::catalog::{model_tokenizer, Source};
use crate::common::js::tests::budget;
use crate::common::reformat::reformat;
use crate::common::replay_kit::{message, parse, same_hash, t, to_value, Jv};
use crate::text_completion::{testkit::s, unstringlize_chat};
use risunest_ir::{chat::Role, Value};

const CASES: &[u8] = include_bytes!("../../../../../tests/fixtures/rust-core/providers/web-llm/requests.cases.json");
const EXPECTED: &[u8] = include_bytes!("../../../../../tests/fixtures/rust-core/providers/web-llm/requests.expected.json");

struct Settings(Vec<(String, Value)>);
impl Source for Settings {
    fn get(&self, name: &str) -> Option<&Value> { self.0.iter().rev().find(|(key, _)| key == name).map(|(_, value)| value) }
    fn default(&self, _: &str) -> Option<&Value> { None }
}

fn role(role: Role) -> &'static str {
    match role { Role::System => "system", Role::User => "user", Role::Assistant => "assistant", Role::Function => "function" }
}

#[test]
fn a_page_run_model_gets_the_typescript_settings_and_its_reply_the_typescript_cleanup() {
    let b = budget();
    let (fixture, expected) = (parse(CASES, &b), parse(EXPECTED, &b));
    same_hash(CASES, &expected);
    let (character, user) = (t("Aria", &b), t("Mina", &b));
    let cases = fixture.need("cases").list();
    assert_eq!(cases.len(), expected.need("cases").list().len());
    for (entry, record) in cases.iter().zip(expected.need("cases").list()) {
        let id = entry.need("id").string();
        assert_eq!(record.need("id").string(), id);
        let result = record.need("result");
        let mut fields: Vec<_> = fixture.need("baseDb").entries().iter().chain(entry.get("db").map_or(&[][..], Jv::entries))
            .map(|(name, value)| (name.clone(), to_value(value, &b))).collect();
        let model = entry.need("model").text(&b);
        fields.push(("aiModel".into(), Value::Text(model.copy(&b).unwrap())));
        let projected = project(&Settings(fields), &b).unwrap_or_else(|error| panic!("{id}: {error:?}"));

        let run = &result.need("runs").list()[0];
        assert_eq!(s(&projected.repository), run.need("model").string(), "{id}");
        let config = projected.generation_config(entry.get("temperature").map(Jv::num), entry.get("maxTokens").map(Jv::num), &b).unwrap();
        assert_eq!(format!("{:?}", parse(s(&config).as_bytes(), &b)), format!("{:?}", run.need("config")), "{id}");

        let formated = reformat(fixture.need("messages").list().iter().map(|item| message(item, &b)).collect(),
            &projected.flags, &projected.system_replacement(), &b).unwrap();
        let shape: String = formated.iter().map(|message| format!("<|im_start|>{}\n{}<|im_end|>\n", role(message.role), s(&message.content))).collect();
        assert_eq!(format!("{shape}<|im_start|>assistant\n"), run.need("prompt").string(), "{id}");

        let reply = match entry.get("reply") { None => "The hall is dark.".to_owned(), Some(Jv::Null) => String::new(), Some(reply) => reply.string() };
        let cleaned = unstringlize_chat(&t(&reply, &b), &formated, &character, &user, &b).unwrap();
        assert_eq!(s(&cleaned), result.need("outcome").need("result").string(), "{id}");
        assert_eq!(PREVIEW_RESULT, result.need("preview").need("result").string(), "{id}");
        // `encode` hands the page the text and the id after its prefix.
        assert_eq!(model_tokenizer(&model), Some(12), "{id}");
        assert_eq!(s(&model)[5..], result.need("counts").list()[0].need("model").string(), "{id}");
    }
}
