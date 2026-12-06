//! Splits a leading `---` delimited YAML block from the body of a markdown file.

/// Returns `(meta, body)`. A file with no front matter is all body. CRLF is normalized first, or the
/// opening delimiter reads as `---\r` and the failure surfaces far from its cause.
pub fn split(input: &str) -> Result<(String, String), String> {
    const MARK: &str = "---";
    let text = input.replace("\r\n", "\n");
    let Some(rest) = text.strip_prefix("---\n") else {
        return Ok((String::new(), text));
    };
    // an empty block closes on the very first line, where the scan below has nothing to find
    if let Some(after) = rest.strip_prefix(MARK) {
        if after.is_empty() || after.starts_with('\n') {
            return Ok((String::new(), after.strip_prefix('\n').unwrap_or(after).to_string()));
        }
    }
    let mut off = 0;
    while let Some(i) = rest[off..].find("\n---") {
        let at = off + i;
        let after = at + 1 + MARK.len();
        if after == rest.len() || rest.as_bytes()[after] == b'\n' {
            let body = &rest[after..];
            return Ok((rest[..at + 1].to_string(), body.strip_prefix('\n').unwrap_or(body).to_string()));
        }
        off = at + 1;
    }
    Err("front matter is opened but never closed".into())
}

#[cfg(test)]
mod tests {
    use super::split;

    #[test]
    fn shapes() {
        assert_eq!(split("body only").unwrap(), (String::new(), "body only".into()));
        assert_eq!(split("---\na: 1\n---\nbody\n").unwrap(), ("a: 1\n".into(), "body\n".into()));
        assert_eq!(split("---\r\na: 1\r\n---\r\nbody").unwrap(), ("a: 1\n".into(), "body".into()));
        assert_eq!(split("---\n---\nbody").unwrap(), (String::new(), "body".into()));
        // a longer dash run inside the block is not a closing delimiter
        assert_eq!(split("---\na: 1\n----\nb: 2\n---\nx").unwrap().1, "x");
        assert!(split("---\na: 1\n").is_err());
    }
}
