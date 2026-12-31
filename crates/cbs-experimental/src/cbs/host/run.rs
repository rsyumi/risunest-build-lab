// One parse by the template engine over the captured records. The engine asks for texts, lists and variables as UTF-8 that
// can hold isolated surrogates; the records and the trigger scope hold UTF-16.
use super::*;
use super::super::processor::stage_error;
use rcbs::{BoolContext, CompatFlags, Error, JsStr, JsString, ListContext, Options, TextContext, VarRead, VarValue, VarWrites};
use risunest_ir::history::Projection;
use risunest_ir::rng::Rng;

// All text bytes one parse may evaluate, whatever the platform.
const EVALUATED_BYTES: u32 = 1 << 30;
// Tokens between two charges of the stage budget.
const CHARGED_TOKENS: usize = 64;
// The indexes of `Run::found`, above any message.
const FOUND: usize = usize::MAX / 2;

/// What `getChatVar` returns through a trigger scope: a local or pending write keeps a non-string as it was written.
pub(in crate::cbs) enum ChatVar {
    Text(Units),
    /// Its `!value`, and whether it is an object whose `var` is neither null nor undefined.
    Other { truthy: bool, holds_var: bool },
}

/// The variables of a trigger run, which its templates read and write in place of the chat's.
pub(in crate::cbs) trait Scope {
    fn get(&mut self, key: &[u16]) -> Result<ChatVar, String>;
    /// `Number(value)` of the value `get` reads, which only a function that adds to it converts; `None` when the
    /// conversion throws.
    fn number(&mut self, key: &[u16]) -> Result<Option<f64>, String>;
    /// `String(value)` of the value `get` reads; `None` when the conversion throws.
    fn text(&mut self, key: &[u16]) -> Result<Option<Units>, String>;
    fn set(&mut self, key: &[u16], value: Option<&[u16]>) -> Result<(), String>;
    fn trigger_id(&self) -> Option<Units>;
}

/// The `matcherArg` options of a call that no record holds.
#[derive(Clone, Copy)]
pub(in crate::cbs) struct Mode {
    pub visualize: bool,
    pub tokenize_accurate: bool,
}

struct Run<'a> {
    host: &'a mut Host,
    rng: &'a mut dyn Rng,
    scope: Option<&'a mut dyn Scope>,
    mode: Mode,
    budget: &'a StageBudget,
    // Why the run cannot go on. The engine stops before its next token.
    failure: Option<StageError>,
    tokens: usize,
    // The text the last call returned a reference to, unless one of the maps below holds it.
    answer: JsString,
    answer_charge: Option<Charge>,
    texts: HashMap<TextContext, Option<JsString>>,
    rows: HashMap<(ListContext, usize), JsString>,
    lists: HashMap<ListContext, Option<Vec<JsString>>>,
    // The asset names of the last module asked for, which the engine reads one at a time.
    module: Option<(Option<JsString>, Option<Vec<JsString>>)>,
    // The rows of the last prepared search.
    found: Vec<Arc<Row>>,
    // The run read the message count, which counts as a read only when a later one depends on it.
    counted: bool,
}

fn js(units: &[u16]) -> JsString {
    // ASCII, one byte a unit, needs no decoding.
    if units.iter().all(|&unit| unit < 128) {
        return String::from_utf8(units.iter().map(|&unit| unit as u8).collect()).expect("ASCII").into();
    }
    JsString::from_utf16(units)
}

fn local(data: &Data) -> Result<&LocalTime, String> { data.local_time.as_ref().ok_or_else(|| "local-time".into()) }

fn json_text(value: Option<&Json>) -> JsString {
    value.map_or_else(|| JsString::from("null"), |value| js(&json_string(value)))
}

impl Run<'_> {
    fn fail(&mut self, reason: impl Into<String>) {
        self.failure.get_or_insert_with(|| stage_error(reason.into()));
    }
    fn ok<T>(&mut self, result: Result<T, String>) -> Option<T> {
        result.map_err(|reason| self.fail(reason)).ok()
    }
    fn answer(&mut self, text: JsString) -> &JsStr {
        self.answer_charge = None;
        self.answer = text;
        &self.answer
    }

    // Context can express an absent value but not a failed read. Keep the error across the engine's fallback.
    fn checked<T, E: Into<StageError>>(&mut self, result: Result<T, E>) -> Option<T> {
        match result {
            Ok(value) => Some(value),
            Err(error) => {
                self.failure.get_or_insert_with(|| error.into());
                None
            }
        }
    }

    // One message a text names.
    fn read(&mut self, at: usize, projection: Projection) -> Option<Value> {
        if let Some(access) = self.access() { access.note(HistoryRead::Rows(at..at.saturating_add(1))); }
        self.stored(at, projection)
    }

    fn stored(&mut self, at: usize, projection: Projection) -> Option<Value> {
        let history = self.host.logical()?;
        if self.failure.is_some() || !(history.floor()..history.len()).contains(&at) { return None; }
        // A script may catch invalid matchers and thrown callbacks, but cannot recover a missing page.
        self.checked(history.row(at, projection, self.budget).map_err(|error| match error {
            StageError::Invalid(code) => StageError::History(code),
            other => other,
        }))
    }

    fn logical_text(&mut self, key: ListContext, at: usize) -> Option<&JsStr> {
        // The texts of a display share one budget, and each may read the whole chat.
        let budget = self.budget;
        let loaded = if self.access().is_some() { budget.uncounted(|| self.load_text(key, at)) } else { self.load_text(key, at) };
        loaded.map(|()| &*self.answer)
    }

    fn load_text(&mut self, key: ListContext, at: usize) -> Option<()> {
        // A list visits the whole chat. Only the current answer has to survive until the next callback.
        self.answer = JsString::new();
        self.answer_charge = None;
        let text = if key == ListContext::Messages {
            let mut row = self.read(at, Projection::Full)?;
            let Value::Object(fields) = &mut row else { self.answer = "{}".into(); return Some(()); };
            for (name, value) in fields.as_mut_slice() {
                if name.units().next() == Some(0) { *value = Value::Undefined; }
            }
            self.checked(risunest_ir::json::stringify(&row, self.budget))??
        } else {
            let field = if key == ListContext::MessageRoles { "role" } else { "data" };
            match self.read(at, Projection::Field(field))? {
                Value::Text(text) => text,
                value => self.checked(value.stored_text(self.budget))??,
            }
        };
        self.checked(self.budget.work(text.len_units()))?;
        let bytes = text.as_unicode().map_or_else(|| text.len_units().saturating_mul(3), str::len);
        self.answer_charge = Some(self.checked(self.budget.reserve_owned(bytes))?);
        self.answer = match text.as_unicode() {
            Some(value) => JsString::from(value),
            None => {
                let mut value = JsString::with_capacity(bytes);
                value.extend(text.units());
                value
            }
        };
        Some(())
    }

    // None once the run has failed.
    fn data(&self) -> Option<Arc<Data>> { self.failure.is_none().then(|| self.host.data.clone()) }
    fn access(&self) -> Option<Arc<Access>> { self.host.call.access.clone() }
    fn note_count(&mut self) {
        if !std::mem::take(&mut self.counted) { return; }
        if let Some(access) = self.access() { access.note(HistoryRead::Count); }
    }

    // The absolute index of the first row the history holds.
    fn start(&self, data: &Data) -> usize {
        if let Some(history) = self.host.logical() { return history.floor(); }
        if self.access().is_some_and(|access| access.absolute) { 0 } else { window_start(data.character.as_ref()) }
    }
    fn row<T>(&mut self, at: usize, read: impl FnOnce(&Row) -> Option<T>) -> Option<T> {
        if at >= FOUND { return read(self.found.get(at - FOUND)?); }
        let data = self.data()?;
        let loaded = at as f64 - self.start(&data) as f64;
        let access = self.access();
        let row = history_row(access.as_deref(), data.character.as_ref(), loaded);
        read(self.ok(row)??)
    }
    fn row_text(&mut self, key: ListContext, at: usize) -> Option<&JsStr> {
        if self.host.logical().is_some() { return self.logical_text(key, at); }
        if !self.rows.contains_key(&(key, at)) {
            let text = self.row(at, |row| match key {
                ListContext::MessageTexts => match &row.data {
                    Json::Str(text) => Some(js(text)),
                    data => stored_text(Some(data)).map(|text| js(&text)),
                },
                ListContext::MessageRoles => row.role.as_deref().map(js),
                _ => Some(js(&json_object(&row.fields))),
            })?;
            if at >= FOUND { return Some(self.answer(text)); }
            self.rows.insert((key, at), text);
        }
        self.rows.get(&(key, at)).map(|text| &**text)
    }

    fn list(&mut self, key: ListContext) -> Option<&Vec<JsString>> {
        if !self.lists.contains_key(&key) {
            let list = self.read_list(key);
            self.lists.insert(key, list);
        }
        self.lists.get(&key)?.as_ref()
    }
    fn read_list(&mut self, key: ListContext) -> Option<Vec<JsString>> {
        let data = self.data()?;
        let written = self.host.written.clone();
        let character = data.character.as_ref();
        let texts = |lore: &Lore, written: Option<&Vec<Option<Json>>>| -> Result<Vec<JsString>, String> {
            Ok(match (lore, written) {
                (_, Some(entries)) | (Lore::Loaded(entries), None) => entries.iter().map(|entry| json_text(entry.as_ref())).collect(),
                (Lore::Stored(reader), None) => {
                    let mut texts = Vec::new();
                    reader.read(&mut |entry| {
                        texts.push(json_text(defined(entry).as_ref()));
                        true
                    }).map_err(reason)?;
                    texts
                }
            })
        };
        let list = match key {
            ListContext::Emotions => return self.names(character?.emotion_images.as_ref()?, |_| Ok(true)),
            ListContext::Assets => return self.names(character?.additional_assets.as_ref()?, |_| Ok(true)),
            ListContext::Displays => {
                let character = character?;
                let Some(assets) = character.additional_assets.as_ref().filter(|_| character.prebuilt_asset_command) else {
                    return Some(Vec::new());
                };
                let excludes = character.prebuilt_asset_exclude.as_deref().unwrap_or_default();
                return self.names(assets, |entry| {
                    let path = element(entry, 1)?;
                    Ok(!excludes.iter().any(|exclude| same_value_zero(exclude, &path)))
                });
            }
            ListContext::CharLorebooks => texts(&character?.global_lore, written.global_lore.as_ref().map(|written| &written.0)),
            ListContext::ChatLorebooks => texts(&character?.local_lore, written.local_lore.as_ref().map(|written| &written.0)),
            ListContext::ModuleLorebooks =>
                data.module_lorebooks.iter().map(|lore| texts(lore, None)).collect::<Result<Vec<_>, _>>().map(|lists| lists.concat()),
            _ => return None,
        };
        self.ok(list)
    }
    // `entries.filter(shown).map(f => f[0])`; None is the TypeError of an entry that is null.
    fn names(&mut self, entries: &Assets, shown: impl Fn(&Json) -> Result<bool, ()>) -> Option<Vec<JsString>> {
        let mut names = Vec::new();
        let mut take = |entry: &Json| -> Result<(), ()> {
            if shown(entry)? {
                names.push(match element(entry, 0)? {
                    Some(Json::Str(name)) => js(&name),
                    other => json_text(other.as_ref()),
                });
            }
            Ok(())
        };
        let taken = match entries {
            Assets::Loaded(entries) => Ok(entries.iter().try_for_each(take)),
            Assets::Stored(reader) => {
                let mut taken = Ok(());
                reader.read(&mut |entry| {
                    taken = take(&json(entry));
                    taken.is_ok()
                }).map_err(reason).map(|()| taken)
            }
        };
        self.ok(taken)?.ok()?;
        Some(names)
    }
    fn module_assets(&mut self, name: Option<&JsStr>) -> Option<&[JsString]> {
        let data = self.data()?;
        if !self.module.as_ref().is_some_and(|(held, _)| held.as_deref() == name) {
            let names = find_module(&data, name).and_then(|module| self.names(module.assets.as_ref()?, |_| Ok(true)));
            self.module = Some((name.map(JsStr::to_owned), names));
        }
        self.module.as_ref()?.1.as_deref()
    }

    fn read_text(&mut self, key: TextContext) -> Option<JsString> {
        use TextContext as T;
        if key == T::UserName { return Some(js(&self.host.user)); }
        let data = self.data()?;
        let declined = match key {
            T::ScreenWidth => "screenwidth",
            T::ScreenHeight => "screenheight",
            T::Version | T::Platform | T::HostLanguage | T::BrowserLanguage | T::ModelFullName | T::ModelShortName | T::ModelInternalId
                | T::ModelFormat | T::ModelProvider | T::ModelTokenizer => "metadata",
            _ => "",
        };
        if self.host.declined.contains(&declined) {
            self.fail(format!("declined:{declined}"));
            return None;
        }
        let written = self.host.written.clone();
        let flags = self.host.flags.clone();
        let character = data.character.as_ref();
        let text = |text: &Option<Units>| text.as_deref().map(js);
        let number = |value: f64| Some(js(&number_string(value)));
        match key {
            T::Persona => Some(js(written.persona_prompt.as_ref().map_or(&data.persona_prompt, |written| &written.0))),
            T::CharName if flags.consistant_char => Some(JsString::from("botname")),
            T::CharName => match character {
                Some(character) if character.nickname.is_empty() => Some(js(written.name.as_ref().map_or(&character.name, |written| &written.0))),
                Some(character) => Some(js(&character.nickname)),
                None => text(&flags.chara_name).or(self.mode.tokenize_accurate.then(|| JsString::from("bot"))),
            },
            // With the missing chat ID below, the text the hash picks are seeded with.
            T::CharId => character.map(|character| js(&character.hash_word)),
            T::Personality => text(&character?.personality),
            T::Description => match &written.description {
                Some(written) => text(&written.0),
                None => text(&character?.description),
            },
            T::Scenario => text(&character?.scenario),
            T::ExampleMsg => text(&character?.example_message),
            T::AuthorNote => {
                let note = self.host.note.clone();
                let own = note.as_deref().map(|note| &note.text).or(character.map(|character| &character.note));
                own.into_iter().chain(&data.author_notes).find(|note| !note.is_empty()).map(|note| js(note))
            }
            T::CurrentRole => text(&flags.chat_role),
            T::DefaultRole => text(&flags.role),
            T::Greeting => greeting(character?, written.first_message.as_ref().map(|written| &written.0)).map(|text| js(text)),
            T::GreetingIndex => number(character?.first_message_index),
            T::MainPrompt => text(&data.main_prompt),
            T::Jailbreak => text(&data.jailbreak),
            T::GlobalNote => text(&data.global_note),
            T::TriggerId => match &self.scope {
                Some(scope) => text(&scope.trigger_id()),
                None => {
                    let call = &self.host.call;
                    text(if call.current_time.is_some() { &call.trigger_id } else { &data.trigger_id })
                }
            },
            T::Version => Some(js(&data.platform.app_version)),
            T::Platform => Some(JsString::from(if data.platform.tauri { "local" } else { "web" })),
            T::HostLanguage => text(&data.language),
            T::BrowserLanguage => Some(js(&data.platform.browser_language)),
            T::ScreenWidth => number(data.viewport.0.into()),
            T::ScreenHeight => number(data.viewport.1.into()),
            T::MaxContext => number(data.max_context),
            T::MainModel => text(&data.model),
            T::AuxModel => text(&data.sub_model),
            T::ModelFullName => self.model(&data, "modelname"),
            T::ModelShortName => self.model(&data, "modelshortname"),
            T::ModelInternalId => self.model(&data, "modelinternalid"),
            T::ModelFormat => self.model(&data, "modelformat"),
            T::ModelProvider => self.model(&data, "modelprovider"),
            T::ModelTokenizer => self.model(&data, "modeltokenizer"),
            _ => None,
        }
    }
    fn model(&mut self, data: &Data, key: &str) -> Option<JsString> {
        let text = model_metadata(data.model_info.as_ref(), key);
        self.ok(text)?.map(|text| js(&text))
    }

    // `toLocaleDateString()` or `toLocaleTimeString()`.
    fn locale_text(&mut self, time: f64, date: bool) -> &JsStr {
        let Some(data) = self.data() else { return JsStr::from_str("") };
        let shown = self.host.message_locale.as_ref().filter(|(timestamp, ..)| *timestamp == time)
            .map(|(_, shown_date, shown_time)| js(if date { shown_date } else { shown_time }));
        let text = match shown {
            Some(text) => text,
            None => {
                let text = local(&data).and_then(|local| local_time::locale_string(&local.zone,
                    if date { local.date_format.as_ref() } else { local.time_format.as_ref() }, time));
                self.ok(text).map_or_else(JsString::new, |text| js(&text))
            }
        };
        self.answer(text)
    }

    // The value the trigger scope holds, for what the reader does with it.
    fn scoped_var(&mut self, key: &[u16], read: VarRead) -> VarValue<'_> {
        let scope = self.scope.as_deref_mut().expect("a trigger scope");
        let value = scope.get(key);
        let Some(value) = self.ok(value) else { return VarValue::Missing };
        let (truthy, holds_var) = match value {
            ChatVar::Text(text) => return VarValue::Text(self.answer(js(&text))),
            ChatVar::Other { truthy, holds_var } => (truthy, holds_var),
        };
        let text = match read {
            // The parser keeps the tag for a falsy result. A truthy one is read as `{text, var}`: reading the forced return
            // of a missing `var` throws, and a `var` that holds a value has no native form.
            VarRead::Output if holds_var => {
                self.fail("matcher-result-var");
                return VarValue::Missing;
            }
            VarRead::Output => return if truthy { VarValue::Throw } else { VarValue::KeepTag },
            // No text equals a value of another type. An isolated surrogate equals none a template can write.
            VarRead::Compare => js(&[0xd800]),
            VarRead::Truth => JsString::from(if truthy { "1" } else { "" }),
            // `parseFloat(value)` in a calculation.
            VarRead::Text => {
                let text = self.scope.as_deref_mut().expect("a trigger scope").text(key);
                match self.ok(text).flatten() {
                    Some(text) => js(&text),
                    None => return VarValue::KeepTag,
                }
            }
            VarRead::Number => {
                let number = self.scope.as_deref_mut().expect("a trigger scope").number(key);
                match self.ok(number).flatten() {
                    Some(number) => js(&number_string(number)),
                    None => return VarValue::KeepTag,
                }
            }
        };
        VarValue::Text(self.answer(text))
    }
}

fn find_module<'a>(data: &'a Data, name: Option<&JsStr>) -> Option<&'a Module> {
    let name = name.map(JsStr::to_utf16);
    data.modules.iter().find(|module| namespace_is(module, name.as_ref()))
}

impl rcbs::Context for Run<'_> {
    fn get_text(&mut self, key: TextContext) -> Option<&JsStr> {
        if self.failure.is_some() { return None; }
        if !self.texts.contains_key(&key) {
            let text = self.read_text(key);
            self.texts.insert(key, text);
        }
        self.texts.get(&key)?.as_deref()
    }

    fn get_bool(&mut self, key: BoolContext) -> bool {
        let Some(data) = self.data() else { return false };
        match key {
            BoolContext::IsGroup | BoolContext::NoCharacter => data.character.is_none(),
            BoolContext::IsGreeting => self.host.flags.first_message,
            BoolContext::JailbreakOn => data.jailbreak_toggle,
            // Anthropic and AnthropicLegacy models report the hasPrefill flag; other models a 'claude' id.
            BoolContext::CanPrefill => {
                let Some(info) = &data.model_info else {
                    self.fail("model-info");
                    return false;
                };
                let is = |value: &Value, number: f64| matches!(value, Value::Number(n) if *n == number);
                match (member(info, "format"), member(info, "flags")) {
                    (Some(format), Some(Value::Array(flags))) if is(format, 2.0) || is(format, 3.0) => flags.as_slice().iter().any(|flag| is(flag, 4.0)),
                    (Some(format), _) if is(format, 2.0) || is(format, 3.0) => false,
                    _ => data.model.as_ref().is_some_and(|model| model.starts_with(&units("claude"))),
                }
            }
            // The parser registers `isMobile` as false on every platform.
            BoolContext::IsMobile => false,
            _ => false,
        }
    }

    fn get_list_item(&mut self, key: ListContext, at: usize) -> Option<&JsStr> {
        self.note_count();
        match key {
            ListContext::Messages | ListContext::MessageTexts | ListContext::MessageRoles => self.row_text(key, at),
            key => self.list(key)?.get(at).map(|text| &**text),
        }
    }

    fn get_list_len(&mut self, key: ListContext) -> Option<usize> {
        match key {
            ListContext::Messages | ListContext::MessageTexts | ListContext::MessageRoles => {
                let data = self.data()?;
                if let Some(history) = self.host.logical() {
                    let length = history.len();
                    self.counted = self.access().is_some();
                    return Some(length);
                }
                match self.access() {
                    Some(access) => {
                        self.counted = true;
                        Some(access.length + self.start(&data))
                    }
                    None => data.character.as_ref().map(|character| character.rows.len() + self.start(&data)),
                }
            }
            key => self.list(key).map(Vec::len),
        }
    }

    fn set_chat_var(&mut self, key: &JsStr, value: Option<&JsStr>) {
        if self.failure.is_some() { return; }
        let (key, value) = (key.to_utf16(), value.map(JsStr::to_utf16));
        if let Some(scope) = self.scope.as_deref_mut() {
            let set = scope.set(&key, value.as_deref());
            self.ok(set);
            return;
        }
        let written = write(self.host, key, value, self.budget).map_err(reason);
        self.ok(written);
    }

    fn get_chat_var(&mut self, key: &JsStr) -> Option<&JsStr> {
        match self.read_chat_var(key, VarRead::Text) {
            VarValue::Text(text) => Some(text),
            _ => None,
        }
    }

    fn read_chat_var(&mut self, key: &JsStr, read: VarRead) -> VarValue<'_> {
        if self.failure.is_some() { return VarValue::Missing; }
        let key = key.to_utf16();
        if self.scope.is_some() { return self.scoped_var(&key, read); }
        match self.host.chat_var(&key).map(js) {
            Some(text) => VarValue::Text(self.answer(text)),
            None => VarValue::Missing,
        }
    }

    fn get_global_var(&mut self, key: &JsStr) -> Option<&JsStr> {
        if self.failure.is_some() { return None; }
        if let Some(observe) = &self.host.variable_observer { observe(None); }
        let text = js(self.host.global_var(&key.to_utf16())?);
        Some(self.answer(text))
    }

    fn get_curr_index(&mut self) -> Option<usize> { usize::try_from(self.host.index).ok() }

    // A loaded window numbers its rows from its start, and the row before it reads as no message.
    fn get_history_index(&mut self) -> Option<usize> {
        let index = self.get_curr_index()?;
        if self.access().is_some_and(|access| access.absolute) { return Some(index); }
        let data = self.data()?;
        (index + 1 != self.start(&data)).then_some(index)
    }

    fn get_last_msg(&mut self, role: &JsStr, end: usize) -> Option<usize> {
        if end >= FOUND { return (end + 1 - FOUND < self.found.len()).then_some(end + 1); }
        let data = self.data()?;
        // A search back from the current message does not depend on the count.
        if self.host.index >= 0 { self.counted = false; } else { self.note_count(); }
        let start = self.start(&data);
        let role = role.to_utf16();
        let access = self.access();
        if let Some(length) = self.host.logical().map(|history| history.len()) {
            let mut found = None;
            for at in (start..end.min(length)).rev() {
                let value = self.stored(at, Projection::Field("role"))?;
                if matches!(value, Value::Text(text) if text.units().eq(role.iter().copied())) {
                    found = Some(at);
                    break;
                }
            }
            // A message before the one it finds does not change the answer.
            if let Some(access) = access.filter(|_| end > 0) { access.note(HistoryRead::Rows(found.unwrap_or(0)..end)); }
            return found;
        }
        let rows = match &access {
            Some(access) => {
                if end == 0 { return None; }
                access.note(HistoryRead::Rows(0..end));
                if let Some(found) = [1, 2].iter().find_map(|&count| access.searches.get(&(role.clone(), end as i64, count))) {
                    self.found = found.clone();
                    return (!found.is_empty()).then_some(FOUND);
                }
                let Some(complete) = &access.complete else {
                    self.fail("history-unprepared");
                    return None;
                };
                &complete[..]
            }
            None => &data.character.as_ref()?.rows[..],
        };
        let end = end.saturating_sub(start).min(rows.len());
        rows[..end].iter().rposition(|row| row.role.as_ref() == Some(&role)).map(|at| at + start)
    }

    fn get_msg_time(&mut self, at: usize) -> Option<Option<f64>> {
        if self.host.logical().is_some() {
            let time = self.read(at, Projection::Field("time"))?;
            return self.checked(time.stored_number(self.budget));
        }
        self.row(at, |row| Some(row.time))
    }

    // A prepared history searches back from its end where the loaded chat has no such message and throws.
    fn clamps_search(&mut self) -> bool { self.host.call.access.is_some() }

    fn push_msg_time(&mut self, at: usize, out: &mut JsString) -> Option<()> {
        if self.host.logical().is_some() {
            let time = self.read(at, Projection::Field("time"))?;
            if matches!(time, Value::Null | Value::Undefined) {
                out.push_str("0");
            } else {
                let text = match time.to_text(self.budget) {
                    Err(risunest_ir::Error::Type { .. }) => return None,
                    result => self.checked(result)?,
                };
                out.extend(text.units());
            }
            return Some(());
        }
        let text = self.row(at, |row| {
            let time = row.fields.iter().find(|(name, _)| name.iter().copied().eq("time".encode_utf16()));
            match time {
                None | Some((_, Json::Null)) => Some(units("0")),
                Some((_, time)) => js_string(time),
            }
        })?;
        out.push_str(&js(&text));
        Some(())
    }

    fn first_loaded(&mut self) -> usize {
        let Some(data) = self.data() else { return 0 };
        if let Some(access) = self.access() {
            // Only the functions that read every message ask for the first one.
            self.counted = false;
            access.note(HistoryRead::All);
            if access.source.is_none() && access.complete.is_none() { self.fail("history-unprepared"); }
        }
        self.start(&data)
    }

    fn is_module_enabled(&mut self, name: Option<&JsStr>) -> bool { self.data().is_some_and(|data| find_module(&data, name).is_some()) }

    fn get_module_asset(&mut self, name: Option<&JsStr>, at: usize) -> Option<&JsStr> {
        self.module_assets(name)?.get(at).map(|name| &**name)
    }
    fn get_module_asset_len(&mut self, name: Option<&JsStr>) -> Option<usize> { self.module_assets(name).map(<[JsString]>::len) }

    fn to_locale_time(&mut self, time: f64) -> &JsStr { self.locale_text(time, false) }
    fn to_locale_date(&mut self, time: f64) -> &JsStr { self.locale_text(time, true) }

    fn utc_offset(&mut self, time: f64) -> f64 {
        let Some(data) = self.data() else { return 0.0 };
        let offset = local(&data).and_then(|local| local_time::nearest_offset(&local.zone, time).ok_or_else(|| "local-time".into()));
        self.ok(offset).unwrap_or_default()
    }

    fn now(&mut self) -> f64 {
        self.host.call.current_time.unwrap_or_else(|| self.host.clock.now_ms())
    }

    fn random(&mut self) -> f64 {
        if self.failure.is_some() { return 0.0; }
        self.host.draws += 1;
        let drawn = self.rng.random().map_err(budget_reason);
        self.ok(drawn).unwrap_or_default()
    }

    fn stopped(&mut self) -> bool {
        self.note_count();
        self.tokens += 1;
        if self.failure.is_none() {
            // One tag can take a second, so a cancellation is looked for at every token.
            let charge_due = self.tokens % CHARGED_TOKENS == 0;
            let going = if charge_due { charge(self.budget, CHARGED_TOKENS) } else { self.budget.check().map_err(budget_reason) };
            self.ok(going);
        }
        self.failure.is_some()
    }
}

// A failed bulk charge spends nothing, so the work already done is charged up to the limit.
fn charge(budget: &StageBudget, work: usize) -> Result<(), String> {
    let charged = budget.work(work);
    if matches!(charged, Err(risunest_ir::Error::Limit("work"))) {
        for _ in 0..work { if budget.work(1).is_err() { break; } }
    }
    charged.map_err(budget_reason)
}
fn budget_reason(error: risunest_ir::Error) -> String { reason(error.into()) }

/// `risuChatParser(source, matcherArg)`. An error keeps the writes made so far, which `finish` takes back.
pub(in crate::cbs) fn render(host: &mut Host, source: &JsStr, mode: Mode, rng: &mut dyn Rng, scope: Option<&mut dyn Scope>,
    budget: &StageBudget) -> Result<JsString, StageError> {
    let Flags { rm_var, run_var, .. } = host.flags;
    // Without a selected chat the write throws inside the matcher, which keeps the tag.
    let applies = run_var && (host.has_character() || scope.is_some());
    let var_writes = if rm_var { VarWrites::Strip } else if applies { VarWrites::Apply } else { VarWrites::Keep };
    // A variable named like an `Object.prototype` member reads as missing, and an element that is not a string keeps its
    // text. The parser throws or shows the member's source in those cases.
    let mut compat = CompatFlags::COMPAT;
    compat.leak_proto = false;
    compat.element_throw = false;
    // A UTF-16 unit takes at most three bytes.
    let text = u32::try_from(budget.limits().max_text_units.saturating_mul(3)).unwrap_or(u32::MAX);
    let options = Options {
        budget: rcbs::Budget { alloc: EVALUATED_BYTES, text, ..rcbs::Budget::default() },
        compat,
        var_writes,
        deterministic: mode.tokenize_accurate,
        visualize: mode.visualize,
    };
    // Shortens the borrow, which the trait object would otherwise keep for the caller's lifetime.
    let scope = scope.map(|scope| -> &mut dyn Scope { scope });
    let mut run = Run {
        host, rng, scope, mode, budget, failure: None, tokens: 0, answer: JsString::new(), answer_charge: None,
        texts: HashMap::new(), rows: HashMap::new(),
        lists: HashMap::new(), module: None, found: Vec::new(), counted: false,
    };
    let rendered = rcbs::render(source, &options, &mut run).map(std::borrow::Cow::into_owned);
    run.note_count();
    let Run { failure, tokens, .. } = run;
    let charged = charge(budget, tokens % CHARGED_TOKENS + 1);
    // Declined calls must still stop on exhaustion. A failed read keeps its own diagnostic.
    if matches!(failure, None | Some(StageError::Unsupported(_))) { charged.map_err(stage_error)?; }
    if let Some(error) = failure { return Err(error); }
    rendered.map_err(|error| stage_error(match error {
        Error::Throw => "invalid:matcher-result".into(),
        Error::AllocBudget { .. } => "output-limit".into(),
        _ => "budget".into(),
    }))
}
