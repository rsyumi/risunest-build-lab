//! `createEventDataReader` (`src/ts/process/request/eventStreamData.ts`): the data of each event of an event stream.

use super::js;
use risunest_ir::{json, text::is_whitespace, Budget, Error, Text};

/// Whether the held data is whole, which a further `data:` line asks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Shape {
    /// `[DONE]`, or no JSON object or array.
    Whole,
    /// Inside the brackets of a JSON value.
    Open { depth: usize, string: bool, escaped: bool },
    /// Every bracket is closed: the parser decides.
    Closed,
    /// Not JSON, whatever follows.
    Broken,
}

impl Shape {
    /// The shape after the first line of an event.
    fn first(line: &[u16]) -> Self {
        let start = line.iter().position(|&unit| !is_whitespace(unit)).unwrap_or(line.len());
        let end = line.iter().rposition(|&unit| !is_whitespace(unit)).map_or(start, |last| last + 1);
        let text = &line[start..end];
        if !matches!(text.first(), Some(0x5b | 0x7b)) || text.iter().copied().eq("[DONE]".encode_utf16()) { return Self::Whole; }
        Self::Open { depth: 0, string: false, escaped: false }.after(text)
    }

    fn after(mut self, text: &[u16]) -> Self {
        for &unit in text {
            self = match self {
                Self::Open { depth, string: true, escaped } =>
                    Self::Open { depth, string: escaped || unit != 0x22, escaped: !escaped && unit == 0x5c },
                Self::Open { depth, .. } => match unit {
                    0x22 => Self::Open { depth, string: true, escaped: false },
                    0x5b | 0x7b => Self::Open { depth: depth + 1, string: false, escaped: false },
                    0x5d | 0x7d if depth == 1 => Self::Closed,
                    0x5d | 0x7d => Self::Open { depth: depth - 1, string: false, escaped: false },
                    _ => self,
                },
                Self::Closed if !is_whitespace(unit) => return Self::Broken,
                other => other,
            };
        }
        self
    }
}

/// Reads the data of each event from the decoded text of an event stream, keeping an unfinished event for the next call.
///
/// An event ends at a blank line. Some servers put only one newline between events, so whole data also ends when another
/// `data:` line follows. The lines of one event are joined with a line feed; other fields and comments are passed over.
/// The work of a call follows the text it is given, however long the unfinished event is.
#[derive(Debug, Default)]
pub(crate) struct EventReader {
    line: Vec<u16>,
    /// The last unit was a carriage return, whose line feed belongs to it.
    returned: bool,
    data: Option<(Vec<u16>, Shape)>,
}

impl EventReader {
    pub(crate) fn new() -> Self { Self::default() }

    /// The events that `text` completes. With `last`, an unfinished event ends too.
    pub(crate) fn read(&mut self, text: &Text, last: bool, budget: &Budget) -> Result<Vec<Text>, Error> {
        budget.work(text.len_units())?;
        let mut events = Vec::new();
        for unit in text.units() {
            let paired = std::mem::replace(&mut self.returned, unit == 0x0d) && unit == 0x0a;
            if paired { continue; }
            if matches!(unit, 0x0a | 0x0d) { self.end_line(&mut events, budget)?; } else { self.line.push(unit); }
        }
        if self.line.len() > budget.limits().max_json_bytes { return Err(Error::Limit("stream-line-bytes")); }
        if last {
            self.end_line(&mut events, budget)?;
            self.end_event(&mut events, budget)?;
        }
        Ok(events)
    }

    fn end_event(&mut self, events: &mut Vec<Text>, budget: &Budget) -> Result<(), Error> {
        if let Some((data, _)) = self.data.take() { events.push(js::from_units(&data, budget)?); }
        Ok(())
    }

    fn end_line(&mut self, events: &mut Vec<Text>, budget: &Budget) -> Result<(), Error> {
        let line = std::mem::take(&mut self.line);
        if line.is_empty() { return self.end_event(events, budget); }
        let field: [u16; 5] = [0x64, 0x61, 0x74, 0x61, 0x3a];
        let Some(value) = line.strip_prefix(&field) else { return Ok(()) };
        let value = match value { [first, rest @ ..] if is_whitespace(*first) => rest, value => value };
        if self.is_whole(budget)? { self.end_event(events, budget)?; }
        budget.work(value.len())?;
        self.data = Some(match self.data.take() {
            None => (value.to_vec(), Shape::first(value)),
            Some((mut data, shape)) => {
                data.push(0x0a);
                data.extend_from_slice(value);
                (data, shape.after(value))
            }
        });
        if self.data.as_ref().is_some_and(|(data, _)| data.len() > budget.limits().max_json_bytes) {
            return Err(Error::Limit("stream-event-units"));
        }
        Ok(())
    }

    /// Whether a further `data:` line cannot belong to the held data. Data that has closed its brackets is parsed once: what
    /// is not JSON then cannot become it.
    fn is_whole(&mut self, budget: &Budget) -> Result<bool, Error> {
        let Some((data, shape)) = &mut self.data else { return Ok(false) };
        if *shape != Shape::Closed { return Ok(*shape == Shape::Whole); }
        match json::parse_json_text(&js::from_units(data, budget)?.trim(budget)?, budget) {
            Ok(_) => Ok(true),
            Err(Error::Syntax { .. }) => { *shape = Shape::Broken; Ok(false) }
            Err(other) => Err(other),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use risunest_ir::Limits;

    fn budget(max_json_bytes: usize, max_work: usize) -> Budget {
        Budget::new(Limits { max_owned_bytes: 1 << 26, max_json_bytes, max_text_units: 1 << 22, max_values: 1 << 22, max_depth: 64, max_work },
            Default::default()).unwrap()
    }

    fn read_all(parts: &[&str]) -> Vec<String> {
        let budget = budget(1 << 22, 1 << 26);
        let mut reader = EventReader::new();
        let mut events = Vec::new();
        for (index, part) in parts.iter().enumerate() {
            events.extend(reader.read(&js::text(part, &budget).unwrap(), index + 1 == parts.len(), &budget).unwrap());
        }
        events.iter().map(|event| event.as_unicode().unwrap().to_owned()).collect()
    }

    #[test]
    fn events_end_at_a_blank_line_however_the_text_is_split() {
        let cases: &[(&str, &[&str])] = &[
            ("data: {\"a\":1}\n\ndata: [DONE]\n\n", &["{\"a\":1}", "[DONE]"]),
            ("data: {\"a\":1}\r\n\r\ndata: x\r\n\r\n", &["{\"a\":1}", "x"]),
            ("data: {\"a\":1}\r\rdata: {\"b\":2}\r\r", &["{\"a\":1}", "{\"b\":2}"]),
            // The line feed after a carriage return is no blank line.
            ("data: {\"a\":\r\ndata: 1}\r\n\r\n", &["{\"a\":\n1}"]),
            // Other fields and comments neither add to an event nor end it.
            (": ping\nevent: message\nid: 7\ndata\ndata: {\"a\":\n: ping\ndata:1}\nretry: 5\n\n", &["{\"a\":\n1}"]),
            // One white-space character after the colon belongs to the field.
            ("data:x\n\ndata:  x \n\ndata:\u{a0}x\n\ndata:\tx\n\n", &["x", " x ", "x", "x"]),
            ("data:\n\n\n\ndata:\ndata: x\n\n", &["", "", "x"]),
        ];
        for (body, expected) in cases {
            assert_eq!(read_all(&[body]), *expected, "{body:?} at once");
            let parts: Vec<String> = body.chars().map(String::from).collect();
            assert_eq!(read_all(&parts.iter().map(String::as_str).collect::<Vec<_>>()), *expected, "{body:?} by character");
            for at in body.char_indices().map(|(at, _)| at) {
                assert_eq!(read_all(&[&body[..at], "", &body[at..]]), *expected, "{body:?} split at {at}");
            }
        }
    }

    #[test]
    fn whole_data_ends_at_the_next_data_line_and_other_data_continues() {
        let cases: &[(&str, &[&str])] = &[
            ("data: {\"a\":1}\ndata: [2]\ndata: [DONE]\ndata: text\ndata: {\"b\":2} \n", &["{\"a\":1}", "[2]", "[DONE]", "text", "{\"b\":2} "]),
            // A closing bracket inside a string, or of an inner value, does not end the data.
            ("data: {\"a\":\"}\\\"}\"\ndata: ,\"b\":[1]\ndata: }\ndata: {}\n", &["{\"a\":\"}\\\"}\"\n,\"b\":[1]\n}", "{}"]),
            // Closed brackets that are not JSON never end at another line.
            ("data: {a}\ndata: {}\ndata: []\n\ndata: {}\n", &["{a}\n{}\n[]", "{}"]),
            ("data: {} x\ndata: {}\n", &["{} x\n{}"]),
            ("data: {\"a\":\n", &["{\"a\":"]),
        ];
        for (body, expected) in cases { assert_eq!(read_all(&[body]), *expected, "{body:?}"); }
    }

    #[test]
    fn an_unfinished_event_waits_for_the_end_of_the_stream() {
        let budget = budget(1 << 22, 1 << 26);
        let mut reader = EventReader::new();
        let mut read = |text: &str, last| reader.read(&js::text(text, &budget).unwrap(), last, &budget).unwrap().len();
        assert_eq!(read("data: {\"a\":1}", false), 0);
        assert_eq!(read("\n", false), 0);
        assert_eq!(read("", true), 1);
        assert_eq!(read("", true), 0);
    }

    #[test]
    fn long_data_is_read_once_within_its_limits() {
        let mut body = String::from("data: {\"items\":[\n");
        for _ in 0..4_000 { body.push_str("data: {\"n\":[1]},\n"); }
        body.push_str("data: {}]}\n\n");
        let work = budget(1 << 22, body.len() * 8);
        let mut reader = EventReader::new();
        let mut events = Vec::new();
        for part in body.as_bytes().chunks(100) { events.extend(reader.read(&js::text(std::str::from_utf8(part).unwrap(), &work).unwrap(), false, &work).unwrap()); }
        assert_eq!(events.len(), 1);

        let limit = budget(8, 1 << 20);
        let error = |text: &str| EventReader::new().read(&js::text(text, &limit).unwrap(), false, &limit).unwrap_err();
        assert!(matches!(error("data: 123456"), Error::Limit("stream-line-bytes")));
        assert!(matches!(error("data: {1234\ndata: 5678"), Error::Limit("stream-line-bytes")));
        assert!(matches!(error("data: {1234\ndata: 567\n"), Error::Limit("stream-event-units")));
    }
}
