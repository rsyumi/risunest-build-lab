use super::{Args, Eval};
use crate::input::{Context, ListContext, TextContext};
use crate::jsimpl::json::ItemsWriter;
use crate::jsimpl::{JsStr, JsString};

pub(super) fn history<'a>(
	ctx: &'a mut dyn Context,
	left: &mut usize,
	mut args: Args,
	out: &mut JsString,
) -> Option<Eval<'a>> {
	if args.clone().next().is_none() {
		return start(ctx, None, out);
	}
	// no chat: Risu throws
	let len = ctx.get_list_len(ListContext::MessageTexts)?;
	// any arg: raw texts, no greeting, no render
	let role = args.any(|arg| *arg == *"role");
	let undefined = JsStr::from_str("undefined");
	let mut item = JsString::new();
	let Some(mut items) = ItemsWriter::new(out, *left) else {
		return Some(Eval::Over);
	};
	for at in ctx.first_loaded()..len {
		item.clear();
		if role {
			let role = ctx.get_list_item(ListContext::MessageRoles, at);
			item.push_str(role.unwrap_or(undefined));
			item.push_str(": ");
		}
		let text = ctx.get_list_item(ListContext::MessageTexts, at);
		item.push_str(text.unwrap_or(undefined));
		if items.push_str(&item).is_none() {
			return Some(Eval::Over);
		}
	}
	Some(if items.finish().is_some() { Eval::Scratch } else { Eval::Over })
}

pub(super) fn start(
	ctx: &mut dyn Context,
	role: Option<&'static str>,
	out: &mut JsString,
) -> Option<Eval<'static>> {
	// no chat: Risu throws
	ctx.get_list_len(ListContext::MessageTexts)?;
	out.push_str("[");
	// a window that starts later leaves the greeting out
	let first = match ctx.first_loaded() {
		0 => 0,
		first => first + 1,
	};
	let mut next = seek(ctx, role, first);
	while let Some(at) = next {
		let item = format!("{{{{#seal {at}}}}}{{{{msg::{at}}}}}{{{{/seal}}}}");
		out.push_str(JsStr::from_str(&item));
		next = seek(ctx, role, at + 1);
		if next.is_some() {
			out.push_str(",");
		}
	}
	out.push_str("]");
	Some(Eval::History)
}

pub(in crate::engine) fn item(ctx: &mut dyn Context, at: usize) -> Option<&JsStr> {
	match at.checked_sub(1) {
		Some(i) => ctx.get_list_item(ListContext::MessageTexts, i),
		None => ctx.get_text(TextContext::Greeting),
	}
}

fn seek(
	ctx: &mut dyn Context,
	role: Option<&'static str>,
	mut at: usize,
) -> Option<usize> {
	let len = ctx.get_list_len(ListContext::MessageTexts)?;
	if let Some(role) = role.map(JsStr::from_str) {
		at = at.max(1);
		while at <= len
			&& ctx.get_list_item(ListContext::MessageRoles, at - 1) != Some(role)
		{
			at += 1;
		}
	}
	(at <= len).then_some(at)
}
