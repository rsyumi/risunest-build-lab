//! Inline image tags are evaluated in two passes, as in runInlayScreen. Each pass only scans forward.

use crate::machine::{invalid, js};
use risunest_ir::stage::{HostReply, HostRequest, PageCall, StageError, Step};
use risunest_ir::text::TextBuilder;
use risunest_ir::{Budget, OwnedVec, Text, Value};
use std::ops::Range;

pub(super) struct InlineImages {
    input: OwnedVec<u16>,
    output: OwnedVec<u16>,
    unchanged_prefix: usize,
    from: usize,
    pending_end: Option<usize>,
    braces: bool,
}

impl InlineImages {
    pub(super) fn new(text: Text, unchanged_prefix: usize, budget: &Budget) -> Result<Self, StageError> {
        budget.work(text.len_units())?;
        let mut input = OwnedVec::new(budget)?;
        for unit in text.units() { input.push(unit)?; }
        Ok(Self { input, output: OwnedVec::new(budget)?, unchanged_prefix, from: 0, pending_end: None, braces: false })
    }

    /// Called at the first buffered image wait, while the original input is still intact.
    pub(super) fn utterance(&self, budget: &Budget) -> Result<Text, StageError> {
        self.placeholders(self.input.as_slice(), budget)
    }

    /// [`Self::partial`] as the page shows it, with a placeholder for each image still to come.
    pub(super) fn shown(&self, budget: &Budget) -> Result<Text, StageError> {
        let tail = &self.input.as_slice()[self.from..];
        if self.output.as_slice().is_empty() { return self.placeholders(tail, budget); }
        budget.work(self.output.as_slice().len() + tail.len())?;
        let mut text = OwnedVec::new(budget)?;
        text.extend(self.output.as_slice())?;
        text.extend(tail)?;
        self.placeholders(text.as_slice(), budget)
    }

    fn placeholders(&self, text: &[u16], budget: &Budget) -> Result<Text, StageError> {
        let placeholder = js::s("[Generating...]");
        let mut rendered: Option<OwnedVec<u16>> = None;
        for braces in [false, true] {
            if !braces && self.braces { continue; }
            let input = rendered.as_ref().map_or(text, OwnedVec::as_slice);
            budget.work(input.len())?;
            let mut output = OwnedVec::new(budget)?;
            let mut from = 0;
            while let Some((start, _, end)) = next_tag(input, from, braces, self.unchanged_prefix) {
                output.extend(&input[from..start])?;
                output.extend(&placeholder)?;
                from = end;
            }
            if from != 0 {
                output.extend(&input[from..])?;
                rendered = Some(output);
            }
        }
        js::text(rendered.as_ref().map_or(text, OwnedVec::as_slice), budget)
    }

    /// Keep the pending tag and the untouched suffix until the page has answered.
    pub(super) fn partial(&self, budget: &Budget) -> Result<Text, StageError> {
        let tail = &self.input.as_slice()[self.from..];
        if self.output.as_slice().is_empty() { return js::text(tail, budget); }
        let mut text = TextBuilder::new(budget)?;
        for &unit in self.output.as_slice().iter().chain(tail) { text.unit(unit)?; }
        Ok(text.finish()?)
    }

    pub(super) fn advance(&mut self, character: &Value, reply: Option<HostReply>, budget: &Budget)
        -> Result<Step<Text>, StageError> {
        match (self.pending_end, reply) {
            (None, None) => {}
            (Some(end), Some(HostReply::Value(Value::Text(result)))) => {
                if !result.equals_ascii(b"null") { self.output.extend(&js::units(&result, budget)?)?; }
                self.from = end;
                self.pending_end = None;
            }
            (Some(_), Some(HostReply::Cancelled)) => return Err(StageError::Cancelled),
            (Some(_), Some(HostReply::Failed { message })) => return Err(StageError::Host(message.units().collect())),
            (Some(_), Some(HostReply::Unsupported(name))) => return Err(StageError::Unsupported(name)),
            _ => return Err(invalid("response-inline-image")),
        }

        loop {
            let input = self.input.as_slice();
            if let Some((start, keyword, end)) = next_tag(input, self.from, self.braces, self.unchanged_prefix) {
                let call = image(character, &input[keyword], budget)?;
                self.output.extend(&input[self.from..start])?;
                // A split angle tag can shorten the retained prefix seen by the brace pass.
                self.unchanged_prefix = self.unchanged_prefix.min(start);
                self.from = start;
                self.pending_end = Some(end);
                return Ok(Step::NeedsHost(HostRequest::Page(call)));
            }
            if self.braces { return self.partial(budget).map(Step::Done); }
            // The brace pass sees the results of the angle pass, including removals.
            if self.from != 0 {
                let empty = OwnedVec::new(budget)?;
                self.output.extend(&input[self.from..])?;
                self.input = std::mem::replace(&mut self.output, empty);
                self.from = 0;
            }
            budget.work(self.input.as_slice().len())?;
            self.braces = true;
        }
    }
}

fn next_tag(input: &[u16], mut at: usize, braces: bool, unchanged_prefix: usize) -> Option<(usize, Range<usize>, usize)> {
    let (open, close): (&[u8], &[u16]) = if braces {
        (b"{{imggen=\"", &[0x22, 0x7d, 0x7d])
    } else {
        (b"<imggen=\"", &[0x22, 0x3e])
    };
    while let Some(head) = input.get(at..at + open.len()) {
        if !head.iter().zip(open).all(|(&unit, letter)| unit < 128 && (unit as u8).eq_ignore_ascii_case(letter)) {
            at += 1;
            continue;
        }
        at += open.len();
        let start = at;
        // A lazy .+? consumes at least one unit. If no close follows, no later opener on this line can match.
        while at < input.len() && !js::is_line_terminator(input[at]) {
            at += 1;
            if input[at..].starts_with(close) {
                let end = at + close.len();
                if end > unchanged_prefix { return Some((start - open.len(), start..at, end)); }
                at = end;
                break;
            }
        }
    }
    None
}

fn image(character: &Value, keyword: &[u16], budget: &Budget) -> Result<PageCall, StageError> {
    let data = character.get(b"newGenData", budget)?.unwrap_or(&Value::Undefined);
    let template = js::stored_units(data.get(b"prompt", budget)?, budget)?;
    let negative = match data.get(b"negative", budget)?.unwrap_or(&Value::Undefined).stored_text(budget)? {
        Some(text) => text,
        None => Text::from_str("", budget)?,
    };
    let slot = js::s("{{slot}}");
    let mut prompt = TextBuilder::new(budget)?;
    let mut from = 0;
    while let Some(at) = js::find(&template, &slot, from) {
        for &unit in template[from..at].iter().chain(keyword) { prompt.unit(unit)?; }
        from = at + slot.len();
    }
    for &unit in &template[from..] { prompt.unit(unit)?; }
    Ok(PageCall::Image { prompt: prompt.finish()?, negative, orientation: None, options: None, v2: true })
}
