//! `risunestCheckLuaSyntax`: compiles trigger Lua the way the host loads it, without running it.
use super::lua_edit::wrapper;
use crate::native_generation::prepare::PREPARATION_LIMITS;
use regex::{Captures, Regex};
use risunest_ir::{json::parse_json, num::number_to_text, Budget, Value};
use risunest_native_lua_experimental::{compile_message, js_source_bytes, js_string_units};
use serde::Serialize;
use std::sync::{atomic::AtomicBool, Arc, LazyLock};

#[derive(Debug, Default, PartialEq, Serialize)]
pub(crate) struct Verdict {
    ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    message: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    line: Option<usize>,
}

// The chunk position Lua puts before a message, and the lines its compiler names inside one.
static LINE_REFERENCE: LazyLock<Regex> = LazyLock::new(|| Regex::new(concat!("(", r#"\[string "\.\.\."\]:"#,
    r"|unfinished long (?:string|comment) \(starting at line ",
    r"| expected \(to close '[^'\n]+' at line ",
    r"|\(limit is [0-9]+\) in function at line ",
    r"|break outside loop at line ",
    r"|for <goto> at line ",
    r"|<goto [^>\n]+> at line ",
    r"|already defined on line ", ")([0-9]+)")).expect("fixed Lua line pattern"));

/// Counts lines the way Lua's lexer does: \n, \r, \r\n and \n\r each end one line.
fn line_count(source: &[u16]) -> usize {
    let mut lines = 1;
    let mut index = 0;
    while let Some(&unit) = source.get(index) {
        index += 1;
        if unit != 10 && unit != 13 { continue; }
        lines += 1;
        if source.get(index).is_some_and(|&next| (next == 10 || next == 13) && next != unit) { index += 1; }
    }
    lines
}

/// Rewrites the line numbers in a message about a wrapped script to count from the script's first line.
fn script_line_numbers(message: &str, leading: usize, budget: &Budget) -> String {
    LINE_REFERENCE.replace_all(message, |found: &Captures| {
        // The quoted part of a message can hold any digits, so the difference is a JS number.
        let line = found[2].parse::<f64>().unwrap_or(f64::INFINITY) - leading as f64;
        match number_to_text(line, budget) {
            Ok(line_text) if line > 0.0 => format!("{}{}", &found[1], line_text.as_unicode().unwrap_or_default()),
            _ => found[0].to_owned(),
        }
    }).into_owned()
}

/// The script line a message about a wrapped script starts with, if it names one in the script.
fn script_line(message: &str, leading: usize) -> Option<usize> {
    let position = message.strip_prefix(r#"[string "..."]:"#)?;
    let line = position[..position.find(':')?].parse::<usize>().ok()?;
    line.checked_sub(leading).filter(|line| *line > 0)
}

fn check(source: &[u16], budget: &Budget) -> Result<Verdict, String> {
    let (prefix, suffix) = wrapper()?;
    // The wrapped script is converted as a whole: a lead surrogate that ends the script takes the wrapper's next unit.
    let chunk: Vec<u16> = prefix.encode_utf16().chain(source.iter().copied()).chain(suffix.encode_utf16()).collect();
    let Some(message) = compile_message(&js_source_bytes(&chunk)).map_err(|error| error.to_string())? else {
        return Ok(Verdict { ok: true, ..Verdict::default() });
    };
    let message = String::from_utf16_lossy(&js_string_units(&message));
    let leading = prefix.matches('\n').count();
    // The wrapper ends the script with a newline, so an error at the end of the text names the line after it.
    let last = line_count(source);
    let line = script_line(&message, leading).map(|line| if line == last + 1 { last } else { line }).filter(|line| *line <= last);
    Ok(Verdict { ok: false, message: Some(script_line_numbers(&message, leading, budget)), line })
}

/// `source` is the JSON text of the script, which can hold the isolated surrogates a command string cannot.
fn check_json(source: &str) -> Result<Verdict, String> {
    let budget = Budget::new(PREPARATION_LIMITS, Arc::new(AtomicBool::new(false))).map_err(|error| format!("{error:?}"))?;
    match parse_json(source, &budget) {
        Ok(Value::Text(text)) => check(&text.units().collect::<Vec<_>>(), &budget),
        _ => Err("invalid Lua source".into()),
    }
}

#[tauri::command]
pub(crate) async fn native_script_check_syntax(source: String) -> Result<Verdict, String> { let _command = risunest_ir::wait_span!("cmd:native_script_check_syntax");
    let checked = tauri::async_runtime::spawn_blocking(move || check_json(&source)).await
        .unwrap_or_else(|_| Err("the Lua syntax check stopped".into()));
    crate::native_log::logged("native_script_check_syntax", checked)
}

#[cfg(test)]
#[path = "lua_syntax_tests.rs"]
mod tests;
