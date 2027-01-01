use rustc_hash::FxHashMap;

use super::{Args, Eval};
use crate::input::{Context, Options, TextContext, VarRead, VarValue, VarWrites};
use crate::jsimpl::json::{self, Prop};
use crate::jsimpl::{self, JsStr, JsString};

pub(in crate::engine) type Vars = FxHashMap<JsString, JsString>;

const RETURN: &JsStr = JsStr::from_str("__return__");
const FORCE_RETURN: &JsStr = JsStr::from_str("__force_return__");

pub(super) fn user(ctx: &mut dyn Context) -> Option<Eval<'_>> {
	// no value: Risu throws
	Some(Eval::borrowed(ctx.get_text(TextContext::UserName)?))
}

pub(super) fn char(ctx: &mut dyn Context) -> Option<Eval<'_>> {
	// no value: Risu throws
	Some(Eval::borrowed(ctx.get_text(TextContext::CharName)?))
}

pub(super) fn ret(mut args: Args, out: &mut JsString) -> Option<Eval<'static>> {
	out.push_str(args.next().unwrap_or(JsStr::from_str("null")));
	Some(Eval::Return)
}

pub(super) fn getglobalvar<'a>(
	opt: &Options,
	ctx: &'a mut dyn Context,
	mut args: Args,
	out: &mut JsString,
) -> Option<Eval<'a>> {
	let name = args.next();
	let key = name.unwrap_or(JsStr::from_str("undefined"));
	if let Some(val) = ctx.get_global_var(key) {
		return Some(Eval::borrowed(val));
	}
	// no args: Risu throws
	name?;
	let compat = opt.compat;
	if compat.leak_proto
		&& let Some(member) = json::inherited(key)
	{
		// non-string result: original render throws
		if compat.render_throw {
			return Some(Eval::Throw);
		}
		push_member(&member, out);
		return Some(Eval::Scratch);
	}
	Some(Eval::borrowed(JsStr::from_str("null")))
}

pub(super) fn setdefaultvar(
	opt: &Options,
	ctx: &mut dyn Context,
	mut args: Args,
) -> Option<Eval<'static>> {
	if runs_var(opt)? {
		let key = args.next_str();
		let old = ctx.read_chat_var(key, VarRead::Truth).text();
		if matches!(old.as_bytes(), b"" | b"null") {
			ctx.set_chat_var(key, args.next());
		}
	}
	Some(Eval::borrowed(JsStr::from_str("")))
}

pub(super) fn gettempvar<'a>(
	opt: &Options,
	vars: &'a Vars,
	mut args: Args,
	out: &mut JsString,
) -> Option<Eval<'a>> {
	let key = args.next_str();
	if let Some(value) = vars.get(key) {
		return Some(Eval::borrowed(value));
	}
	if opt.compat.leak_proto
		&& let Some(member) = json::inherited(key)
	{
		push_member(&member, out);
		return Some(Eval::Scratch);
	}
	Some(Eval::borrowed(JsStr::from_str("")))
}

pub(super) fn settempvar(
	opt: &Options,
	vars: &mut Vars,
	mut args: Args,
	out: &mut JsString,
) -> Option<Eval<'static>> {
	let name = args.next_str();
	let mut value = args.next();
	if opt.compat.leak_proto {
		match json::inherited(name) {
			// a string assigned to the inherited `__proto__` setter is dropped
			Some(Prop::Proto(_)) => return Some(Eval::borrowed(JsStr::from_str(""))),
			// an own `undefined` still shadows the inherited member: reads `""`
			Some(_) => value = value.or(Some(JsStr::from_str(""))),
			None => {}
		}
	}
	match value {
		Some(value) => match vars.get_mut(name) {
			Some(old) => {
				old.clear();
				old.push_str(value);
			}
			None => drop(vars.insert(name.to_owned(), value.to_owned())),
		},
		// `undefined` reads as missing
		None => drop(vars.remove(name)),
	}
	if name == FORCE_RETURN && vars.get(name).is_some_and(|v| !v.is_empty()) {
		let value = vars.get(RETURN).map_or(JsStr::from_str("null"), |v| v);
		out.push_str(value);
		return Some(Eval::Return);
	}
	Some(Eval::borrowed(JsStr::from_str("")))
}

pub(super) fn getvar<'a>(ctx: &'a mut dyn Context, mut args: Args) -> Option<Eval<'a>> {
	match ctx.read_chat_var(args.next_str(), VarRead::Output) {
		VarValue::KeepTag => None,
		VarValue::Throw => Some(Eval::Throw),
		value => Some(Eval::borrowed(value.text())),
	}
}

pub(super) fn setvar(
	opt: &Options,
	ctx: &mut dyn Context,
	mut args: Args,
) -> Option<Eval<'static>> {
	if runs_var(opt)? {
		let key = args.next_str();
		ctx.set_chat_var(key, args.next());
	}
	Some(Eval::borrowed(JsStr::from_str("")))
}

pub(super) fn addvar(
	opt: &Options,
	ctx: &mut dyn Context,
	mut args: Args,
	out: &mut JsString,
) -> Option<Eval<'static>> {
	if runs_var(opt)? {
		let key = args.next_str();
		let old = match ctx.read_chat_var(key, VarRead::Number) {
			VarValue::KeepTag => return None,
			value => jsimpl::to_number(value.text()),
		};
		jsimpl::push_number(out, old + args.next_num());
		ctx.set_chat_var(key, Some(&*out));
	}
	Some(Eval::borrowed(JsStr::from_str("")))
}

fn push_member(member: &Prop<'_>, out: &mut JsString) {
	match member {
		// `String(Object.prototype)`
		Prop::Proto(_) => out.push_str("[object Object]"),
		member => member.push_display(out, usize::MAX).expect("unbounded"),
	}
}

fn runs_var(opt: &Options) -> Option<bool> {
	match opt.var_writes {
		VarWrites::Keep => None,
		VarWrites::Strip => Some(false),
		VarWrites::Apply => Some(true),
	}
}
