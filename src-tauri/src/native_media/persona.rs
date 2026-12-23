use super::ipc::MAX_NATIVE_MEDIA_TRANSFER_BYTES;
use crate::native_file_jobs::character_png_export::{
    base64_text_length, encode_portrait, serialized_json_length, visit_png_chunks,
    write_base64_json_text_chunk, PngExportLimits, PNG_SIGNATURE,
};
use base64::{engine::general_purpose::STANDARD, read::DecoderReader};
use image::{DynamicImage, Rgba, RgbaImage};
use serde::{Deserialize, Serialize};
use std::io::BufReader;

// Match the native persistence request ceiling for persona records.
pub(super) const MAX_PERSONA_METADATA_BYTES: usize = 64 * 1024 * 1024;
const INVALID_PNG: &str = "Invalid persona PNG";
const INVALID_CARD: &str = "Invalid persona metadata";
const LARGE_CARD: &str = "Persona metadata exceeds the PNG card limit";
const LARGE_PNG: &str = "Persona PNG exceeds the transfer limit";

#[derive(Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PersonaCard {
    #[serde(default)]
    pub(super) name: String,
    #[serde(default)]
    pub(super) persona_prompt: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) note: Option<String>,
}

impl PersonaCard {
    fn has_data(&self) -> bool {
        !self.name.is_empty() && !self.persona_prompt.is_empty()
    }
}

pub(super) fn import_png(data: &[u8]) -> Result<Option<PersonaCard>, String> {
    let mut first = None;
    visit_png_chunks(data, |kind, payload, _| {
        if kind == *b"tEXt" && first.is_none() {
            first = payload.strip_prefix(b"persona\0");
        }
    }).map_err(|_| INVALID_PNG)?;
    let Some(encoded) = first.filter(|value| !value.is_empty()) else {
        return Ok(None);
    };

    if encoded.len() % 4 != 0 {
        return Err(INVALID_CARD.to_owned());
    }
    let padding = usize::from(encoded.ends_with(b"=")) + usize::from(encoded.ends_with(b"=="));
    if encoded.len() / 4 * 3 - padding > MAX_PERSONA_METADATA_BYTES {
        return Err(LARGE_CARD.to_owned());
    }
    let reader = BufReader::new(DecoderReader::new(encoded, &STANDARD));
    let card: PersonaCard = serde_json::from_reader(reader).map_err(|_| INVALID_CARD)?;
    Ok(card.has_data().then_some(card))
}

pub(super) fn export_png(icon: Option<&[u8]>, card: &PersonaCard) -> Result<Vec<u8>, String> {
    if !card.has_data() {
        return Err(INVALID_CARD.to_owned());
    }
    let length = serialized_json_length(card).map_err(|_| INVALID_CARD)?;
    if length > MAX_PERSONA_METADATA_BYTES {
        return Err(LARGE_CARD.to_owned());
    }
    let default_icon;
    let png = match icon {
        Some(icon) => icon,
        None => {
            let image = RgbaImage::from_pixel(256, 256, Rgba([100, 116, 139, 255]));
            default_icon = encode_portrait(DynamicImage::ImageRgba8(image), PngExportLimits::default())
                .map_err(|_| "Cannot encode the default persona icon")?;
            &default_icon
        }
    };

    let limit = MAX_NATIVE_MEDIA_TRANSFER_BYTES as usize;
    if png.len() > limit {
        return Err(LARGE_PNG.to_owned());
    }
    let added = base64_text_length("persona", length as u64).map_err(|_| LARGE_CARD)? as usize + 12;
    let mut output = Vec::new();
    output.try_reserve_exact((png.len() + added).min(limit))
        .map_err(|_| "Cannot allocate the persona PNG")?;
    output.extend_from_slice(PNG_SIGNATURE);
    let mut end = &[][..];
    // The persona writer replaces every tEXt chunk, including unrelated keywords.
    visit_png_chunks(png, |kind, _, raw| {
        if kind == *b"IEND" {
            end = raw;
        } else if kind != *b"tEXt" {
            output.extend_from_slice(raw);
        }
    }).map_err(|_| INVALID_PNG)?;
    if output.len() + added + end.len() > limit {
        return Err(LARGE_PNG.to_owned());
    }
    write_base64_json_text_chunk(&mut output, "persona", card, length, &|| false)
        .map_err(|_| "Cannot write persona metadata")?;
    output.extend_from_slice(end);
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::native_media::tests::{encoded_fixture, png_chunk};
    use image::ImageFormat;

    const RECORD: &[u8] = b"persona\0eyJuYW1lIjoi7ISc7Jyk8J+MsSIsInBlcnNvbmFQcm9tcHQiOiJxdW90ZSBcIlxuaGVsbG8iLCJub3RlIjoi66mU66qoIn0=";

    fn card() -> PersonaCard {
        PersonaCard {
            name: "서윤🌱".to_owned(),
            persona_prompt: "quote \"\nhello".to_owned(),
            note: Some("메모".to_owned()),
        }
    }

    fn icon(chunks: &[Vec<u8>]) -> Vec<u8> {
        let mut png = encoded_fixture(ImageFormat::Png, 3, 2);
        let end = png.split_off(png.len() - 12);
        for chunk in chunks {
            png.extend_from_slice(chunk);
        }
        png.extend_from_slice(&end);
        png
    }

    #[test]
    fn persona_import_uses_first_record_and_rejects_corruption() {
        let record = png_chunk(b"tEXt", RECORD);
        let unrelated = png_chunk(b"tEXt", b"personality\0ignore");
        let invalid = png_chunk(b"tEXt", b"persona\0!!!!");
        let mut png = icon(&[unrelated.clone(), record.clone(), invalid.clone()]);
        assert_eq!(import_png(&png).unwrap(), Some(card()));
        assert!(import_png(&png[..png.len() - 1]).is_err());
        *png.last_mut().unwrap() ^= 1;
        assert!(import_png(&png).is_err());
        assert!(import_png(&icon(&[invalid])).is_err());
        assert!(import_png(&icon(&[png_chunk(b"tEXt", b"persona\0ew==")])).is_err());
        assert_eq!(import_png(&icon(&[unrelated])).unwrap(), None);
        for empty in [
            b"persona\0".as_slice(),
            b"persona\0eyJuYW1lIjoiIiwicGVyc29uYVByb21wdCI6ImhlbGxvIn0=",
            b"persona\0eyJuYW1lIjoieCJ9",
        ] {
            let png = icon(&[png_chunk(b"tEXt", empty), record.clone()]);
            assert_eq!(import_png(&png).unwrap(), None);
        }
    }

    #[test]
    fn persona_export_keeps_non_text_chunks_and_replaces_text() {
        let caption = png_chunk(b"iTXt", b"caption\0\0\0\0\0preserved");
        let source = icon(&[
            png_chunk(b"tEXt", b"persona\0old"),
            caption.clone(),
            png_chunk(b"tEXt", b"chara\0old"),
        ]);
        let expected = icon(&[caption, png_chunk(b"tEXt", RECORD)]);
        assert_eq!(export_png(Some(&source), &card()).unwrap(), expected);
        assert!(export_png(Some(&source[..source.len() - 1]), &card()).is_err());
    }
}
