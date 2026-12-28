//! Takes the images out of a reply while its body arrives. The body keeps a short name in the place of each image, so
//! neither the text nor the JSON of the reply holds one.
use super::{characters, image_bytes, transport, Failure, Stage};
use crate::native_media::MAX_NEW_INLAY_INPUT_BYTES;
use base64::{engine::general_purpose::STANDARD, Engine};
use risunest_ir::{Budget, Charge, Text};

/// A shorter value stays in the text.
const SHORTEST: usize = 48 * 1024;
const LARGEST_GROWTH: usize = 8 * 1024 * 1024;
/// The name of the value that holds the base64 text of an image: `"inlineData":{"mimeType":"image/png","data":"..."}`.
const NAME: &[u8] = b"data";

#[derive(Default)]
struct Bytes { data: Vec<u8>, charges: Vec<Charge> }

impl Bytes {
    fn push(&mut self, group: [u8; 3], budget: &Budget) -> Result<(), Failure> {
        if self.data.len() + group.len() > self.data.capacity() {
            let room = MAX_NEW_INLAY_INPUT_BYTES - self.data.len();
            if room < group.len() { return Err(Failure::Limit("image-bytes")); }
            let growth = self.data.capacity().clamp(SHORTEST, LARGEST_GROWTH).min(room);
            self.charges.push(budget.reserve_owned(growth).map_err(|error| transport::at(Stage::Body, error))?);
            self.data.try_reserve_exact(growth).map_err(|_| Failure::Allocation)?;
        }
        self.data.extend_from_slice(&group);
        Ok(())
    }
}

/// The base64 text of an image, or its bytes when they were taken out of the body.
pub(in crate::native_generation) enum ImageData { Text(Text), Bytes { data: Vec<u8>, charges: Vec<Charge> } }

impl ImageData {
    pub(in crate::native_generation) fn into_text(self, budget: &Budget) -> Result<Text, Failure> {
        let (data, charges) = match self { Self::Text(text) => return Ok(text), Self::Bytes { data, charges } => (data, charges) };
        let encoded = STANDARD.encode(&data);
        drop((data, charges));
        as_text(&encoded, budget)
    }
}

enum Place {
    /// Outside a string: whether the last string was [`NAME`], and whether its colon followed.
    Between { named: bool, value: bool },
    /// Inside a string: how much of [`NAME`] it is, or `None` for any other string.
    Within { matched: Option<usize>, escaped: bool },
    /// Inside the value of [`NAME`], as long as it is base64. Four characters make three bytes.
    Value { group: [u8; 4], filled: usize, bytes: Bytes },
}

pub(in crate::native_generation) struct ImageBody { id: String, place: Place, images: Vec<Bytes> }

impl Default for ImageBody {
    fn default() -> Self {
        Self { id: uuid::Uuid::new_v4().simple().to_string(), place: Place::Between { named: false, value: false }, images: Vec::new() }
    }
}

fn sextet(byte: u8) -> Option<u32> {
    Some(u32::from(match byte {
        b'A'..=b'Z' => byte - b'A',
        b'a'..=b'z' => byte - b'a' + 26,
        b'0'..=b'9' => byte - b'0' + 52,
        b'+' => 62,
        b'/' => 63,
        _ => return None,
    }))
}

fn as_text(value: &str, budget: &Budget) -> Result<Text, Failure> { Text::from_str(value, budget).map_err(|error| transport::at(Stage::Body, error)) }

impl ImageBody {
    /// Appends the next `part` of the body to `output` without the images in it.
    pub(in crate::native_generation) fn read(&mut self, part: &Text, output: &mut Text, budget: &Budget) -> Result<(), Failure> {
        let part = part.as_unicode().expect("the network decoder emits Unicode");
        let mut kept = String::new();
        // The start of what is kept but not yet copied.
        let mut start = 0;
        for (at, &byte) in part.as_bytes().iter().enumerate() {
            if let Place::Value { group, filled, bytes } = &mut self.place {
                if sextet(byte).is_some() {
                    group[*filled] = byte;
                    *filled += 1;
                    if *filled == 4 {
                        let bits = group.iter().fold(0, |bits, byte| bits << 6 | sextet(*byte).expect("a base64 character"));
                        bytes.push([(bits >> 16) as u8, (bits >> 8) as u8, bits as u8], budget)?;
                        *filled = 0;
                    }
                    start = at + 1;
                    continue;
                }
                self.end_value(&mut kept);
                start = at;
            }
            self.place = match self.place {
                Place::Between { value: true, .. } if byte == b'"' => {
                    kept.push_str(&part[start..=at]);
                    start = at + 1;
                    Place::Value { group: [0; 4], filled: 0, bytes: Bytes::default() }
                }
                Place::Between { .. } if byte == b'"' => Place::Within { matched: Some(0), escaped: false },
                Place::Between { named, value } if matches!(byte, b' ' | b'\t' | b'\r' | b'\n') => Place::Between { named, value },
                Place::Between { named, .. } => Place::Between { named: false, value: named && byte == b':' },
                Place::Within { escaped: true, .. } => Place::Within { matched: None, escaped: false },
                Place::Within { .. } if byte == b'\\' => Place::Within { matched: None, escaped: true },
                Place::Within { matched, .. } if byte == b'"' => Place::Between { named: matched == Some(NAME.len()), value: false },
                Place::Within { matched, .. } => Place::Within { matched: matched.filter(|&at| NAME.get(at) == Some(&byte)).map(|at| at + 1), escaped: false },
                Place::Value { .. } => unreachable!("the value ended"),
            };
        }
        kept.push_str(&part[start..]);
        output.append(&as_text(&kept, budget)?).map_err(|error| transport::at(Stage::Body, error))
    }

    // The characters of an unfinished group follow the name, so the rest of the value decodes as it would in one piece.
    fn end_value(&mut self, kept: &mut String) {
        let within = Place::Within { matched: None, escaped: false };
        let Place::Value { group, filled, bytes } = std::mem::replace(&mut self.place, within) else { return };
        if bytes.data.len() < SHORTEST { STANDARD.encode_string(&bytes.data, kept); } else {
            kept.push_str(&format!("{}:{}:", self.id, self.images.len()));
            self.images.push(bytes);
        }
        kept.extend(group[..filled].iter().map(|&byte| char::from(byte)));
    }

    /// The whole body has arrived. A reply that asks for tools is sent back with its images, so they return to its text.
    pub(in crate::native_generation) fn finish(&mut self, output: &mut Text, budget: &Budget) -> Result<(), Failure> {
        let mut rest = String::new();
        self.end_value(&mut rest);
        output.append(&as_text(&rest, budget)?).map_err(|error| transport::at(Stage::Body, error))?;
        let text = output.as_unicode().expect("the kept body is Unicode");
        if self.images.is_empty() || !text.contains("\"functionCall\"") { return Ok(()); }
        let mut whole = String::new();
        let mut parts = text.split(self.id.as_str());
        whole.push_str(parts.next().unwrap_or_default());
        for (part, bytes) in parts.zip(std::mem::take(&mut self.images)) {
            STANDARD.encode_string(&bytes.data, &mut whole);
            whole.push_str(part.splitn(3, ':').nth(2).unwrap_or_default());
        }
        *output = as_text(&whole, budget)?;
        Ok(())
    }

    /// The image that `data` of the read reply stands for.
    pub(in crate::native_generation) fn take(&mut self, data: Text) -> Result<ImageData, Failure> {
        let Some((Bytes { data: mut bytes, charges }, rest)) = characters(&data).and_then(|text| {
            let (index, rest) = text.strip_prefix(self.id.as_str())?.strip_prefix(':')?.split_once(':')?;
            Some((std::mem::take(self.images.get_mut(index.parse::<usize>().ok()?)?), rest.to_owned()))
        }) else { return Ok(ImageData::Text(data)) };
        image_bytes(rest.as_bytes(), &mut bytes)?;
        Ok(ImageData::Bytes { data: bytes, charges })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn budget() -> Budget { Budget::new(crate::native_generation::owner::OwnerLimits::production().compat, Default::default()).unwrap() }

    fn read(body: &str, size: usize, budget: &Budget) -> (ImageBody, String) {
        let mut images = ImageBody::default();
        let mut output = as_text("", budget).unwrap();
        for part in body.as_bytes().chunks(size) {
            images.read(&as_text(std::str::from_utf8(part).unwrap(), budget).unwrap(), &mut output, budget).unwrap();
        }
        images.finish(&mut output, budget).unwrap();
        (images, output.as_unicode().unwrap().to_owned())
    }

    fn picture(length: usize) -> Vec<u8> { (0..length).map(|index| (index * 7 + index / 251) as u8).collect() }

    #[test]
    fn images_leave_the_body_and_come_back_the_same() {
        let budget = budget();
        for (length, size) in [(SHORTEST, 4096), (SHORTEST + 1, 1000), (3 * SHORTEST + 2, 1 << 20), (SHORTEST, 7)] {
            let first = picture(length);
            // Google writes the padding as an escape.
            let encoded = STANDARD.encode(&first).replace('=', "\\u003d");
            let second = STANDARD.encode(picture(SHORTEST * 2));
            let body = format!(r#"{{"candidates":[{{"content":{{"parts":[{{"text":"\"data\":\"A\\"}},{{"inlineData":{{"data" : "{encoded}","mimeType":"image/png"}}}},{{"inlineData":{{"mimeType":"image/png","data":"{second}"}}}}]}}}}]}}"#);
            let (mut images, kept) = read(&body, size, &budget);
            assert!(kept.len() < 512, "{length} {size}: {}", kept.len());
            let reply: serde_json::Value = serde_json::from_str(&kept).unwrap();
            let parts = &reply["candidates"][0]["content"]["parts"];
            assert_eq!(parts[0]["text"], "\"data\":\"A\\");
            for (part, expected) in [(&parts[1], first), (&parts[2], picture(SHORTEST * 2))] {
                let data = as_text(part["inlineData"]["data"].as_str().unwrap(), &budget).unwrap();
                let ImageData::Bytes { data, .. } = images.take(data).unwrap() else { panic!("{length} {size}: the image stayed in the body") };
                assert!(data == expected, "{length} {size}");
            }
        }
    }

    #[test]
    fn a_body_without_a_long_image_and_a_reply_with_a_tool_call_stay_whole() {
        let budget = budget();
        let long = STANDARD.encode(picture(SHORTEST + 1));
        for body in [
            r#"{"data":"QUJDRA==","other":"data","data":["data"],"data":{"data":"not base64"}}"#.to_owned(),
            r#"{"data":"QUJDR"#.to_owned(),
            format!(r#"{{"text":"{long}","data":"QUI"}}"#),
            format!(r#"{{"parts":[{{"inlineData":{{"data":"{long}"}}}},{{"functionCall":{{"name":"look","args":{{"data":"{long}\n"}}}}}}]}}"#),
        ] {
            for size in [5, 1 << 16] { assert!(read(&body, size, &budget).1 == body, "{}", &body[..32.min(body.len())]); }
        }
    }

    #[test]
    fn a_value_that_is_not_an_image_is_refused_as_before() {
        let budget = budget();
        let long = STANDARD.encode(picture(SHORTEST));
        for rest in ["A", "=", "==", "AA=A", "!"] {
            let (mut images, kept) = read(&format!(r#"{{"data":"{long}{rest}"}}"#), 4096, &budget);
            let reply: serde_json::Value = serde_json::from_str(&kept).unwrap();
            assert!(images.take(as_text(reply["data"].as_str().unwrap(), &budget).unwrap()).is_err(), "{rest}");
        }
    }
}
