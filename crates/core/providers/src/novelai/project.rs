//! Stored database values for a NovelAI request of the stock `novelai` and `novelai_kayra` models or of a
//! custom model in that format.

use super::{BuildError, NovelAiInputs, NovelAiSettings};
use crate::catalog::Source;
use crate::common::reformat::SystemReplacement;
use crate::stored::{self, Reader};
use risunest_ir::chat::Role;
use risunest_ir::provider::{LlmFormat, ModelDescriptor};
use risunest_ir::{Budget, Error, Text, Value};

/// The database fields [`project`] and [`catalog::describe`] read, by their TS names.
pub const FIELDS: &[&str] = &[
    "aiModel", "enableCustomFlags", "customFlags", "novelai", "NAIsettings", "NAIadventure", "NAIappendName", "maxResponse",
    "temperature", "additionalParams", "applyAdditionalParamsToAll", "systemContentReplacement", "systemRoleReplacement",
];

pub struct Projected {
    pub descriptor: ModelDescriptor,
    /// `targ.aiModel`, which picks the model and the URL.
    pub ai_model: Text,
    pub settings: NovelAiSettings,
    /// `getGenerationModelString(aiModel)`, the model name a generation records.
    pub label: Text,
    /// Whether `db.novelai.token` is a stored value rather than the `undefined` or `null` the header spells out.
    stored_token: bool,
    custom_url: Option<Text>,
    max_tokens: f64,
    temperature: f64,
    system_content: Option<Text>,
    system_role: Option<Role>,
}

impl Projected {
    pub fn model_copy(&self, budget: &Budget) -> Result<ModelDescriptor, Error> {
        let model = &self.descriptor;
        Ok(ModelDescriptor {
            id: model.id.copy(budget)?,
            internal_id: model.internal_id.as_ref().map(|id| id.copy(budget)).transpose()?,
            format: model.format,
            flags: model.flags.clone(),
            parameters: model.parameters.iter().map(|name| name.copy(budget)).collect::<Result<_, _>>()?,
            endpoint: None,
        })
    }

    /// The caller supplies token sequences for any bias text after prompt evaluation.
    pub fn inputs<'a>(&'a self, char_name: &'a Text, user_name: &'a Text) -> NovelAiInputs<'a> {
        NovelAiInputs {
            ai_model: &self.ai_model, key: None, custom_url: self.custom_url.as_ref(), max_tokens: self.max_tokens, temperature: self.temperature, bias_tokens: &[],
            char_name, user_name, continued: false, settings: &self.settings,
        }
    }

    pub fn system_replacement(&self) -> SystemReplacement<'_> {
        SystemReplacement { content: self.system_content.as_ref(), role: self.system_role }
    }

    /// The stored credential the `Authorization` header carries, if any.
    pub fn credential(&self) -> Option<&Text> { self.stored_token.then_some(&self.settings.token) }
}

impl std::fmt::Debug for Projected {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("Projected")
            .field("descriptor", &self.descriptor)
            .field("ai_model", &self.ai_model)
            .field("settings", &self.settings)
            .field("label", &self.label)
            .field("max_tokens", &self.max_tokens)
            .finish_non_exhaustive()
    }
}

/// `db.novelai.token` as `"Bearer " + token` spells it: a nullish `db.novelai` loads as an empty token, and a token
/// that is absent reads `undefined` and a null one `null`.
fn token(value: Option<&Value>, budget: &Budget) -> Result<(Text, bool), Error> {
    match value {
        None | Some(Value::Undefined | Value::Null) => Ok((Text::from_str("", budget)?, false)),
        Some(Value::Object(_)) => {
            let token = stored::named(value, "token");
            match stored::text(token, budget)? {
                Some(token) => Ok((token, true)),
                None => Ok((Text::from_str(if matches!(token, Some(Value::Null)) { "null" } else { "undefined" }, budget)?, false)),
            }
        }
        Some(_) => Ok((Text::from_str("undefined", budget)?, false)),
    }
}

/// Projects the stored settings onto a main-model NovelAI request. A model of another format declines as `format`, and a stored
/// separator or starter that is not text as `nai-settings-text`, which `stringlizeNAIChat` throws for.
pub fn project(source: &dyn Source, budget: &Budget) -> Result<Projected, BuildError> {
    let reader = Reader { source, budget };
    let ai_model = reader.text("aiModel")?;
    let (descriptor, custom) = reader.text_model(&ai_model, &[LlmFormat::NovelAI])?;
    let nai_settings = stored::copy(reader.get("NAIsettings").unwrap_or(&Value::Undefined), 0, budget)?;
    for name in ["seperator", "starter"] {
        if !matches!(stored::named(Some(&nai_settings), name), Some(Value::Text(_))) { return Err(BuildError::Unsupported("nai-settings-text")); }
    }
    let (token, stored_token, custom_url) = match custom {
        Some(custom) => (custom.key, true, custom.url),
        None => { let (token, stored) = token(reader.get("novelai"), budget)?; (token, stored, None) }
    };
    let additional_params = reader.additional_parameters(&ai_model)?;
    Ok(Projected {
        descriptor,
        settings: NovelAiSettings {
            token, nai_settings, adventure: reader.flag("NAIadventure"), append_name: reader.flag("NAIappendName"), additional_params,
        },
        label: ai_model.copy(budget)?,
        stored_token,
        custom_url,
        max_tokens: reader.number("maxResponse", 500.0)?,
        temperature: reader.number("temperature", f64::NAN)? / 100.0,
        system_content: reader.optional_text("systemContentReplacement")?.filter(|text| text.len_units() != 0),
        system_role: reader.role("systemRoleReplacement")?,
        ai_model,
    })
}

#[cfg(test)]
mod tests {
    use super::{project, FIELDS};
    use crate::catalog::Source;
    use crate::common::js::tests::budget;
    use crate::common::reformat::reformat;
    use crate::common::replay_kit::{message, parse, same_hash, t, to_value, Db};
    use crate::common::BuildError;
    use crate::novelai::build_request;
    use crate::text_completion::testkit::{assert_request, s};
    use risunest_ir::provider::ProviderCall;
    use risunest_ir::Value;

    const CASES: &[u8] = include_bytes!("../../../../../tests/fixtures/rust-core/providers/novelai/requests.cases.json");
    const EXPECTED: &[u8] = include_bytes!("../../../../../tests/fixtures/rust-core/providers/novelai/requests.expected.json");

    struct Stored(Vec<(&'static str, Value)>);

    impl Source for Stored {
        fn get(&self, name: &str) -> Option<&Value> { self.0.iter().find(|(key, _)| *key == name).map(|(_, value)| value) }
        fn default(&self, _: &str) -> Option<&Value> { None }
    }

    // The projection reads the stored settings of each ordinary main-model case and builds the request TS sent.
    #[test]
    fn projected_stored_settings_build_the_typescript_requests() {
        let b = budget();
        let fixture = parse(CASES, &b);
        let expected = parse(EXPECTED, &b);
        same_hash(CASES, &expected);
        let (mut sent, mut declined) = (0, 0);
        for (entry, record) in fixture.need("cases").list().iter().zip(expected.need("cases").list()) {
            let id = entry.need("id").string();
            // This projection replay has no caller arguments, tokenizer or custom provider.
            if ["maxTokens", "continue", "biasString", "customModels"].iter().any(|field| entry.has(field))
                || entry.need("model").string() == "reverse_proxy" { continue; }
            let db = Db::new(&fixture, entry);
            let mut fields: Vec<(&'static str, Value)> = FIELDS.iter().filter(|name| **name != "aiModel")
                .filter_map(|&name| db.get(name).map(|value| (name, to_value(value, &b)))).collect();
            fields.push(("aiModel", to_value(entry.need("model"), &b)));
            let projected = match project(&Stored(fields), &b) {
                Err(BuildError::Unsupported(found)) => {
                    assert_eq!(Some(found.to_owned()), entry.get("declines").map(|name| name.string()), "{id}");
                    declined += 1;
                    continue;
                }
                Err(other) => panic!("{id}: {other:?}"),
                Ok(projected) => projected,
            };
            assert_eq!(s(&projected.label), entry.need("model").string(), "{id}");
            let result = record.need("result");
            let names = result.need("names");
            let (char_name, user_name) = (names.need("char").text(&b), names.need("user").text(&b));
            let formated = entry.need("messages").list().iter().map(|item| message(item, &b)).collect();
            let formated = reformat(formated, &projected.descriptor.flags, &projected.system_replacement(), &b).unwrap();
            let call = ProviderCall { model: projected.model_copy(&b).unwrap(), messages: formated, sampling: Vec::new(), bias: Vec::new(), tools: Vec::new(), schema: None, stream: false, mode: t("model", &b) };
            let built = build_request(&call, &projected.inputs(&char_name, &user_name), &b).unwrap_or_else(|error| panic!("{id}: {error:?}"));
            assert_request(&id, &built.spec, &result.need("requests").list()[0]);
            sent += 1;
        }
        assert_eq!((sent, declined), (24, 1));
    }

    #[test]
    fn the_token_is_spelled_as_the_header_reads_it_and_only_a_stored_one_is_a_credential() {
        let b = budget();
        let object = |token: Option<Value>| {
            let mut entries = risunest_ir::OwnedVec::new(&b).unwrap();
            if let Some(token) = token { entries.push((t("token", &b), token)).unwrap(); }
            Value::Object(entries)
        };
        let text = |value: &str| Value::Text(t(value, &b));
        let settings = |separator: Value| {
            let mut entries = risunest_ir::OwnedVec::new(&b).unwrap();
            entries.push((t("seperator", &b), separator)).unwrap();
            entries.push((t("starter", &b), text(""))).unwrap();
            Value::Object(entries)
        };
        for (stored, header, credential) in [
            (None, "Bearer ", None),
            (Some(object(Some(text("synthetic-novelai-token")))), "Bearer synthetic-novelai-token", Some("synthetic-novelai-token")),
            (Some(object(None)), "Bearer undefined", None),
            (Some(object(Some(Value::Null))), "Bearer null", None),
            (Some(text("not-an-object")), "Bearer undefined", None),
        ] {
            let mut fields = vec![("aiModel", text("novelai")), ("NAIsettings", settings(text("")))];
            if let Some(stored) = stored { fields.push(("novelai", stored)); }
            let projected = project(&Stored(fields), &b).unwrap();
            assert_eq!(projected.credential().map(s).as_deref(), credential, "{header}");
            assert!(!format!("{projected:?}").contains("synthetic-novelai-token"));
            let call = ProviderCall { model: projected.model_copy(&b).unwrap(), messages: Vec::new(), sampling: Vec::new(), bias: Vec::new(), tools: Vec::new(), schema: None, stream: false, mode: t("model", &b) };
            let (name, user) = (t("Aria", &b), t("Mina", &b));
            let built = build_request(&call, &projected.inputs(&name, &user), &b).unwrap();
            assert_eq!(built.spec.headers, [("Content-Type".to_owned(), "application/json".to_owned()), ("Authorization".to_owned(), header.to_owned())]);
        }
        for model in ["reverse_proxy", "novelai_clio", "echo_model", "instructgpt35"] {
            assert!(matches!(project(&Stored(vec![("aiModel", text(model))]), &b), Err(BuildError::Unsupported("format"))), "{model}");
        }
        let numbered = settings(Value::Number(5.0));
        assert!(matches!(project(&Stored(vec![("aiModel", text("novelai")), ("NAIsettings", numbered)]), &b), Err(BuildError::Unsupported("nai-settings-text"))));
    }
}
