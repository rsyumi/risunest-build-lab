mod array;
mod chat;
mod history;
mod host;
mod ops;
mod prompt;
mod random;
mod text;
mod time;
mod vars;

pub(super) use history::item as history_item;
pub(super) use vars::Vars;

use crate::input::{Context, Options};
use crate::jsimpl::{self, JsStr, JsString};

pub(super) fn eval<'a>(
	opt: &Options,
	visualize: bool,
	ctx: &'a mut dyn Context,
	left: &mut usize,
	vars: &'a mut Vars,
	tag: &JsStr,
	out: &mut JsString,
) -> Option<Eval<'a>> {
	let limit = *left;
	if let Some(expr) = tag.strip_prefix("? ") {
		return ops::calc(ctx, Some(expr));
	}
	let (name, mut args) = Args::from(tag);
	match Builtin::resolve(name)? {
		Builtin::User => vars::user(ctx),
		Builtin::Char => vars::char(ctx),
		Builtin::Tempvar => vars::gettempvar(opt, vars, args, out),
		Builtin::SetTempvar => vars::settempvar(opt, vars, args, out),
		Builtin::Return => vars::ret(args, out),
		Builtin::GetVar => vars::getvar(ctx, args),
		Builtin::GetGlobalVar => vars::getglobalvar(opt, ctx, args, out),
		Builtin::SetVar => vars::setvar(opt, ctx, args),
		Builtin::AddVar => vars::addvar(opt, ctx, args, out),
		Builtin::SetDefaultVar => vars::setdefaultvar(opt, ctx, args),
		Builtin::PreviousCharChat => chat::previouscharchat(ctx),
		Builtin::PreviousUserChat => chat::previoususerchat(ctx),
		Builtin::LastMessage => chat::lastmessage(ctx),
		Builtin::LastMessageId => chat::lastmessageid(ctx),
		Builtin::PreviousChatLog => chat::previouschatlog(ctx, args),
		Builtin::ChatIndex => chat::chatindex(ctx),
		Builtin::FirstMsgIndex => chat::firstmsgindex(ctx),
		Builtin::Role => chat::role(ctx, out),
		Builtin::IsFirstMsg => chat::isfirstmsg(ctx),
		Builtin::MessageUnixTimeArray => chat::messageunixtimearray(ctx, limit, out),
		Builtin::History => history::history(ctx, left, args, out),
		Builtin::UserHistory => history::start(ctx, Some("user"), out),
		Builtin::CharHistory => history::start(ctx, Some("char"), out),
		Builtin::Personality => prompt::personality(ctx),
		Builtin::Description => prompt::description(ctx),
		Builtin::Scenario => prompt::scenario(ctx),
		Builtin::ExampleDialogue => prompt::exampledialogue(ctx),
		Builtin::Persona => prompt::persona(ctx),
		Builtin::MainPrompt => prompt::mainprompt(ctx),
		Builtin::Jb => prompt::jb(ctx),
		Builtin::GlobalNote => prompt::globalnote(ctx),
		Builtin::AuthorNote => prompt::authornote(ctx),
		Builtin::Range => array::range(limit, args, out),
		Builtin::MakeArray => array::makearray(limit, args, out),
		Builtin::ArrayLength => array::arraylength(args),
		Builtin::ArrayElement => array::arrayelement(limit, args, out),
		Builtin::Join => array::join(limit, args, out),
		Builtin::Spread => array::spread(limit, args, out),
		Builtin::All => array::all(args),
		Builtin::Any => array::any(args),
		Builtin::Split => array::split(limit, args, out),
		Builtin::Filter => array::filter(limit, args, out),
		Builtin::ArrayPush => array::arraypush(limit, args, out),
		Builtin::ArrayPop => array::arraypop(limit, args, out),
		Builtin::ArrayShift => array::arrayshift(limit, args, out),
		Builtin::ArraySplice => array::arraysplice(limit, args, out),
		Builtin::ArrayAssert => array::arrayassert(limit, args, out),
		Builtin::Crypt => text::crypt(args, out),
		Builtin::Xor => text::xor(args, out),
		Builtin::XorDecrypt => text::xordecrypt(args, out),
		Builtin::Hash => text::hash(args, out),
		Builtin::IsError => text::iserror(args),
		Builtin::HiddenKey => text::constant(""),
		Builtin::Tex => text::tex(args, out),
		Builtin::Ruby => text::ruby(args, out),
		Builtin::Codeblock => text::codeblock(args, out),
		Builtin::Button => text::button(args, out),
		Builtin::Risu => text::risu(args, out),
		Builtin::Comment => text::comment(visualize, args, out),
		Builtin::File => text::file(visualize, args, out),
		Builtin::Sum => array::sum(args),
		Builtin::Min => array::min(args),
		Builtin::Max => array::max(args),
		Builtin::Average => array::average(args),
		Builtin::MakeDict => array::makedict(limit, args, out),
		Builtin::DictElement => array::dictelement(limit, args, out),
		Builtin::ObjectAssert => array::objectassert(limit, args, out),
		Builtin::Element => array::element(opt, limit, args, out),
		Builtin::Calc => ops::calc(ctx, args.next()),
		Builtin::Floor => ops::floor(args),
		Builtin::Round => ops::round(args),
		Builtin::Ceil => ops::ceil(args),
		Builtin::Abs => ops::abs(args),
		Builtin::Remaind => ops::remaind(args),
		Builtin::Pow => ops::pow(args),
		Builtin::FixNum => ops::fixnum(args, out),
		Builtin::ToNumber => ops::tonumber(args, out),
		Builtin::FromHex => ops::fromhex(args),
		Builtin::ToHex => ops::tohex(args, out),
		Builtin::Equal => ops::equal(args),
		Builtin::NotEqual => ops::notequal(args),
		Builtin::Greater => ops::greater(args),
		Builtin::Less => ops::less(args),
		Builtin::GreaterEqual => ops::greaterequal(args),
		Builtin::LessEqual => ops::lessequal(args),
		Builtin::And => ops::and(args),
		Builtin::Or => ops::or(args),
		Builtin::Not => ops::not(args),
		Builtin::StartsWith => text::startswith(args),
		Builtin::EndsWith => text::endswith(args),
		Builtin::Contains => text::contains(args),
		Builtin::Replace => text::replace(limit, args, out),
		Builtin::Trim => text::trim(args, out),
		Builtin::Length => text::length(args),
		Builtin::Lower => text::lower(args, out),
		Builtin::Upper => text::upper(args, out),
		Builtin::Capitalize => text::capitalize(args, out),
		Builtin::Reverse => text::reverse(args, out),
		Builtin::UnicodeEncode => text::unicodeencode(args),
		Builtin::UnicodeDecode => text::unicodedecode(args, out),
		Builtin::UnicodeDecodeHex => text::unicodedecodehex(args, out),
		Builtin::Blank => text::constant(""),
		Builtin::Br => text::constant("\n"),
		Builtin::Cbr => text::cbr(limit, args, out),
		Builtin::Decbo => text::constant("\u{E9B8}"),
		Builtin::Decbc => text::constant("\u{E9B9}"),
		Builtin::Bo => text::constant("\u{E9B8}\u{E9B8}"),
		Builtin::Bc => text::constant("\u{E9B9}\u{E9B9}"),
		Builtin::Debo => text::constant("\u{E9BA}"),
		Builtin::Debc => text::constant("\u{E9BB}"),
		Builtin::Deabo => text::constant("\u{E9BC}"),
		Builtin::Deabc => text::constant("\u{E9BD}"),
		Builtin::Dec => text::constant("\u{E9BE}"),
		Builtin::Des => text::constant("\u{E9BF}"),
		Builtin::Random => random::random(opt, ctx, limit, args, out),
		Builtin::Pick => random::pick(opt, ctx, limit, args, out),
		Builtin::Roll => random::roll(ctx, left, args),
		Builtin::RollP => random::rollp(ctx, left, args),
		Builtin::RandInt => random::randint(ctx, args),
		Builtin::Dice => random::dice(ctx, left, args),
		Builtin::UnixTime => time::unixtime(ctx, out),
		Builtin::Time => time::time(opt, ctx, args, out),
		Builtin::Date => time::date(opt, ctx, args, out),
		Builtin::IsoTime => time::isotime(ctx, out),
		Builtin::IsoDate => time::isodate(ctx, out),
		Builtin::IdleDuration => time::idleduration(opt, ctx, out),
		Builtin::MessageIdleDuration => time::messageidleduration(opt, ctx, out),
		Builtin::MessageTime => time::messagetime(opt, ctx),
		Builtin::MessageDate => time::messagedate(opt, ctx),
		Builtin::TriggerId => host::trigger_id(ctx),
		Builtin::Model => host::model(ctx),
		Builtin::AxModel => host::axmodel(ctx),
		Builtin::JbToggled => host::jbtoggled(ctx),
		Builtin::MaxContext => host::maxcontext(ctx),
		Builtin::PrefillSupported => host::prefillsupported(ctx),
		Builtin::ScreenWidth => host::screenwidth(ctx),
		Builtin::ScreenHeight => host::screenheight(ctx),
		Builtin::Metadata => host::metadata(ctx, args, out),
		Builtin::EmotionList => host::emotionlist(ctx, limit, out),
		Builtin::AssetList => host::assetlist(ctx, limit, out),
		Builtin::CharDisplayAsset => host::chardisplayasset(ctx, limit, out),
		Builtin::ModuleEnabled => host::moduleenabled(ctx, args),
		Builtin::ModuleAssetList => host::moduleassetlist(ctx, limit, args, out),
		Builtin::Lorebook => host::lorebook(ctx, limit, out),
		Builtin::Bkspc => Some(Eval::Bkspc),
		Builtin::Erase => Some(Eval::Erase),
	}
}

pub(super) enum Eval<'a> {
	Borrowed(&'a JsStr),
	Scratch,
	Num(f64),
	Render(Option<&'a JsStr>),
	History,
	Return,
	Bkspc,
	Erase,
	Over,
	Throw,
}

impl<'a> Eval<'a> {
	fn borrowed(s: &'a JsStr) -> Self {
		Self::Borrowed(s)
	}
}

impl Eval<'static> {
	fn bool(b: bool) -> Self {
		Self::Borrowed(JsStr::from_str(if b { "1" } else { "0" }))
	}

	fn num(x: f64) -> Self {
		Self::Num(x)
	}
}

#[derive(Clone)]
struct Args<'a> {
	source: &'a JsStr,
	wide: bool, // wide ? `::` : `:`
	at: u32,
}

impl<'a> Iterator for Args<'a> {
	type Item = &'a JsStr;

	fn next(&mut self) -> Option<&'a JsStr> {
		if self.at == Self::DONE {
			return None;
		}
		let rest = &self.source[self.at as usize..];
		let sep = if self.wide { "::" } else { ":" };
		match rest.split_once(sep) {
			Some((arg, _)) => {
				self.at += (arg.len() + sep.len()) as u32;
				Some(arg)
			}
			None => {
				self.at = Self::DONE;
				Some(rest)
			}
		}
	}
}

impl<'a> Args<'a> {
	const DONE: u32 = u32::MAX;

	fn from(source: &'a JsStr) -> (&'a JsStr, Self) {
		let Some(colon) = source.find(":") else {
			return (source, Self { source, wide: false, at: Self::DONE });
		};
		let wide = source[colon + 1..].starts_with(":");
		let at = (colon + 1 + usize::from(wide)) as u32;
		(&source[..colon], Self { source, wide, at })
	}

	fn source(&self) -> &'a JsStr {
		self.source
	}

	fn remaining(&self) -> usize {
		if self.at == Self::DONE { 0 } else { self.source.len() - self.at as usize }
	}

	fn next_str(&mut self) -> &'a JsStr {
		self.next().unwrap_or(JsStr::from_str("undefined"))
	}

	fn next_num(&mut self) -> f64 {
		self.next().map_or(f64::NAN, jsimpl::to_number)
	}
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Builtin {
	User,
	Char,
	Tempvar,
	SetTempvar,
	Return,
	GetVar,
	GetGlobalVar,
	SetVar,
	AddVar,
	SetDefaultVar,
	PreviousCharChat,
	PreviousUserChat,
	LastMessage,
	LastMessageId,
	PreviousChatLog,
	ChatIndex,
	FirstMsgIndex,
	Role,
	IsFirstMsg,
	MessageUnixTimeArray,
	History,
	UserHistory,
	CharHistory,
	Personality,
	Description,
	Scenario,
	ExampleDialogue,
	Persona,
	MainPrompt,
	Jb,
	GlobalNote,
	AuthorNote,
	Range,
	MakeArray,
	ArrayLength,
	ArrayElement,
	Join,
	Spread,
	All,
	Any,
	Split,
	Filter,
	ArrayPush,
	ArrayPop,
	ArrayShift,
	ArraySplice,
	ArrayAssert,
	Crypt,
	Xor,
	XorDecrypt,
	Hash,
	IsError,
	HiddenKey,
	Tex,
	Ruby,
	Codeblock,
	Button,
	Risu,
	Comment,
	File,
	Sum,
	Min,
	Max,
	Average,
	MakeDict,
	DictElement,
	ObjectAssert,
	Element,
	Calc,
	Floor,
	Round,
	Ceil,
	Abs,
	Remaind,
	Pow,
	FixNum,
	ToNumber,
	FromHex,
	ToHex,
	Equal,
	NotEqual,
	Greater,
	Less,
	GreaterEqual,
	LessEqual,
	And,
	Or,
	Not,
	StartsWith,
	EndsWith,
	Contains,
	Replace,
	Trim,
	Length,
	Lower,
	Upper,
	Capitalize,
	Reverse,
	UnicodeEncode,
	UnicodeDecode,
	UnicodeDecodeHex,
	Blank,
	Br,
	Cbr,
	Decbo,
	Decbc,
	Bo,
	Bc,
	Debo,
	Debc,
	Deabo,
	Deabc,
	Dec,
	Des,
	Random,
	Pick,
	Roll,
	RollP,
	RandInt,
	Dice,
	UnixTime,
	Time,
	Date,
	IsoTime,
	IsoDate,
	IdleDuration,
	MessageIdleDuration,
	MessageTime,
	MessageDate,
	TriggerId,
	Model,
	AxModel,
	JbToggled,
	MaxContext,
	PrefillSupported,
	ScreenWidth,
	ScreenHeight,
	Metadata,
	EmotionList,
	AssetList,
	CharDisplayAsset,
	ModuleEnabled,
	ModuleAssetList,
	Lorebook,
	Bkspc,
	Erase,
}

impl Builtin {
	fn resolve(name: &JsStr) -> Option<Self> {
		if let Some(found) = Self::exact(name.as_bytes()) {
			return Some(found);
		}
		let text = name.as_str()?;
		if text.bytes().all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9')) {
			return None;
		}
		let keep = |&c: &char| {
			!matches!(c, '_' | '-')
				&& !u16::try_from(c as u32).is_ok_and(jsimpl::is_whitespace)
		};
		let lower = name.to_lowercase();
		let name: String = lower.to_string_lossy().chars().filter(keep).collect();
		Self::exact(name.as_bytes())
	}

	fn exact(name: &[u8]) -> Option<Self> {
		Some(match name {
			b"user" => Self::User,
			b"char" | b"bot" => Self::Char,
			b"tempvar" | b"gettempvar" => Self::Tempvar,
			b"settempvar" => Self::SetTempvar,
			b"return" => Self::Return,
			b"getvar" => Self::GetVar,
			b"getglobalvar" => Self::GetGlobalVar,
			b"setvar" => Self::SetVar,
			b"addvar" => Self::AddVar,
			b"setdefaultvar" => Self::SetDefaultVar,
			b"previouscharchat" | b"lastcharmessage" => Self::PreviousCharChat,
			b"previoususerchat" | b"lastusermessage" => Self::PreviousUserChat,
			b"lastmessage" => Self::LastMessage,
			b"lastmessageid" | b"lastmessageindex" => Self::LastMessageId,
			b"previouschatlog" => Self::PreviousChatLog,
			b"chatindex" => Self::ChatIndex,
			b"firstmsgindex" | b"firstmessageindex" => Self::FirstMsgIndex,
			b"role" => Self::Role,
			b"isfirstmsg" | b"isfirstmessage" => Self::IsFirstMsg,
			b"messageunixtimearray" => Self::MessageUnixTimeArray,
			b"history" | b"messages" => Self::History,
			b"userhistory" | b"usermessages" => Self::UserHistory,
			b"charhistory" | b"charmessages" => Self::CharHistory,
			b"personality" | b"charpersona" => Self::Personality,
			b"description" | b"chardesc" => Self::Description,
			b"scenario" => Self::Scenario,
			b"exampledialogue" | b"examplemessage" => Self::ExampleDialogue,
			b"persona" | b"userpersona" => Self::Persona,
			b"mainprompt" | b"systemprompt" => Self::MainPrompt,
			b"jb" | b"jailbreak" => Self::Jb,
			b"globalnote" | b"systemnote" | b"ujb" => Self::GlobalNote,
			b"authornote" => Self::AuthorNote,
			b"range" => Self::Range,
			b"makearray" | b"array" | b"a" => Self::MakeArray,
			b"arraylength" => Self::ArrayLength,
			b"arrayelement" => Self::ArrayElement,
			b"join" => Self::Join,
			b"spread" => Self::Spread,
			b"all" => Self::All,
			b"any" => Self::Any,
			b"split" => Self::Split,
			b"filter" => Self::Filter,
			b"arraypush" => Self::ArrayPush,
			b"arraypop" => Self::ArrayPop,
			b"arrayshift" => Self::ArrayShift,
			b"arraysplice" => Self::ArraySplice,
			b"arrayassert" => Self::ArrayAssert,
			b"crypt" | b"crypto" | b"caesar" | b"encrypt" | b"decrypt" => Self::Crypt,
			b"xor" | b"xorencrypt" | b"xorencode" | b"xore" => Self::Xor,
			b"xordecrypt" | b"xordecode" | b"xord" => Self::XorDecrypt,
			b"hash" => Self::Hash,
			b"iserror" => Self::IsError,
			b"hiddenkey" => Self::HiddenKey,
			b"tex" | b"latex" | b"katex" => Self::Tex,
			b"ruby" | b"furigana" => Self::Ruby,
			b"codeblock" => Self::Codeblock,
			b"button" => Self::Button,
			b"risu" => Self::Risu,
			b"comment" => Self::Comment,
			b"file" => Self::File,
			b"sum" => Self::Sum,
			b"min" => Self::Min,
			b"max" => Self::Max,
			b"average" => Self::Average,
			b"makedict" | b"dict" | b"d" | b"makeobject" | b"object" | b"o" => {
				Self::MakeDict
			}
			b"dictelement" | b"objectelement" => Self::DictElement,
			b"objectassert" | b"dictassert" => Self::ObjectAssert,
			b"element" | b"ele" => Self::Element,
			b"calc" => Self::Calc,
			b"floor" => Self::Floor,
			b"round" => Self::Round,
			b"ceil" => Self::Ceil,
			b"abs" => Self::Abs,
			b"remaind" => Self::Remaind,
			b"pow" => Self::Pow,
			b"fixnum" | b"fixnumber" => Self::FixNum,
			b"tonumber" => Self::ToNumber,
			b"fromhex" => Self::FromHex,
			b"tohex" => Self::ToHex,
			b"equal" => Self::Equal,
			b"notequal" => Self::NotEqual,
			b"greater" => Self::Greater,
			b"less" => Self::Less,
			b"greaterequal" => Self::GreaterEqual,
			b"lessequal" => Self::LessEqual,
			b"and" => Self::And,
			b"or" => Self::Or,
			b"not" => Self::Not,
			b"startswith" => Self::StartsWith,
			b"endswith" => Self::EndsWith,
			b"contains" => Self::Contains,
			b"replace" => Self::Replace,
			b"trim" => Self::Trim,
			b"length" => Self::Length,
			b"lower" => Self::Lower,
			b"upper" => Self::Upper,
			b"capitalize" => Self::Capitalize,
			b"reverse" => Self::Reverse,
			b"unicodeencode" => Self::UnicodeEncode,
			b"unicodedecode" => Self::UnicodeDecode,
			b"u" | b"unicodedecodefromhex" | b"ue" | b"unicodeencodefromhex" => {
				Self::UnicodeDecodeHex
			}
			b"blank" | b"none" => Self::Blank,
			b"br" | b"newline" => Self::Br,
			b"cbr" | b"cnl" | b"cnewline" => Self::Cbr,
			b"decbo" | b"displayescapedcurlybracketopen" => Self::Decbo,
			b"decbc" | b"displayescapedcurlybracketclose" => Self::Decbc,
			b"bo" | b"ddecbo" | b"doubledisplayescapedcurlybracketopen" => Self::Bo,
			b"bc" | b"ddecbc" | b"doubledisplayescapedcurlybracketclose" => Self::Bc,
			b"displayescapedbracketopen" | b"debo" | b"(" => Self::Debo,
			b"displayescapedbracketclose" | b"debc" | b")" => Self::Debc,
			b"displayescapedanglebracketopen" | b"deabo" | b"<" => Self::Deabo,
			b"displayescapedanglebracketclose" | b"deabc" | b">" => Self::Deabc,
			b"displayescapedcolon" | b"dec" | b":" => Self::Dec,
			b"displayescapedsemicolon" | b";" => Self::Des,
			b"random" => Self::Random,
			b"pick" => Self::Pick,
			b"roll" => Self::Roll,
			b"rollp" | b"rollpick" => Self::RollP,
			b"randint" => Self::RandInt,
			b"dice" => Self::Dice,
			b"unixtime" => Self::UnixTime,
			b"time" => Self::Time,
			b"date" | b"datetimeformat" => Self::Date,
			b"isotime" => Self::IsoTime,
			b"isodate" => Self::IsoDate,
			b"idleduration" => Self::IdleDuration,
			b"messageidleduration" => Self::MessageIdleDuration,
			b"messagetime" => Self::MessageTime,
			b"messagedate" => Self::MessageDate,
			b"triggerid" => Self::TriggerId,
			b"model" => Self::Model,
			b"axmodel" => Self::AxModel,
			b"jbtoggled" => Self::JbToggled,
			b"maxcontext" => Self::MaxContext,
			b"prefillsupported" | b"prefill" => Self::PrefillSupported,
			b"screenwidth" => Self::ScreenWidth,
			b"screenheight" => Self::ScreenHeight,
			b"metadata" => Self::Metadata,
			b"emotionlist" => Self::EmotionList,
			b"assetlist" => Self::AssetList,
			b"chardisplayasset" => Self::CharDisplayAsset,
			b"moduleenabled" => Self::ModuleEnabled,
			b"moduleassetlist" => Self::ModuleAssetList,
			b"lorebook" | b"worldinfo" => Self::Lorebook,
			b"bkspc" => Self::Bkspc,
			b"erase" => Self::Erase,
			_ => return None,
		})
	}
}
