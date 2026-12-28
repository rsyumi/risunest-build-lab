//! The V3 provider argument, built from the active preset before the page calls the registered provider.
use crate::{
    catalog::Source,
    common::{params::apply_parameters, reformat::{reformat, SystemReplacement}, settings::SamplingSettings, BuildError},
    stored::Reader,
};
use risunest_ir::{chat::{PromptMessage, Role}, provider::LlmFlag, Budget, Error, OwnedVec, Text, Value};

pub const FIELDS: &[&str] = &[
    "aiModel", "currentPluginProvider", "enableCustomFlags", "customFlags", "maxResponse", "requestRetrys",
    "temperature", "top_k", "repetition_penalty", "min_p", "top_p", "frequencyPenalty", "PresensePenalty",
    "seperateParametersEnabled", "seperateParametersByModel", "seperateParameters", "systemContentReplacement",
    "systemRoleReplacement",
];

const PARAMETERS: [&str; 7] = ["frequency_penalty", "min_p", "presence_penalty", "repetition_penalty", "top_k", "top_p", "temperature"];

pub struct Projected {
    pub ai_model: Text,
    pub current_provider: Text,
    pub retry_count: u32,
    mode: &'static str,
    flags: Vec<LlmFlag>,
    sampling: SamplingSettings,
    max_tokens: f64,
    system_content: Option<Text>,
    system_role: Option<Role>,
}

impl Projected {
    pub fn capture(source: &dyn Source, flags: Vec<LlmFlag>, budget: &Budget) -> Result<Self, Error> {
        let reader = Reader { source, budget };
        Ok(Self {
            ai_model: reader.text("aiModel")?,
            current_provider: reader.text("currentPluginProvider")?,
            retry_count: reader.number("requestRetrys", 2.0)? as u32,
            max_tokens: reader.number("maxResponse", 500.0)?,
            system_content: reader.optional_text("systemContentReplacement")?,
            system_role: reader.role("systemRoleReplacement")?,
            sampling: reader.sampling_settings()?,
            mode: "model",
            flags,
        })
    }

    pub fn with_mode(mut self, mode: &'static str) -> Self {
        self.mode = mode;
        self
    }

    /// Heap storage outside the IR budget.
    pub fn retained_bytes(&self) -> usize { self.flags.capacity() * std::mem::size_of::<LlmFlag>() }

    pub fn first_system_only(&self) -> bool { crate::common::reformat::first_system_only(&self.flags) }

    pub fn argument(&self, messages: Vec<PromptMessage>, budget: &Budget) -> Result<Value, BuildError> {
        let replacement = SystemReplacement { content: self.system_content.as_ref(), role: self.system_role };
        let messages = reformat(messages, &self.flags, &replacement, budget)?;
        let mut prompt = OwnedVec::new(budget)?;
        for message in messages { prompt.push(message.to_value(budget)?)?; }
        let text = |value| Text::from_str(value, budget);
        let mode = text(self.mode)?;
        let names = PARAMETERS.iter().map(|name| text(name)).collect::<Result<Vec<_>, _>>()?;
        // The provider wrapper catches only the throw inside requestPlugin, after reformatting.
        let parameters = apply_parameters(&names, &self.sampling, &mode, &self.ai_model, budget).map_err(|error| match error {
            BuildError::Thrown(message) => BuildError::Fail(message),
            error => error,
        })?;
        let mut argument = Value::Object(OwnedVec::new(budget)?);
        argument.define(text("prompt_chat")?, Value::Array(prompt), budget)?;
        argument.define(text("mode")?, Value::Text(mode), budget)?;
        argument.define(text("bias")?, Value::Array(OwnedVec::new(budget)?), budget)?;
        argument.define(text("max_tokens")?, Value::Number(self.max_tokens), budget)?;
        for (name, value) in parameters { argument.define(name, value, budget)?; }
        Ok(argument)
    }
}
