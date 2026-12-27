use std::fmt;

use imara_diff::InternedInput;
use imara_diff::{Algorithm, BasicLineDiffPrinter, Diff, UnifiedDiffConfig};

use super::tools::MAX_READ_BYTES;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EditError {
    Empty(&'static str),
    NotFound,
    TooLarge,
    NotUnique(usize),
    Hunk {
        index: usize,
        source: Box<EditError>,
    },
    Ambiguous {
        index: usize,
        lines: Vec<usize>,
    },
}

impl fmt::Display for EditError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty(m) => write!(f, "{m}"),
            Self::TooLarge => write!(f, "the edited file would exceed {MAX_READ_BYTES} bytes"),
            Self::NotFound => write!(
                f,
                "the text to replace was not found; read the file again and copy the exact \
                 current content"
            ),
            Self::NotUnique(n) => write!(
                f,
                "the text to replace matches at least {n} places; include more surrounding lines so the \
                 match is unique, or set replace_all"
            ),
            Self::Hunk { index, source } => write!(f, "edit {index}: {source}"),
            Self::Ambiguous { index, lines } => {
                write!(f, "edit {index}: the text to replace matches at lines ")?;
                for (i, line) in lines.iter().enumerate() {
                    if i > 0 {
                        f.write_str(", ")?;
                    }
                    write!(f, "{line}")?;
                }
                write!(
                    f,
                    "; add surrounding lines so the match is unique, or set replace_all"
                )
            }
        }
    }
}

impl std::error::Error for EditError {}

#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Hunk<'a> {
    pub old_text: &'a str,
    pub new_text: &'a str,
    #[serde(default)]
    pub replace_all: bool,
}

#[derive(Debug, Clone)]
pub struct Replacement {
    pub text: String,
    pub count: usize,
}

#[derive(Debug, Clone)]
pub struct MultiReplacement {
    pub text: String,
    pub counts: Vec<usize>,
}

fn snippet(s: &str, crlf: bool) -> std::borrow::Cow<'_, str> {
    if crlf && s.contains('\n') && !s.contains("\r\n") {
        s.replace('\n', "\r\n").into()
    } else {
        s.into()
    }
}

fn uses_crlf(text: &str) -> bool {
    text.contains("\r\n")
        && memchr::memchr_iter(b'\n', text.as_bytes())
            .all(|i| i > 0 && text.as_bytes()[i - 1] == b'\r')
}

pub fn apply(haystack: &str, old: &str, new: &str, all: bool) -> Result<Replacement, EditError> {
    if old.is_empty() {
        return Err(EditError::Empty("the text to replace is empty"));
    }
    if new.len() > MAX_READ_BYTES {
        return Err(EditError::TooLarge);
    }
    if old.len() > haystack.len() {
        return Err(EditError::NotFound);
    }
    let crlf = (old.contains('\n') || new.contains('\n')) && uses_crlf(haystack);
    let old = snippet(old, crlf);
    let new = snippet(new, crlf);
    if old == new {
        return Err(EditError::Empty(
            "the replacement is identical to the original",
        ));
    }
    let finder = memchr::memmem::Finder::new(old.as_bytes());
    let first = finder
        .find(haystack.as_bytes())
        .ok_or(EditError::NotFound)?;
    let count = if all {
        finder.find_iter(haystack.as_bytes()).count()
    } else {
        if finder.find(&haystack.as_bytes()[first + 1..]).is_some() {
            return Err(EditError::NotUnique(2));
        }
        1
    };
    let length = new
        .len()
        .checked_mul(count)
        .and_then(|n| n.checked_add(haystack.len() - count * old.len()))
        .filter(|&n| n <= MAX_READ_BYTES)
        .ok_or(EditError::TooLarge)?;
    let mut text = String::with_capacity(length);
    let mut cursor = 0;
    for start in finder.find_iter(haystack.as_bytes()) {
        text.push_str(&haystack[cursor..start]);
        text.push_str(&new);
        cursor = start + old.len();
    }
    text.push_str(&haystack[cursor..]);
    Ok(Replacement { text, count })
}

pub fn apply_many(haystack: &str, hunks: &[Hunk<'_>]) -> Result<MultiReplacement, EditError> {
    if hunks.is_empty() {
        return Err(EditError::Empty("no edits were given"));
    }
    let mut buffer = haystack.to_owned();
    let mut counts = Vec::with_capacity(hunks.len());
    for (i, hunk) in hunks.iter().enumerate() {
        let outcome = apply(&buffer, hunk.old_text, hunk.new_text, hunk.replace_all);
        match outcome {
            Ok(done) => {
                counts.push(done.count);
                buffer = done.text;
            }
            Err(EditError::NotUnique(n)) if n > 1 && !hunk.replace_all => {
                return Err(EditError::Ambiguous {
                    index: i + 1,
                    lines: ambiguous_lines(&buffer, hunk.old_text),
                });
            }
            Err(source) => {
                return Err(EditError::Hunk {
                    index: i + 1,
                    source: Box::new(source),
                });
            }
        }
    }
    Ok(MultiReplacement {
        text: buffer,
        counts,
    })
}

fn ambiguous_lines(haystack: &str, old: &str) -> Vec<usize> {
    let old = snippet(old, uses_crlf(haystack));
    let finder = memchr::memmem::Finder::new(old.as_bytes());
    let mut lines = Vec::new();
    let mut start = 0;
    let mut line = 1;
    while let Some(at) = finder.find(&haystack.as_bytes()[start..]) {
        let at = start + at;
        line += memchr::memchr_iter(b'\n', &haystack.as_bytes()[start..at]).count();
        lines.push(line);
        if lines.len() == 20 {
            break;
        }
        let Some(next) = memchr::memchr(b'\n', &haystack.as_bytes()[at..]) else {
            break;
        };
        start = at + next + 1;
        line += 1;
    }
    lines
}

pub fn unified(old: &str, new: &str, path: &str, context: u32) -> String {
    let input = InternedInput::new(old, new);
    let diff = Diff::compute(Algorithm::Histogram, &input);
    let printer = BasicLineDiffPrinter(&input.interner);
    let mut config = UnifiedDiffConfig::default();
    config.context_len(context);
    let body = diff.unified_diff(&printer, config, &input).to_string();
    if body.is_empty() {
        return String::new();
    }
    let mut out = String::with_capacity(body.len() + path.len() * 2 + 16);
    out.push_str("--- a/");
    out.push_str(path);
    out.push_str("\n+++ b/");
    out.push_str(path);
    out.push('\n');
    out.push_str(&body);
    out
}

pub fn diff_stats(diff: &str) -> (usize, usize) {
    let mut added = 0;
    let mut removed = 0;
    let mut headers = 2;
    for line in diff.lines() {
        if headers > 0 && (line.starts_with("+++") || line.starts_with("---")) {
            headers -= 1;
            continue;
        }
        if line.starts_with("@@") {
            headers = 0;
        }
        if line.starts_with('+') {
            added += 1;
        } else if line.starts_with('-') {
            removed += 1;
        }
    }
    (added, removed)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SRC: &str = "fn main() {\n    let a = 1;\n    let b = 2;\n    println!(\"{a}{b}\");\n}\n";

    #[test]
    fn crlf_files_keep_their_terminators() {
        let crlf = "one\r\ntwo\r\nthree\r\n";
        for (old, new) in [("one\ntwo\n", "X\nY\n"), ("one\ntwo", "X\nY")] {
            assert_eq!(
                apply(crlf, old, new, false).unwrap().text,
                "X\r\nY\r\nthree\r\n"
            );
        }
        assert_eq!(apply("a\nb\r", "b", "X", false).unwrap().text, "a\nX\r");
    }

    #[test]
    fn overlapping_line_blocks_do_not_abort_replace_all() {
        let r = apply("a\na\na\n", "a\na", "X", true).unwrap();
        assert_eq!(r.count, 1);
        assert_eq!(r.text, "X\na\n");
    }

    #[test]
    fn content_lines_that_look_like_headers_are_counted() {
        let diff = "--- a.txt\n+++ b.txt\n@@ -1 +1 @@\n--- removed\n+++ added\n";
        assert_eq!(diff_stats(diff), (1, 1));
    }

    #[test]
    fn mixed_line_endings_keep_their_own_terminators() {
        let text = "P\nQ\nP\r\nZ\n";
        let r = apply(text, "P", "R", true).unwrap();
        assert_eq!(r.text, "R\nQ\nR\r\nZ\n");
    }

    #[test]
    fn replace_all_is_complete_even_if_the_replacement_contains_the_needle() {
        let text = "a\n".repeat(2000);
        let r = apply(&text, "a", "aa", true).unwrap();
        assert_eq!(r.count, 2000);
        assert_eq!(r.text, "aa\n".repeat(2000));
        assert_eq!(
            apply(&text, "a", &"b".repeat(600), true).unwrap_err(),
            EditError::TooLarge
        );
    }

    #[test]
    fn exact_tier_replaces_a_unique_match() {
        let r = apply(SRC, "let a = 1;", "let a = 10;", false).unwrap();
        assert_eq!(r.count, 1);
        assert!(r.text.contains("let a = 10;"));
        assert!(r.text.contains("let b = 2;"));
    }

    #[test]
    fn ambiguous_matches_are_rejected_unless_replace_all() {
        let dup = "x = 1;\nx = 1;\n";
        assert!(matches!(
            apply(dup, "x = 1;", "x = 2;", false),
            Err(EditError::NotUnique(2))
        ));
        let r = apply(dup, "x = 1;", "x = 2;", true).unwrap();
        assert_eq!(r.count, 2);
        assert_eq!(r.text, "x = 2;\nx = 2;\n");
    }

    #[test]
    fn exact_matching_does_not_change_literals_or_ignore_indentation() {
        for (text, old) in [
            (SRC, "let a = 1;\nlet b = 2;"),
            ("say(\"a  b\")", "say(\"a b\")"),
        ] {
            assert_eq!(
                apply(text, old, "x", false).unwrap_err(),
                EditError::NotFound
            );
        }
        assert_eq!(
            apply("aaa", "aa", "x", false).unwrap_err(),
            EditError::NotUnique(2)
        );
    }

    #[test]
    fn missing_text_is_reported_precisely() {
        assert_eq!(
            apply(SRC, "let z = 9;", "x", false).unwrap_err(),
            EditError::NotFound
        );
        assert!(matches!(
            apply(SRC, "", "x", false),
            Err(EditError::Empty(_))
        ));
        assert!(matches!(
            apply(SRC, "let a = 1;", "let a = 1;", false),
            Err(EditError::Empty(_))
        ));
    }

    #[test]
    fn replacement_preserves_the_rest_of_the_file() {
        let r = apply(
            SRC,
            "println!(\"{a}{b}\");",
            "eprintln!(\"{a}{b}\");",
            false,
        )
        .unwrap();
        assert!(r.text.starts_with("fn main() {\n    let a = 1;"));
        assert!(r.text.ends_with("}\n"));
    }

    #[test]
    fn unified_diff_renders_headers_and_counts() {
        let d = unified("a\nb\nc\n", "a\nB\nc\n", "src/x.rs", 1);
        assert!(d.starts_with("--- a/src/x.rs\n+++ b/src/x.rs\n@@"), "{d}");
        assert!(d.contains("-b\n"), "{d}");
        assert!(d.contains("+B\n"), "{d}");
        let (added, removed) = diff_stats(&d);
        assert_eq!((added, removed), (1, 1));
        assert_eq!(unified("same\n", "same\n", "x", 3), "");
    }

    #[test]
    fn exact_offsets_survive_non_ascii_prefixes() {
        let text = "// hello café\nfn main() { let  a = 1; }\n";
        let r = apply(text, "let  a = 1;", "let a = 2;", false).unwrap();
        assert_eq!(r.text, "// hello café\nfn main() { let a = 2; }\n");
    }

    #[test]
    fn utf8_boundaries_are_respected() {
        let text = "hello café\nsecond café\n";
        let r = apply(text, "second café", "third café", false).unwrap();
        assert_eq!(r.text, "hello café\nthird café\n");
    }

    #[test]
    fn many_hunks_apply_sequentially_on_one_buffer() {
        let hunks = [
            Hunk {
                old_text: "let a = 1;",
                new_text: "let a = 2;",
                replace_all: false,
            },
            Hunk {
                old_text: "let a = 2;",
                new_text: "let a = 3;",
                replace_all: false,
            },
        ];
        let r = apply_many(SRC, &hunks).unwrap();
        assert!(r.text.contains("    let a = 3;"), "{}", r.text);
        assert!(!r.text.contains("let a = 1;"), "{}", r.text);
        assert_eq!(r.counts, [1, 1]);
    }

    #[test]
    fn a_failing_hunk_leaves_the_buffer_untouched() {
        let hunks = [
            Hunk {
                old_text: "let a = 1;",
                new_text: "let a = 9;",
                replace_all: false,
            },
            Hunk {
                old_text: "let z = 9;",
                new_text: "let z = 1;",
                replace_all: false,
            },
            Hunk {
                old_text: "let b = 2;",
                new_text: "let b = 9;",
                replace_all: false,
            },
        ];
        assert_eq!(
            apply_many(SRC, &hunks).unwrap_err(),
            EditError::Hunk {
                index: 2,
                source: Box::new(EditError::NotFound),
            }
        );
    }

    #[test]
    fn an_ambiguous_hunk_reports_every_line() {
        let hunks = [Hunk {
            old_text: "x = 1;",
            new_text: "x = 2;",
            replace_all: false,
        }];
        assert_eq!(
            apply_many("x = 1;\nx = 1;\nx = 1;\n", &hunks).unwrap_err(),
            EditError::Ambiguous {
                index: 1,
                lines: vec![1, 2, 3],
            }
        );
    }

    #[test]
    fn an_ambiguous_later_hunk_counts_lines_in_the_rewritten_buffer() {
        let hunks = [
            Hunk {
                old_text: "top",
                new_text: "a\nb",
                replace_all: false,
            },
            Hunk {
                old_text: "x = 1;",
                new_text: "x = 2;",
                replace_all: false,
            },
        ];
        assert_eq!(
            apply_many("top\nx = 1;\nx = 1;\n", &hunks).unwrap_err(),
            EditError::Ambiguous {
                index: 2,
                lines: vec![3, 4],
            }
        );
    }

    #[test]
    fn one_hunk_matches_direct_replacement() {
        let hunks = [Hunk {
            old_text: "let b = 2;",
            new_text: "let b = 3;",
            replace_all: false,
        }];
        let many = apply_many(SRC, &hunks).unwrap();
        let one = apply(SRC, "let b = 2;", "let b = 3;", false).unwrap();
        assert_eq!(many.text, one.text);
        assert_eq!(many.counts, [one.count]);
    }

    #[test]
    fn ambiguous_lines_handle_overlapping_matches() {
        assert_eq!(ambiguous_lines("aaa\naaa", "aa"), [1, 2]);
    }

    #[test]
    fn an_empty_hunk_list_is_rejected() {
        assert_eq!(
            apply_many(SRC, &[]).unwrap_err(),
            EditError::Empty("no edits were given")
        );
    }
}
