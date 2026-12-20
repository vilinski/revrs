//! Small shared helpers: durations, lenient JSON decoding, one-line text shaping, cancellation.

use serde::{Deserialize, Deserializer};
use serde_json::Value;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

/// Sanity bound on one event's text, in chars. Clipping to a terminal width is the renderer's job.
pub const TEXT_LIMIT: usize = 2000;

/// Parses `2m`, `30s`, `1h30m`, `500ms`, `0`. The vocabulary the config file uses.
pub fn parse_duration(s: &str) -> Result<Duration, String> {
    let s = s.trim();
    if s == "0" {
        return Ok(Duration::ZERO);
    }
    let (mut total, mut num, mut seen) = (0f64, String::new(), false);
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c.is_ascii_digit() || c == '.' {
            num.push(c);
            continue;
        }
        let mut unit = c.to_string();
        if (c == 'm' || c == 'u' || c == 'n') && chars.peek() == Some(&'s') {
            unit.push(chars.next().unwrap());
        }
        let n: f64 = num.parse().map_err(|_| format!("invalid duration {s:?}"))?;
        num.clear();
        total += n * match unit.as_str() {
            "h" => 3600.0,
            "m" => 60.0,
            "s" => 1.0,
            "ms" => 1e-3,
            "us" => 1e-6,
            "ns" => 1e-9,
            _ => return Err(format!("invalid duration {s:?}: unknown unit {unit:?}")),
        };
        seen = true;
    }
    if !num.is_empty() || !seen {
        return Err(format!("invalid duration {s:?}: want a number with a unit, such as 2m or 30s"));
    }
    Duration::try_from_secs_f64(total).map_err(|_| format!("invalid duration {s:?}: out of range"))
}

/// Renders a duration for a log line: `2m0s`, `5m30s`, `450ms`.
pub fn fmt_duration(d: Duration) -> String {
    let ms = d.as_millis();
    if ms == 0 {
        return "0s".into();
    }
    if ms < 1000 {
        return format!("{ms}ms");
    }
    let secs = d.as_secs();
    let (h, m, s) = (secs / 3600, secs % 3600 / 60, secs % 60);
    match (h, m) {
        (0, 0) => format!("{s}s"),
        (0, _) => format!("{m}m{s}s"),
        _ => format!("{h}h{m}m{s}s"),
    }
}

/// Folds a multi-line block onto one line. Taking only the first line would drop the body of anything
/// that opens with a lead-in.
pub fn flatten(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Bounds text at [`TEXT_LIMIT`] chars without splitting one.
pub fn clamp(s: &str) -> String {
    match s.char_indices().nth(TEXT_LIMIT) {
        None => s.to_string(),
        Some((i, _)) => format!("{}...", &s[..i]),
    }
}

/// Keeps the last two elements of a path; the leading directories are the same for every file in a review.
pub fn short_path(p: &str) -> String {
    let parts: Vec<&str> = p.split('/').collect();
    if parts.len() <= 2 {
        return p.to_string();
    }
    parts[parts.len() - 2..].join("/")
}

/// Input keys worth showing beside a tool's name, most specific first. Lowercase: agy spells its
/// parameters in PascalCase and the lookup folds case.
const TOOL_ARG_KEYS: [&str; 8] = ["file_path", "pattern", "command", "commandline", "path", "query", "description", "url"];

/// Picks the one tool-input value worth showing next to the tool's name.
pub fn tool_arg(input: &Value) -> String {
    let Some(obj) = input.as_object() else { return String::new() };
    for key in TOOL_ARG_KEYS {
        let hit = obj.iter().find(|(k, _)| k.to_lowercase() == key).and_then(|(_, v)| v.as_str());
        let Some(val) = hit else { continue };
        if val.trim().is_empty() {
            continue;
        }
        let mut val = flatten(val);
        if key == "file_path" || key == "path" {
            val = short_path(&val);
        }
        return clamp(&val);
    }
    String::new()
}

/// The answer in prose output: the first complete top-level JSON object carrying `key`, else the first
/// complete object of any shape. Prose around an answer may quote an object of its own — a snippet, a
/// sample — and taking that one would read as a process that answered something else.
pub fn json_answer(raw: &str, key: &str) -> Option<String> {
    let (mut i, mut fallback) = (0, None);
    while let Some(off) = raw[i..].find('{') {
        let at = i + off;
        match json_prefix(&raw[at..]) {
            Prefix::Truncated => break,
            Prefix::Invalid => i = at + 1,
            Prefix::Complete(n) => {
                let text = &raw[at..at + n];
                if key.is_empty() || serde_json::from_str::<Value>(text).is_ok_and(|v| v.get(key).is_some()) {
                    return Some(text.to_string());
                }
                fallback.get_or_insert_with(|| text.to_string());
                // a nested object is part of this one, never an answer of its own
                i = at + n;
            }
        }
    }
    fallback
}

pub enum Prefix {
    Complete(usize),
    Truncated,
    Invalid,
}

/// Decodes one JSON value from the start of `s` and reports how many bytes it took.
pub fn json_prefix(s: &str) -> Prefix {
    let mut it = serde_json::Deserializer::from_str(s).into_iter::<serde::de::IgnoredAny>();
    match it.next() {
        Some(Ok(_)) => Prefix::Complete(it.byte_offset()),
        Some(Err(e)) if e.is_eof() => Prefix::Truncated,
        _ => Prefix::Invalid,
    }
}

/// A string field that tolerates `null` and scalars: codex and opencode have no schema enforcing types.
pub fn de_str<'de, D: Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    Ok(match Value::deserialize(d)? {
        Value::String(s) => s,
        Value::Null => String::new(),
        Value::Number(n) => n.to_string(),
        Value::Bool(b) => b.to_string(),
        other => other.to_string(),
    })
}

/// An integer field that tolerates `null`, a float or a numeric string.
pub fn de_int<'de, D: Deserializer<'de>>(d: D) -> Result<i64, D::Error> {
    Ok(match Value::deserialize(d)? {
        Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|f| f.round() as i64)).unwrap_or(0),
        Value::String(s) => s.trim().parse::<f64>().map(|f| f.round() as i64).unwrap_or(0),
        _ => 0,
    })
}

/// A string list that tolerates `null`, a bare string, and non-string members.
pub fn de_strs<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<String>, D::Error> {
    Ok(match Value::deserialize(d)? {
        Value::Array(a) => a.into_iter().filter_map(|v| v.as_str().map(str::to_string)).collect(),
        Value::String(s) if !s.is_empty() => vec![s],
        _ => Vec::new(),
    })
}

/// Run-wide cancellation: set once by a signal, read by every wait loop.
#[derive(Clone, Default)]
pub struct Cancel {
    flag: Arc<AtomicBool>,
}

impl Cancel {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn cancel(&self) {
        self.flag.store(true, Ordering::SeqCst);
    }
    pub fn is_set(&self) -> bool {
        self.flag.load(Ordering::SeqCst)
    }
    /// What a canceled run reports as its reason. A signal is the only thing that cancels one.
    pub fn cause(&self) -> &'static str {
        "interrupted by a signal"
    }
    /// The shared flag, for `signal_hook::flag::register`.
    pub fn flag(&self) -> Arc<AtomicBool> {
        self.flag.clone()
    }
    /// Sleeps for `d` unless canceled first. Returns false when the wait was cut short.
    pub fn sleep(&self, d: Duration) -> bool {
        let end = std::time::Instant::now() + d;
        loop {
            if self.is_set() {
                return false;
            }
            let now = std::time::Instant::now();
            if now >= end {
                return true;
            }
            std::thread::sleep((end - now).min(Duration::from_millis(50)));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations() {
        assert_eq!(parse_duration("2m").unwrap(), Duration::from_secs(120));
        assert_eq!(parse_duration("1h30m").unwrap(), Duration::from_secs(5400));
        assert_eq!(parse_duration("500ms").unwrap(), Duration::from_millis(500));
        assert_eq!(parse_duration("0s").unwrap(), Duration::ZERO);
        assert!(parse_duration("12").is_err());
        assert!(parse_duration("3x").is_err());
        assert!(parse_duration("10000000000000000h").is_err(), "out-of-range duration must error, never panic");
        assert_eq!(fmt_duration(Duration::from_secs(300)), "5m0s");
    }

    #[test]
    fn json_object_search() {
        assert_eq!(json_answer("noise {\"a\":{\"b\":1}} tail", "").unwrap(), "{\"a\":{\"b\":1}}");
        // a truncated answer must not yield its nested object
        assert!(json_answer("{\"findings\":[{\"x\":1}", "").is_none());
        // a brace in prose is skipped
        assert_eq!(json_answer("use {x} then {\"k\":2}", "").unwrap(), "{\"k\":2}");
    }

    #[test]
    fn answer_is_the_object_of_the_asked_shape() {
        let raw = "I checked `{\"a\": 1}` first.\n{\"findings\": []}\n";
        assert_eq!(json_answer(raw, "findings").unwrap(), "{\"findings\": []}");
        assert_eq!(json_answer(raw, "").unwrap(), "{\"a\": 1}");
        // nothing of the asked shape: the first object is returned and the caller rejects its shape
        assert_eq!(json_answer("{\"other\": {\"findings\": []}}", "findings").unwrap(), "{\"other\": {\"findings\": []}}");
        assert!(json_answer("{\"findings\": [{\"x\":", "findings").is_none());
    }

    #[test]
    fn tool_args_fold_case_and_shorten_paths() {
        let v = serde_json::json!({"Path": "/a/b/c/d.go"});
        assert_eq!(tool_arg(&v), "c/d.go");
        let v = serde_json::json!({"description": "x", "command": "ls\n -la"});
        assert_eq!(tool_arg(&v), "ls -la");
    }
}
