use super::{Args, Eval};
use crate::input::{BoolContext, Context, ListContext, TextContext};
use crate::jsimpl::json::ItemsWriter;
use crate::jsimpl::{JsStr, JsString};

pub(super) fn trigger_id(ctx: &mut dyn Context) -> Option<Eval<'_>> {
	Some(Eval::borrowed(
		ctx.get_text(TextContext::TriggerId).unwrap_or(JsStr::from_str("null")),
	))
}

pub(super) fn model(ctx: &mut dyn Context) -> Option<Eval<'_>> {
	// no value: Risu throws
	Some(Eval::borrowed(ctx.get_text(TextContext::MainModel)?))
}

pub(super) fn axmodel(ctx: &mut dyn Context) -> Option<Eval<'_>> {
	// no value: Risu throws
	Some(Eval::borrowed(ctx.get_text(TextContext::AuxModel)?))
}

pub(super) fn jbtoggled(ctx: &mut dyn Context) -> Option<Eval<'static>> {
	Some(Eval::bool(ctx.get_bool(BoolContext::JailbreakOn)))
}

pub(super) fn maxcontext(ctx: &mut dyn Context) -> Option<Eval<'_>> {
	// no value: Risu throws
	Some(Eval::borrowed(ctx.get_text(TextContext::MaxContext)?))
}

pub(super) fn prefillsupported(ctx: &mut dyn Context) -> Option<Eval<'static>> {
	Some(Eval::bool(ctx.get_bool(BoolContext::CanPrefill)))
}

pub(super) fn screenwidth(ctx: &mut dyn Context) -> Option<Eval<'_>> {
	// no value: Risu throws
	Some(Eval::borrowed(ctx.get_text(TextContext::ScreenWidth)?))
}

pub(super) fn screenheight(ctx: &mut dyn Context) -> Option<Eval<'_>> {
	// no value: Risu throws
	Some(Eval::borrowed(ctx.get_text(TextContext::ScreenHeight)?))
}

pub(super) fn metadata<'a>(
	ctx: &'a mut dyn Context,
	mut args: Args,
	out: &mut JsString,
) -> Option<Eval<'a>> {
	// no key: Risu throws
	let arg = args.next()?;
	let key = match arg.to_lowercase().as_bytes() {
		b"mobile" => return Some(Eval::bool(ctx.get_bool(BoolContext::IsMobile))),
		b"local" => {
			let platform = ctx.get_text(TextContext::Platform);
			return Some(Eval::bool(platform.is_some_and(|p| *p == *"local")));
		}
		b"node" => {
			let platform = ctx.get_text(TextContext::Platform);
			return Some(Eval::bool(platform.is_some_and(|p| *p == *"node")));
		}
		b"risutype" => {
			let platform = ctx.get_text(TextContext::Platform);
			return Some(Eval::borrowed(platform.unwrap_or(JsStr::from_str("web"))));
		}
		b"version" => TextContext::Version,
		b"majorversion" | b"majorver" | b"major" => {
			let version = ctx.get_text(TextContext::Version)?;
			return Some(Eval::borrowed(
				version.split(".").next().expect("split yields one"),
			));
		}
		b"language" | b"locale" | b"lang" => TextContext::HostLanguage,
		b"browserlanguage" | b"browserlocale" | b"browserlang" => {
			TextContext::BrowserLanguage
		}
		b"modelshortname" => TextContext::ModelShortName,
		b"modelname" => TextContext::ModelFullName,
		b"modelinternalid" => TextContext::ModelInternalId,
		b"modelformat" => TextContext::ModelFormat,
		b"modelprovider" => TextContext::ModelProvider,
		b"modeltokenizer" => TextContext::ModelTokenizer,
		b"maxcontext" => return maxcontext(ctx),
		b"imateapot" => return Some(Eval::borrowed(JsStr::from_str("🫖"))),
		_ => {
			out.push_str("Error: ");
			out.push_str(arg);
			out.push_str(" is not a valid metadata key.");
			return Some(Eval::Scratch);
		}
	};
	// no value: Risu throws
	Some(Eval::borrowed(ctx.get_text(key)?))
}

pub(super) fn emotionlist(
	ctx: &mut dyn Context,
	limit: usize,
	out: &mut JsString,
) -> Option<Eval<'static>> {
	if ctx.get_bool(BoolContext::NoCharacter) {
		return Some(Eval::borrowed(JsStr::from_str("")));
	}
	make_array(ctx, limit, &[ListContext::Emotions], out)
}

pub(super) fn assetlist(
	ctx: &mut dyn Context,
	limit: usize,
	out: &mut JsString,
) -> Option<Eval<'static>> {
	if ctx.get_bool(BoolContext::IsGroup) {
		return Some(Eval::borrowed(JsStr::from_str("")));
	}
	make_array(ctx, limit, &[ListContext::Assets], out)
}

pub(super) fn chardisplayasset(
	ctx: &mut dyn Context,
	limit: usize,
	out: &mut JsString,
) -> Option<Eval<'static>> {
	make_array(ctx, limit, &[ListContext::Displays], out)
}

pub(super) fn moduleenabled(
	ctx: &mut dyn Context,
	mut args: Args,
) -> Option<Eval<'static>> {
	// no arg matches a module with no namespace
	Some(Eval::bool(ctx.is_module_enabled(args.next())))
}

pub(super) fn moduleassetlist(
	ctx: &mut dyn Context,
	limit: usize,
	mut args: Args,
	out: &mut JsString,
) -> Option<Eval<'static>> {
	let name = args.next();
	if !ctx.is_module_enabled(name) {
		return Some(Eval::borrowed(JsStr::from_str("")));
	}
	// no asset list: Risu throws
	let len = ctx.get_module_asset_len(name)?;
	let Some(mut items) = ItemsWriter::new(out, limit) else {
		return Some(Eval::Over);
	};
	for at in 0..len {
		if items.push_str(ctx.get_module_asset(name, at)?).is_none() {
			return Some(Eval::Over);
		}
	}
	Some(if items.finish().is_some() { Eval::Scratch } else { Eval::Over })
}

pub(super) fn lorebook(
	ctx: &mut dyn Context,
	limit: usize,
	out: &mut JsString,
) -> Option<Eval<'static>> {
	let lists = [
		ListContext::CharLorebooks,
		ListContext::ChatLorebooks,
		ListContext::ModuleLorebooks,
	];
	make_array(ctx, limit, &lists, out)
}

fn make_array(
	ctx: &mut dyn Context,
	limit: usize,
	lists: &[ListContext],
	out: &mut JsString,
) -> Option<Eval<'static>> {
	let Some(mut items) = ItemsWriter::new(out, limit) else {
		return Some(Eval::Over);
	};
	for &list in lists {
		for at in 0..ctx.get_list_len(list)? {
			if items.push_str(ctx.get_list_item(list, at)?).is_none() {
				return Some(Eval::Over);
			}
		}
	}
	Some(if items.finish().is_some() { Eval::Scratch } else { Eval::Over })
}
