use super::{Args, Eval};
use crate::input::{BoolContext, Context, ListContext, TextContext};
use crate::jsimpl::json::ItemsWriter;
use crate::jsimpl::{self, JsStr, JsString};

pub(super) fn previouscharchat(ctx: &mut dyn Context) -> Option<Eval<'_>> {
	let at = ctx.get_history_index();
	before(ctx, at, "char")
}

pub(super) fn previoususerchat(ctx: &mut dyn Context) -> Option<Eval<'_>> {
	match ctx.get_history_index() {
		Some(at) => before(ctx, Some(at), "user"),
		None => Some(Eval::borrowed(JsStr::from_str(""))),
	}
}

pub(super) fn lastmessage(ctx: &mut dyn Context) -> Option<Eval<'_>> {
	if ctx.get_bool(BoolContext::NoCharacter) {
		return Some(Eval::borrowed(JsStr::from_str("")));
	}
	// no message: Risu throws
	let last = ctx.get_list_len(ListContext::MessageTexts)?.checked_sub(1)?;
	Some(Eval::borrowed(ctx.get_list_item(ListContext::MessageTexts, last)?))
}

pub(super) fn lastmessageid(ctx: &mut dyn Context) -> Option<Eval<'static>> {
	if ctx.get_bool(BoolContext::NoCharacter) {
		return Some(Eval::borrowed(JsStr::from_str("")));
	}
	// no chat: Risu throws
	Some(Eval::num(ctx.get_list_len(ListContext::MessageTexts)? as f64 - 1.0))
}

pub(super) fn previouschatlog<'a>(
	ctx: &'a mut dyn Context,
	mut args: Args,
) -> Option<Eval<'a>> {
	let at = args.next_num();
	let text = match jsimpl::is_array_index(at) {
		true => ctx.get_list_item(ListContext::MessageTexts, at as usize),
		false => None,
	};
	Some(Eval::borrowed(text.unwrap_or(JsStr::from_str("Out of range"))))
}

pub(super) fn chatindex(ctx: &mut dyn Context) -> Option<Eval<'static>> {
	Some(Eval::num(ctx.get_curr_index().map_or(-1.0, |at| at as f64)))
}

pub(super) fn firstmsgindex(ctx: &mut dyn Context) -> Option<Eval<'_>> {
	// no value: Risu throws
	Some(Eval::borrowed(ctx.get_text(TextContext::GreetingIndex)?))
}

pub(super) fn role<'a>(
	ctx: &'a mut dyn Context,
	out: &mut JsString,
) -> Option<Eval<'a>> {
	if let Some(role) = ctx.get_text(TextContext::CurrentRole)
		&& !role.is_empty()
	{
		out.push_str(role);
		return Some(Eval::Scratch);
	}
	let role = if ctx.get_bool(BoolContext::IsGreeting) {
		JsStr::from_str("char")
	} else if let Some(at) = ctx.get_curr_index() {
		// bad index: Risu throws
		ctx.get_list_item(ListContext::MessageRoles, at)?
	} else {
		ctx.get_text(TextContext::DefaultRole).unwrap_or(JsStr::from_str("null"))
	};
	Some(Eval::borrowed(role))
}

pub(super) fn isfirstmsg(ctx: &mut dyn Context) -> Option<Eval<'static>> {
	Some(Eval::bool(ctx.get_bool(BoolContext::IsGreeting)))
}

pub(super) fn messageunixtimearray(
	ctx: &mut dyn Context,
	limit: usize,
	out: &mut JsString,
) -> Option<Eval<'static>> {
	// no chat: Risu throws
	let len = ctx.get_list_len(ListContext::MessageTexts)?;
	let Some(mut items) = ItemsWriter::new(out, limit) else {
		return Some(Eval::Over);
	};
	let mut time = JsString::new();
	for at in ctx.first_loaded()..len {
		// `String(time ?? 0)`
		time.clear();
		ctx.push_msg_time(at, &mut time)?;
		if items.push_str(&time).is_none() {
			return Some(Eval::Over);
		}
	}
	Some(if items.finish().is_some() { Eval::Scratch } else { Eval::Over })
}

fn before<'a>(
	ctx: &'a mut dyn Context,
	end: Option<usize>,
	role: &str,
) -> Option<Eval<'a>> {
	let len = ctx.get_list_len(ListContext::MessageTexts)?;
	// no index: search from last message
	let end = end.unwrap_or(len);
	// `end` past the list: Risu throws
	if end > len && !ctx.clamps_search() {
		return None;
	}
	let text = match ctx.get_last_msg(JsStr::from_str(role), end) {
		Some(at) => ctx.get_list_item(ListContext::MessageTexts, at)?,
		None => ctx.get_text(TextContext::Greeting)?,
	};
	Some(Eval::borrowed(text))
}
