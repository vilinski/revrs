//! The mechanical check of a finding's quoted evidence against the file it names.
//!
//! A finder is required to quote the offending source text verbatim. Looking that quote up costs no
//! tokens and settles three things a verifier would otherwise spend a model run on: whether the file
//! exists, whether the quoted code is in it, and which line it is actually on. Nothing is ever dropped
//! here — a review may be pinned to a commit the working tree is not at — the result is recorded on the
//! finding and the verifier is told.

use crate::finding::Finding;
use std::path::Path;

/// Files past this size are not read; the finding is left unchecked.
const MAX_FILE_BYTES: u64 = 4 << 20;

pub const OK: &str = "ok";
/// The quote was found, on a different line than the finder said; the line was corrected.
pub const MOVED: &str = "moved";
/// The quote occurs several times and none of them is at the claimed line; the line is left as reported.
pub const AMBIGUOUS: &str = "ambiguous";
/// The file is there and the quote is not in it.
pub const UNANCHORED: &str = "unanchored";
/// The file is not in the working tree.
pub const MISSING: &str = "missing";

#[derive(Default, Debug, PartialEq)]
pub struct Tally {
    pub ok: usize,
    pub moved: usize,
    pub ambiguous: usize,
    pub unanchored: usize,
    pub missing: usize,
}

impl Tally {
    pub fn summary(&self) -> Option<String> {
        let total = self.ok + self.moved + self.ambiguous + self.unanchored + self.missing;
        (total > 0).then(|| {
            format!(
                "evidence check over {total} findings: {} anchored, {} re-anchored to the quoted line, {} quoted text found only elsewhere and more than once, {} quote not in file, {} file not in the working tree",
                self.ok, self.moved, self.ambiguous, self.unanchored, self.missing
            )
        })
    }
}

pub fn check_all<'a>(workdir: &Path, findings: impl Iterator<Item = &'a mut Finding>) -> Tally {
    let mut tally = Tally::default();
    for f in findings {
        check(workdir, f);
        match f.anchor.as_str() {
            OK => tally.ok += 1,
            MOVED => tally.moved += 1,
            AMBIGUOUS => tally.ambiguous += 1,
            UNANCHORED => tally.unanchored += 1,
            MISSING => tally.missing += 1,
            _ => {}
        }
    }
    tally
}

/// Checks one finding and records the result in `anchor`, correcting `line` when the quote sits
/// elsewhere. A finding naming no file, or quoting nothing, is left unmarked.
pub fn check(workdir: &Path, f: &mut Finding) {
    let previously_moved = f.anchor == MOVED;
    f.anchor.clear();
    let quote: Vec<&str> = f.evidence.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    if f.file.trim().is_empty() || quote.is_empty() {
        return;
    }
    let path = workdir.join(f.file.trim());
    // a path that leaves the working tree is not opened: the file name came from a model
    let inside = match (std::fs::canonicalize(&path), std::fs::canonicalize(workdir)) {
        (Ok(p), Ok(root)) => p.starts_with(root),
        _ => false,
    };
    let readable = inside && std::fs::metadata(&path).is_ok_and(|m| m.is_file() && m.len() <= MAX_FILE_BYTES);
    let Some(text) = readable.then(|| std::fs::read(&path).ok()).flatten() else {
        f.anchor = MISSING.into();
        return;
    };
    let text = String::from_utf8_lossy(&text);
    let lines: Vec<&str> = text.lines().map(str::trim).collect();
    // every place the quote occurs: a single quoted line may be a fragment of its source line, a
    // multi-line quote must match consecutive lines
    let hits: Vec<usize> = (0..lines.len().saturating_sub(quote.len() - 1))
        .filter(|&i| if quote.len() == 1 { lines[i].contains(quote[0]) } else { quote.iter().enumerate().all(|(k, q)| lines[i + k] == *q) })
        .map(|i| i + 1)
        .collect();
    if hits.is_empty() {
        f.anchor = UNANCHORED.into();
        return;
    }
    let claimed_end = f.end_line.max(f.line);
    // anchored when the claimed range and an occurrence of the quote overlap; a line of 0 is a
    // file-level finding and is left alone
    let overlaps = |h: &usize| f.line <= (*h + quote.len() - 1) as i64 && claimed_end >= *h as i64;
    if f.line <= 0 || hits.iter().any(overlaps) {
        f.anchor = if previously_moved { MOVED } else { OK }.into();
        return;
    }
    // the line is corrected only when the quote can be in one place. A quote that occurs several
    // times — `return err`, a closing brace — says nothing about which one was meant, and moving
    // the finding to the nearest would replace a wrong line with a confidently wrong one.
    if let [only] = hits[..] {
        let delta = only as i64 - f.line;
        f.line = only as i64;
        if f.end_line > 0 {
            f.end_line += delta;
        }
        f.anchor = MOVED.into();
    } else {
        f.anchor = AMBIGUOUS.into();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn finding(file: &str, line: i64, evidence: &str) -> Finding {
        Finding { file: file.into(), line, evidence: evidence.into(), ..Default::default() }
    }

    #[test]
    fn anchors() {
        let dir = std::env::temp_dir().join(format!("revrs-anchor-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(dir.join("src/a.rs"), "mod a;\n\nfn f() {\n\tif x.is_none() {\n\t\treturn;\n\t}\n}\n\tif x.is_none() {\n").unwrap();

        let mut f = finding("src/a.rs", 4, "if x.is_none() {");
        check(&dir, &mut f);
        assert_eq!((f.anchor.as_str(), f.line), (OK, 4));

        // a quote found in two places, neither at the claimed line, moves nothing
        let mut f = finding("src/a.rs", 6, "if x.is_none() {");
        check(&dir, &mut f);
        assert_eq!((f.anchor.as_str(), f.line), (AMBIGUOUS, 6));
        // the claimed line is one of several occurrences: anchored
        let mut f = finding("src/a.rs", 8, "if x.is_none() {");
        check(&dir, &mut f);
        assert_eq!((f.anchor.as_str(), f.line), (OK, 8));

        let mut f = finding("src/a.rs", 40, "if x.is_none() {\n  return;");
        f.end_line = 42;
        check(&dir, &mut f);
        assert_eq!((f.anchor.as_str(), f.line, f.end_line), (MOVED, 4, 6));

        let mut f = finding("src/a.rs", 4, "if y.is_none() {");
        check(&dir, &mut f);
        assert_eq!((f.anchor.as_str(), f.line), (UNANCHORED, 4));

        for (file, want) in [("src/gone.rs", MISSING), ("../../../etc/passwd", MISSING), ("", "")] {
            let mut f = finding(file, 1, "root");
            check(&dir, &mut f);
            assert_eq!(f.anchor, want, "{file}");
        }
        let mut f = finding("src/a.rs", 0, "mod a;");
        check(&dir, &mut f);
        assert_eq!((f.anchor.as_str(), f.line), (OK, 0), "a file-level finding keeps line 0");
        let mut list = [finding("src/a.rs", 4, "if x.is_none() {"), finding("src/a.rs", 1, ""), finding("nope", 1, "x")];
        let t = check_all(&dir, list.iter_mut());
        assert_eq!(t, Tally { ok: 1, missing: 1, ..Default::default() });
        let _ = std::fs::remove_dir_all(&dir);
    }
}
