use crate::jsimpl::{self, JsStr, JsString};

pub(crate) const STACK_LIMIT_TEXT: &str = "ERROR: Call stack limit reached";
pub(crate) const RISU_STACK_LIMIT: u8 = 20;
pub(crate) const RISU_SCOPE_LIMIT: usize = 511;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Budget {
	pub depth: u32,
	pub alloc: u32,
	/// Longest single text in bytes.
	pub text: u32,
}

impl Default for Budget {
	fn default() -> Self {
		Self { depth: 10_000, alloc: 64 << 20, text: u32::MAX }
	}
}

#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CompatFlags {
	pub stack_limit: bool,
	pub scope_limit: bool,
	pub eager_when: bool,
	pub eager_call: bool,
	pub leak_funcs: bool,
	pub leak_proto: bool,
	pub render_throw: bool,
	pub drop_visualize: bool,
	pub div_timestamp: bool,
	pub element_throw: bool,
}

impl CompatFlags {
	pub const PANPKA: Self = Self {
		stack_limit: false,
		scope_limit: false,
		eager_when: false,
		eager_call: false,
		leak_funcs: false,
		leak_proto: false,
		render_throw: false,
		drop_visualize: false,
		div_timestamp: false,
		element_throw: false,
	};
	pub const COMPAT: Self = Self {
		stack_limit: true,
		scope_limit: true,
		eager_when: true,
		eager_call: true,
		leak_funcs: true,
		leak_proto: true,
		render_throw: true,
		drop_visualize: true,
		div_timestamp: true,
		element_throw: true,
	};
}

impl Default for CompatFlags {
	fn default() -> Self {
		Self::PANPKA
	}
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum VarWrites {
	#[default]
	Keep, // leave the tag, no write
	Strip, // drop the tag, no write
	Apply, // drop the tag, write
}

#[derive(Debug, Clone, Default)]
pub struct Options {
	pub budget: Budget,
	pub compat: CompatFlags,
	pub var_writes: VarWrites,
	pub deterministic: bool,
	pub visualize: bool,
}

pub trait Context {
	fn get_text(&mut self, key: TextContext) -> Option<&JsStr>;

	fn get_bool(&mut self, key: BoolContext) -> bool;

	fn get_list_item(&mut self, key: ListContext, at: usize) -> Option<&JsStr>;

	fn get_list_len(&mut self, key: ListContext) -> Option<usize>;

	fn set_chat_var(&mut self, key: &JsStr, value: Option<&JsStr>);

	fn get_chat_var(&mut self, key: &JsStr) -> Option<&JsStr>;

	fn get_global_var(&mut self, key: &JsStr) -> Option<&JsStr>;

	fn get_curr_index(&mut self) -> Option<usize>;

	fn get_last_msg(&mut self, role: &JsStr, end: usize) -> Option<usize>;

	fn get_msg_time(&mut self, at: usize) -> Option<Option<f64>>;

	fn is_module_enabled(&mut self, name: Option<&JsStr>) -> bool;

	fn get_module_asset(&mut self, name: Option<&JsStr>, at: usize) -> Option<&JsStr>;

	fn get_module_asset_len(&mut self, name: Option<&JsStr>) -> Option<usize>;

	fn to_locale_time(&mut self, time: f64) -> &JsStr;

	fn to_locale_date(&mut self, time: f64) -> &JsStr;

	fn utc_offset(&mut self, time: f64) -> f64;

	fn now(&mut self) -> f64;

	fn random(&mut self) -> f64;

	/// Polled between tokens: `true` ends the run with `Error::Stopped`.
	fn stopped(&mut self) -> bool {
		false
	}

	/// Index of the first loaded message. Lists leave out the earlier ones.
	fn first_loaded(&mut self) -> usize {
		0
	}

	/// The message `previouscharchat` and `previoususerchat` search back from. `None` reads
	/// as no current message.
	fn get_history_index(&mut self) -> Option<usize> {
		self.get_curr_index()
	}

	/// Whether a search back from past the last message starts at that message. If not,
	/// it throws as Risu's does, and the tag stays.
	fn clamps_search(&mut self) -> bool {
		false
	}

	/// Appends the time of a message as `messageunixtimearray` lists it, for a stored
	/// time that may not be a number. `None` is a throw.
	fn push_msg_time(&mut self, at: usize, out: &mut JsString) -> Option<()> {
		jsimpl::push_number(out, self.get_msg_time(at)?.unwrap_or(0.0));
		Some(())
	}

	/// A chat variable whose stored value may not be a string.
	fn read_chat_var(&mut self, key: &JsStr, _: VarRead) -> VarValue<'_> {
		self.get_chat_var(key).map_or(VarValue::Missing, VarValue::Text)
	}
}

/// What a reader does with a chat variable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VarRead {
	Output,
	Compare,
	Number,
	Truth,
	Text,
}

#[derive(Debug, Clone, Copy)]
pub enum VarValue<'a> {
	Text(&'a JsStr),
	Missing,
	KeepTag,
	Throw,
}

impl<'a> VarValue<'a> {
	pub(crate) fn text(self) -> &'a JsStr {
		match self {
			Self::Text(text) => text,
			_ => JsStr::from_str("null"),
		}
	}
}

#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TextContext {
	UserName,
	Persona,
	CharName,
	CharId,
	Personality,
	Description,
	Scenario,
	ExampleMsg,
	ChatId,
	AuthorNote,
	CurrentRole,
	DefaultRole,
	Greeting,
	GreetingIndex,
	MainPrompt,
	Jailbreak,
	GlobalNote,
	TriggerId,
	Version,
	Platform,
	HostLanguage,
	BrowserLanguage,
	ScreenWidth,
	ScreenHeight,
	MaxContext,
	ModelFullName,
	ModelShortName,
	ModelInternalId,
	MainModel,
	AuxModel,
	ModelFormat,
	ModelProvider,
	ModelTokenizer,
}

#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BoolContext {
	IsGroup,
	IsGreeting,
	JailbreakOn,
	CanPrefill,
	IsCharGroup,
	IsMobile,
	/// No character is selected: tags that read its chat answer empty.
	NoCharacter,
}

#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ListContext {
	Messages,
	MessageTexts,
	MessageRoles,
	Emotions,
	Displays,
	Assets,
	CharLorebooks,
	ChatLorebooks,
	ModuleLorebooks,
}
