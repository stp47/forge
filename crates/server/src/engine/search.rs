use super::fs_jail::{Jail, JailError};
use std::path::Path;

use globset::{GlobBuilder, GlobMatcher};
use grep_matcher::Matcher;
use grep_regex::RegexMatcherBuilder;
use grep_searcher::{BinaryDetection, Searcher, SearcherBuilder, Sink, SinkMatch};
use ignore::WalkBuilder;

const MAX_FILE_BYTES: u64 = 8 * 1024 * 1024;
const MAX_LINE_CHARS: usize = 400;

#[derive(Debug, Clone)]
pub struct SearchHit {
    pub path: String,
    pub line: u64,
    pub text: String,
}

#[derive(Debug, Clone, Default)]
pub struct SearchOutcome {
    pub hits: Vec<SearchHit>,
    pub files_scanned: usize,
    pub errors: usize,
    pub oversized: usize,
    pub truncated: bool,
}

#[derive(Debug, Clone)]
pub struct SearchQuery {
    pub pattern: String,
    pub glob: Option<String>,
    pub case_insensitive: bool,
    pub fixed: bool,
    pub max_results: usize,
    pub include_hidden: bool,
}

impl Default for SearchQuery {
    fn default() -> Self {
        Self {
            pattern: String::new(),
            glob: None,
            case_insensitive: false,
            fixed: false,
            max_results: 200,
            include_hidden: false,
        }
    }
}

struct Collector<'a> {
    path: &'a str,
    matcher: &'a grep_regex::RegexMatcher,
    hits: Vec<SearchHit>,
    max: usize,
    truncated: bool,
}

impl Sink for Collector<'_> {
    type Error = std::io::Error;

    fn matched(&mut self, _searcher: &Searcher, mat: &SinkMatch<'_>) -> Result<bool, Self::Error> {
        if self.hits.len() >= self.max {
            self.truncated = true;
            return Ok(false);
        }
        let line = mat.line_number().unwrap_or(0);
        let raw = mat.bytes();
        let first = match memchr::memchr(b'\n', raw) {
            Some(i) => &raw[..i],
            None => raw,
        };
        let at = if first.len() > MAX_LINE_CHARS {
            self.matcher
                .find(first)
                .ok()
                .flatten()
                .map_or(0, |m| m.start())
        } else {
            0
        };
        let mut start = if at >= MAX_LINE_CHARS / 2 {
            at - MAX_LINE_CHARS / 4
        } else {
            0
        };
        while start > 0 && first[start] & 0xC0 == 0x80 {
            start -= 1;
        }
        let text =
            String::from_utf8_lossy(&first[start..first.len().min(start + MAX_LINE_CHARS * 4 + 4)]);
        let mut chars = text.chars();
        let mut clipped = String::new();
        if start > 0 {
            clipped.push('…');
        }
        clipped.extend(chars.by_ref().take(MAX_LINE_CHARS - usize::from(start > 0)));
        if chars.next().is_some() {
            clipped.push('…');
        }
        if clipped.ends_with('\r') {
            clipped.pop();
        }
        self.hits.push(SearchHit {
            path: self.path.to_owned(),
            line,
            text: clipped,
        });
        Ok(true)
    }
}

fn builder_for(root: &Path, include_hidden: bool) -> ignore::Walk {
    let mut builder = WalkBuilder::new(root);
    builder
        .hidden(!include_hidden)
        .git_ignore(true)
        .git_global(false)
        .git_exclude(true)
        .ignore(true)
        .parents(true)
        .require_git(false)
        .follow_links(false)
        .threads(1);
    builder.build()
}

fn glob_matcher(pattern: &str) -> Result<GlobMatcher, String> {
    GlobBuilder::new(pattern)
        .literal_separator(true)
        .backslash_escape(true)
        .build()
        .map(|g| g.compile_matcher())
        .map_err(|e| format!("invalid glob {pattern:?}: {e}"))
}

fn relative(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .to_string_lossy()
        .into_owned()
}

pub fn search(
    jail: &Jail,
    root: &Path,
    query: &SearchQuery,
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<SearchOutcome, String> {
    if query.pattern.is_empty() {
        return Err("empty search pattern".to_owned());
    }
    let matcher = RegexMatcherBuilder::new()
        .case_insensitive(query.case_insensitive)
        .case_smart(false)
        .fixed_strings(query.fixed)
        .multi_line(false)
        .build(&query.pattern)
        .map_err(|e| format!("invalid pattern {:?}: {e}", query.pattern))?;
    let glob = match query.glob.as_deref() {
        Some(g) if !g.is_empty() => Some(glob_matcher(g)?),
        _ => None,
    };
    let mut searcher = SearcherBuilder::new()
        .line_number(true)
        .binary_detection(BinaryDetection::quit(b'\x00'))
        .build();
    let mut outcome = SearchOutcome::default();
    let max = query.max_results.clamp(1, 500);
    for entry in builder_for(root, query.include_hidden) {
        if cancel.is_cancelled() {
            outcome.truncated = true;
            break;
        }
        let Ok(entry) = entry else {
            outcome.errors += 1;
            continue;
        };
        if !entry.file_type().is_some_and(|t| t.is_file()) {
            continue;
        }
        let rel = relative(root, entry.path());
        let rel = if rel.is_empty() {
            entry
                .path()
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default()
        } else {
            rel
        };
        if let Some(g) = &glob
            && !g.is_match(&rel)
            && !g.is_match(rel.rsplit('/').next().unwrap_or(&rel))
        {
            continue;
        }
        let file = match jail.search_file(entry.path(), MAX_FILE_BYTES) {
            Ok(file) => file,
            Err(JailError::TooLarge { .. }) => {
                outcome.oversized += 1;
                continue;
            }
            Err(_) => {
                outcome.errors += 1;
                continue;
            }
        };
        let mut sink = Collector {
            matcher: &matcher,
            path: &rel,
            hits: Vec::new(),
            max: max.saturating_sub(outcome.hits.len()),
            truncated: false,
        };
        let searched = searcher.search_reader(&matcher, file, &mut sink);
        if searched.is_err() {
            outcome.errors += 1;
            continue;
        }
        outcome.files_scanned += 1;
        outcome.hits.extend(sink.hits);
        if sink.truncated {
            outcome.truncated = true;
            break;
        }
    }
    Ok(outcome)
}

#[derive(Debug, Clone)]
pub struct GlobHit {
    pub path: String,
    pub dir: bool,
}

pub struct GlobOutcome {
    pub hits: Vec<GlobHit>,
    pub errors: usize,
}

pub fn glob(
    root: &Path,
    pattern: &str,
    max: usize,
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<GlobOutcome, String> {
    if pattern.is_empty() {
        return Err("empty glob pattern".to_owned());
    }
    let matcher = glob_matcher(pattern)?;
    let max = max.clamp(1, 2000);
    let mut out = Vec::new();
    let mut errors = 0;
    for entry in builder_for(root, false) {
        if cancel.is_cancelled() {
            break;
        }
        let Ok(entry) = entry else {
            errors += 1;
            continue;
        };
        let rel = relative(root, entry.path());
        if rel.is_empty() {
            continue;
        }
        let base = rel.rsplit('/').next().unwrap_or(&rel);
        if !matcher.is_match(&rel) && !matcher.is_match(base) {
            continue;
        }
        out.push(GlobHit {
            path: rel,
            dir: entry.file_type().is_some_and(|t| t.is_dir()),
        });
        if out.len() >= max {
            break;
        }
    }
    out.sort_by(|a, b| b.dir.cmp(&a.dir).then_with(|| a.path.cmp(&b.path)));
    Ok(GlobOutcome { hits: out, errors })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn corpus() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("a.rs"),
            "fn alpha() {}\nfn beta() {}\nfn alpha_again() {}\n",
        )
        .unwrap();
        std::fs::write(dir.path().join("b.txt"), "alpha in text\nnothing\n").unwrap();
        std::fs::create_dir(dir.path().join("src")).unwrap();
        std::fs::write(dir.path().join("src/c.rs"), "let alpha = 1;\n").unwrap();
        std::fs::write(dir.path().join(".hidden"), "alpha hidden\n").unwrap();
        dir
    }

    #[test]
    fn search_reads_only_regular_files_beneath_the_original_root() {
        let dir = corpus();
        let other = corpus();
        let jail = Jail::open(dir.path()).unwrap();
        assert!(
            jail.search_file(&other.path().join("a.rs"), MAX_FILE_BYTES)
                .is_err()
        );
        assert!(
            jail.search_file(&dir.path().join("src"), MAX_FILE_BYTES)
                .is_err()
        );
        assert!(matches!(
            jail.search_file(&dir.path().join("a.rs"), 1),
            Err(JailError::TooLarge { .. })
        ));
    }

    #[test]
    fn finds_matches_with_line_numbers_across_files() {
        let dir = corpus();
        let out = search(
            &Jail::open(dir.path()).unwrap(),
            dir.path(),
            &SearchQuery {
                pattern: "alpha".to_owned(),
                ..Default::default()
            },
            &tokio_util::sync::CancellationToken::new(),
        )
        .unwrap();
        assert_eq!(out.hits.len(), 4, "{:?}", out.hits);
        assert!(out.hits.iter().any(|h| h.path == "a.rs" && h.line == 1));
        assert!(out.hits.iter().any(|h| h.path == "src/c.rs" && h.line == 1));
    }

    #[test]
    fn honours_glob_filters_and_hidden_rules() {
        let dir = corpus();
        let out = search(
            &Jail::open(dir.path()).unwrap(),
            dir.path(),
            &SearchQuery {
                pattern: "alpha".to_owned(),
                glob: Some("*.rs".to_owned()),
                ..Default::default()
            },
            &tokio_util::sync::CancellationToken::new(),
        )
        .unwrap();
        assert!(
            out.hits.iter().all(|h| h.path.ends_with(".rs")),
            "{:?}",
            out.hits
        );
        let hidden = search(
            &Jail::open(dir.path()).unwrap(),
            dir.path(),
            &SearchQuery {
                pattern: "alpha".to_owned(),
                include_hidden: true,
                ..Default::default()
            },
            &tokio_util::sync::CancellationToken::new(),
        )
        .unwrap();
        assert!(hidden.hits.iter().any(|h| h.path == ".hidden"));
    }

    #[test]
    fn caps_results_and_marks_truncation() {
        let dir = corpus();
        let out = search(
            &Jail::open(dir.path()).unwrap(),
            dir.path(),
            &SearchQuery {
                pattern: "alpha".to_owned(),
                max_results: 2,
                ..Default::default()
            },
            &tokio_util::sync::CancellationToken::new(),
        )
        .unwrap();
        assert_eq!(out.hits.len(), 2);
        assert!(out.truncated);
    }

    #[test]
    fn supports_case_insensitive_and_fixed_strings() {
        let dir = corpus();
        let out = search(
            &Jail::open(dir.path()).unwrap(),
            dir.path(),
            &SearchQuery {
                pattern: "ALPHA".to_owned(),
                case_insensitive: true,
                ..Default::default()
            },
            &tokio_util::sync::CancellationToken::new(),
        )
        .unwrap();
        assert!(!out.hits.is_empty());
        let fixed = search(
            &Jail::open(dir.path()).unwrap(),
            dir.path(),
            &SearchQuery {
                pattern: "fn (".to_owned(),
                fixed: true,
                ..Default::default()
            },
            &tokio_util::sync::CancellationToken::new(),
        )
        .unwrap();
        assert!(fixed.hits.is_empty());
    }

    #[test]
    fn rejects_invalid_patterns() {
        let dir = corpus();
        assert!(
            search(
                &Jail::open(dir.path()).unwrap(),
                dir.path(),
                &SearchQuery {
                    pattern: "(".to_owned(),
                    ..Default::default()
                },
                &tokio_util::sync::CancellationToken::new(),
            )
            .is_err()
        );
    }

    #[test]
    fn glob_lists_directories_first() {
        let dir = corpus();
        let hits = glob(
            dir.path(),
            "**/*.rs",
            100,
            &tokio_util::sync::CancellationToken::new(),
        )
        .unwrap();
        let names: Vec<&str> = hits.hits.iter().map(|h| h.path.as_str()).collect();
        assert!(names.contains(&"a.rs"), "{names:?}");
        assert!(names.contains(&"src/c.rs"), "{names:?}");
        assert!(!names.contains(&"b.txt"));
        let base = glob(
            dir.path(),
            "*.rs",
            100,
            &tokio_util::sync::CancellationToken::new(),
        )
        .unwrap();
        assert_eq!(base.hits.len(), 2);
    }

    #[test]
    fn clips_very_long_lines() {
        let dir = tempfile::tempdir().unwrap();
        let long = format!("{}needle\n", "x".repeat(2000));
        std::fs::write(dir.path().join("long.txt"), long).unwrap();
        let out = search(
            &Jail::open(dir.path()).unwrap(),
            dir.path(),
            &SearchQuery {
                pattern: "needle".to_owned(),
                ..Default::default()
            },
            &tokio_util::sync::CancellationToken::new(),
        )
        .unwrap();
        assert_eq!(out.hits.len(), 1);
        assert!(out.hits[0].text.chars().count() <= MAX_LINE_CHARS + 1);
        assert!(out.hits[0].text.contains("needle"));
    }
}
