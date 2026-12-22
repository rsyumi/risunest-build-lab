use super::{
    chat_speaker, check_export_cancelled, for_each_message, into_object, template_text, write_conversation,
    Connection, ReadTarget, StoreError, StoreResult,
};
use crate::persistent_store::query;
use rusqlite::{params, OptionalExtension};
use serde_json::Value;
use std::borrow::Cow;
use std::io::{self, BufWriter, Seek, Write};
use std::path::Path;

const PAGE_ROWS: usize = 32;
const PAGE_BYTES: usize = 128 * 1024;

// Escape text nodes, including the JSON read back through .idat.textContent.
struct HtmlText<'a>(&'a mut dyn Write);

impl Write for HtmlText<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let mut start = 0;
        for (index, byte) in bytes.iter().enumerate() {
            let entity: &[u8] = match byte {
                b'&' => b"&amp;",
                b'<' => b"&lt;",
                b'>' => b"&gt;",
                _ => continue,
            };
            self.0.write_all(&bytes[start..index])?;
            self.0.write_all(entity)?;
            start = index + 1;
        }
        self.0.write_all(&bytes[start..])?;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

pub(crate) fn write_chat_html(
    connection: &Connection,
    target: &ReadTarget,
    character_id: &str,
    conversation_id: &str,
    user_name: &str,
    owned_directory: &Path,
    writer: &mut dyn Write,
    is_cancelled: &impl Fn() -> bool,
    mut render: impl FnMut(&str, &[String], usize, usize) -> StoreResult<Vec<String>>,
) -> StoreResult<()> {
    check_export_cancelled(is_cancelled)?;
    let generation = &target.generation;
    let metadata = query::read_conversation_metadata(connection, character_id, conversation_id, target)?
        .ok_or_else(|| StoreError::Validation { message: "pinned conversation does not exist".to_owned() })?.value;
    let conversation = into_object(metadata.conversation, "Conversation detail must be an object")?;
    if conversation.get("id").and_then(Value::as_str) != Some(conversation_id) {
        return Err(StoreError::Validation { message: "pinned conversation identity changed".to_owned() });
    }
    let total = usize::try_from(metadata.total_messages).map_err(|_| StoreError::Validation {
        message: "invalid conversation size".to_owned(),
    })?;
    let greeting = match conversation.get("fmIndex") {
        None | Some(Value::Null) => Some(("alternateGreetings", Some(0))),
        Some(index) if index.as_f64() == Some(-1.0) => Some(("firstMessage", None)),
        Some(index) => index.as_f64()
            .filter(|i| *i >= 0.0 && *i <= u32::MAX as f64 && i.fract() == 0.0)
            .map(|i| ("alternateGreetings", Some(i as usize))),
    };
    let character: Option<(String, Option<String>)> = connection.query_row(
        "SELECT name, archived_object FROM characters
         WHERE generation = ?1 AND character_id = ?2",
        params![generation, character_id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    ).optional()?;
    let Some((name, archive)) = character else {
        return Err(StoreError::Validation { message: "pinned character does not exist".to_owned() });
    };
    if archive.is_some() { return Err(super::super::archive::archived_error(character_id)); }
    let greeting = match greeting {
        Some((field, index)) => super::character_field(connection, generation, character_id, field)?
            .and_then(|mut value| match index {
                Some(index) => value.get_mut(index).map(Value::take),
                None => Some(value),
            }),
        None => None,
    };
    let greeting = greeting.as_ref().filter(|value| !value.is_null())
        .map(|value| template_text(Some(value)).into_owned()).unwrap_or_default();

    // Translation sees the messages before the greeting, which appears first in the file.
    let mut body = tempfile::tempfile_in(owned_directory)?;
    {
        let mut output = BufWriter::new(super::CancellationAwareWriter { file: &mut body, is_cancelled });
        let mut start = 0;
        let mut write_page = |markdown: &mut Vec<String>, names: &mut Vec<Cow<'_, str>>| -> StoreResult<()> {
            if markdown.is_empty() { return Ok(()); }
            check_export_cancelled(is_cancelled)?;
            let rendered = render(&name, markdown, start, total)?;
            check_export_cancelled(is_cancelled)?;
            if rendered.len() != markdown.len() {
                return Err(StoreError::Validation { message: "incomplete HTML render page".to_owned() });
            }
            for (speaker, html) in names.drain(..).zip(rendered) {
                output.write_all(b"<div class=\"chat\">\n                    <h2>")?;
                HtmlText(&mut output).write_all(speaker.as_bytes())?;
                write!(output, "</h2>\n                    <div>{html}</div>\n                </div>")?;
            }
            start += markdown.len();
            markdown.clear();
            Ok(())
        };
        let mut speaker = connection.prepare_cached(
            "SELECT name FROM characters WHERE generation = ?1 AND character_id = ?2",
        )?;
        let mut names = Vec::with_capacity(PAGE_ROWS);
        let mut markdown = Vec::with_capacity(PAGE_ROWS);
        let mut bytes: usize = 0;
        for_each_message(connection, generation, character_id, conversation_id, is_cancelled, |_, mut message| {
            let text = match message.get_mut("data").map(Value::take) {
                Some(Value::String(text)) => text,
                Some(value) => template_text(Some(&value)).into_owned(),
                None => String::new(),
            };
            // Keep one oversized message intact for Markdown and translation.
            if markdown.len() == PAGE_ROWS || bytes.saturating_add(text.len()) > PAGE_BYTES {
                write_page(&mut markdown, &mut names)?;
                bytes = 0;
            }
            names.push(chat_speaker(&mut speaker, generation, &message, &name, user_name)?);
            bytes += text.len();
            markdown.push(text);
            Ok(())
        })?;
        write_page(&mut markdown, &mut names)?;
        output.flush()?;
        if start != total {
            return Err(StoreError::Validation { message: "pinned message count changed".to_owned() });
        }
    }
    check_export_cancelled(is_cancelled)?;
    let greeting = render(&name, &[greeting], total, total)?;
    check_export_cancelled(is_cancelled)?;
    let [greeting] = greeting.as_slice() else {
        return Err(StoreError::Validation { message: "incomplete HTML greeting".to_owned() });
    };
    writer.write_all(br#"
                <!DOCTYPE html>
                <html>
                    <head>
                        <title>"#)?;
    HtmlText(writer).write_all(name.as_bytes())?;
    writer.write_all(br#" Chat</title>
                        <style>
                            body{
                                font-family: Arial, sans-serif;
                                display: flex;
                                justify-content: center;
                            }
                            .container{
                                max-width: 800px;
                                padding: 1rem;
                                border-radius: 10px;
                                display: flex;
                                flex-direction: column;
                                gap: 1rem;
                            }
                            .chat{
                                background: #f0f0f0;
                                padding: 1rem;
                                border-radius: 10px;
                                display: flex;
                                flex-direction: column;
                            }
                            .idat{
                                display: none;
                            }
                            h2{
                                margin: 0;
                            }
                            .chat div{
                                margin-top: 0.5rem;
                                break-word: break-all;
                            }
                        </style>
                    </head>
                    <body>
                        <div class="container">
                            <div class="chat">
                                <h2>"#)?;
    HtmlText(writer).write_all(name.as_bytes())?;
    write!(writer, "</h2>\n                                <div>{greeting}</div>\n                            </div>\n                            ")?;
    body.rewind()?;
    io::copy(&mut body, writer)?;
    drop(body);
    writer.write_all(b"\n                        </div>\n                        <div class=\"idat\">")?;
    write_conversation(connection, generation, character_id, conversation_id, conversation, &mut HtmlText(writer), is_cancelled)?;
    writer.write_all(b"</div>\n                    </body>\n            ")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::persistent_store::PersistentStore;
    use serde_json::json;
    use tempfile::TempDir;

    fn fixture(messages: Vec<Value>) -> (TempDir, PersistentStore) {
        let directory = TempDir::new().unwrap();
        let mut store = PersistentStore::open(directory.path()).unwrap();
        let stage = store.replace_begin().unwrap().staging_id;
        store.replace_put_root(&stage, &json!({})).unwrap();
        store.replace_add_characters(&stage, &[
            json!({"type":"character","chaId":"lead","name":"A<&>","firstMessage":"first",
                "alternateGreetings":["zero","alternate"],"chats":[
                    {"id":"chat","fmIndex":1,"name":"Saved","note":"&lt; &quot; </div>","localLore":[],
                     "folderId":"folder","message":messages},
                ]}),
            json!({"type":"character","chaId":"other","name":"B & C","chats":[]}),
        ]).unwrap();
        store.replace_commit(&stage, None).unwrap();
        (directory, store)
    }

    #[test]
    fn chat_html_renders_bounded_pages_and_keeps_raw_snapshot() {
        let mut messages = vec![
            json!({"role":"user","data":"&lt;</div>","extra":{"unicode":"猫"}}),
            json!({"role":"char","saying":"other","data":"second"}),
            json!({"role":"char","saying":"missing","data":"third"}),
        ];
        messages.extend((3..=PAGE_ROWS).map(|index| json!({"role":"char","data":index.to_string()})));
        messages.push(json!({"role":"char","data":"x".repeat(PAGE_BYTES + 1)}));
        let (directory, store) = fixture(messages);
        let snapshot = store.read_conversation("lead", "chat", None).unwrap().unwrap().value;
        let (connection, target) = store.read_view(None).unwrap();
        let total_rows = snapshot["message"].as_array().unwrap().len();
        let mut output = Vec::new();
        let mut next = 0;
        write_chat_html(connection, &target, "lead", "chat", "U<1>", directory.path(), &mut output, &|| false,
            |name, texts, start, total| {
                assert_eq!(name, "A<&>");
                assert_eq!((start, total), (next, total_rows));
                assert!(texts.len() <= PAGE_ROWS);
                assert!(texts.len() == 1 || texts.iter().map(String::len).sum::<usize>() <= PAGE_BYTES);
                if start == total {
                    assert_eq!(texts, ["alternate"]);
                    return Ok(vec!["<b>greeting</b>".to_owned()]);
                }
                for text in texts {
                    assert_eq!(snapshot["message"][next]["data"], text.as_str());
                    next += 1;
                }
                Ok((start..next).map(|index| format!("<i>{index}</i>")).collect())
            },
        ).unwrap();
        let html = String::from_utf8(output).unwrap();
        let (visible, tail) = html.split_once("<div class=\"idat\">").unwrap();
        assert!(visible.contains("<title>A&lt;&amp;&gt; Chat</title>"));
        assert!(visible.contains("<h2>A&lt;&amp;&gt;</h2>"));
        assert!(visible.contains("<h2>U&lt;1&gt;</h2>"));
        assert!(visible.contains("<h2>B &amp; C</h2>"));
        assert!(visible.contains("<h2>Unknown Character</h2>"));
        let mut rest = visible.split_once("<b>greeting</b>").unwrap().1;
        for index in 0..total_rows {
            rest = rest.split_once(&format!("<i>{index}</i>")).unwrap().1;
        }
        let encoded = tail.split_once("</div>").unwrap().0;
        let decoded = encoded.replace("&lt;", "<").replace("&gt;", ">").replace("&amp;", "&");
        assert_eq!(serde_json::from_str::<Value>(&decoded).unwrap(), snapshot);
    }

    #[test]
    fn chat_html_aborts_incomplete_render_before_publication() {
        let (_directory, store) = fixture(vec![json!({"role":"char","data":"first"})]);
        let staging = TempDir::new().unwrap();
        let (connection, target) = store.read_view(None).unwrap();
        let mut output = Vec::new();
        let result = write_chat_html(connection, &target, "lead", "chat", "U", staging.path(), &mut output, &|| false,
            |_, _, start, total| Ok(if start == total { vec!["hello".to_owned()] } else { vec![] }),
        );
        assert!(result.is_err(), "an incomplete render must fail");
        assert!(output.is_empty());
        assert_eq!(std::fs::read_dir(staging.path()).unwrap().count(), 0);
    }
}
