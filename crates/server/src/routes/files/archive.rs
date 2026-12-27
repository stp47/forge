use std::fs::File;
use std::io::{self, BufWriter, Read, Write};
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use ignore::gitignore::{Gitignore, GitignoreBuilder};
use zip::write::{SimpleFileOptions, StreamWriter};
use zip::{CompressionMethod, ZipWriter};

use super::{CHUNK, Sink, child, directory, fd_path, regular, unchanged, valid_name};

const MAX_ENTRIES: usize = 100_000;
const MAX_NAMES: usize = 16 * 1024 * 1024;
const MAX_DEPTH: usize = 96;
const MAX_RULE_BYTES: u64 = 256 * 1024;

#[derive(Default)]
pub(super) struct Rules {
    stack: Vec<(usize, Gitignore)>,
    bytes: u64,
}

pub(super) fn source(mut dir: File, path: &str) -> io::Result<(File, Option<Rules>)> {
    let mut rules = Some(Rules::default());
    let mut base = String::new();
    for part in path.split('/').filter(|part| !part.is_empty()) {
        if let Some(active) = &mut rules {
            let loaded = active.push(&dir, &base);
            base = child(&base, part);
            if part == ".git" || loaded.is_err() || active.excludes(&base, true) {
                rules = None;
            }
        }
        dir = directory(&dir, part)?;
    }
    if let Some(active) = &mut rules
        && active.push(&dir, path).is_err()
    {
        rules = None;
    }
    Ok((dir, rules))
}

impl Rules {
    fn push(&mut self, dir: &File, path: &str) -> io::Result<()> {
        let (file, meta) = match regular(dir, ".gitignore") {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e),
        };
        self.bytes += meta.len().min(MAX_RULE_BYTES + 1);
        if meta.len() > MAX_RULE_BYTES || self.bytes > 4 * 1024 * 1024 {
            return Err(io::Error::other("archive ignore rules too large"));
        }
        let mut text = String::with_capacity(meta.len() as usize);
        (&file).take(meta.len()).read_to_string(&mut text)?;
        unchanged(&file, &meta)?;
        let mut builder = GitignoreBuilder::new(".");
        for line in text.trim_start_matches('\u{feff}').lines() {
            builder.add_line(None, line).map_err(io::Error::other)?;
        }
        let offset = path.len() + usize::from(!path.is_empty());
        self.stack
            .push((offset, builder.build().map_err(io::Error::other)?));
        Ok(())
    }

    fn excludes(&self, path: &str, directory: bool) -> bool {
        for (start, rules) in self.stack.iter().rev() {
            let rule = rules.matched(&path[*start..], directory);
            if !rule.is_none() {
                return rule.is_ignore();
            }
        }
        false
    }
}

fn options(path: &str, len: u64, mode: u32) -> SimpleFileOptions {
    let ext = Path::new(path)
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or_default();
    let options = SimpleFileOptions::default()
        .unix_permissions(mode)
        .large_file(len >= 4_000_000_000);
    if len < 64
        || matches!(
            ext.to_ascii_lowercase().as_str(),
            "png"
                | "jpg"
                | "jpeg"
                | "webp"
                | "avif"
                | "gif"
                | "mp3"
                | "mp4"
                | "webm"
                | "mov"
                | "zip"
                | "gz"
                | "zst"
                | "xz"
                | "bz2"
                | "7z"
                | "rar"
                | "pdf"
                | "docx"
                | "xlsx"
                | "pptx"
                | "woff2"
        )
    {
        options.compression_method(CompressionMethod::Stored)
    } else {
        options
            .compression_method(CompressionMethod::Deflated)
            .compression_level(Some(1))
    }
}

struct Archive<'a, W: Write> {
    zip: ZipWriter<StreamWriter<W>>,
    rules: Option<Rules>,
    sink: &'a Sink,
    buffer: Vec<u8>,
    entries: usize,
    names: usize,
}

impl<W: Write> Archive<'_, W> {
    fn visit(&mut self, dir: &File, path: &str, relative: &str, depth: usize) -> io::Result<()> {
        if depth > MAX_DEPTH {
            return Err(io::Error::other("archive directory depth exceeded"));
        }
        let mark = if let Some(rules) = &mut self.rules {
            let mark = rules.stack.len();
            if depth > 0 {
                rules.push(dir, path)?;
            }
            mark
        } else {
            0
        };
        for entry in std::fs::read_dir(fd_path(dir))? {
            self.sink.check()?;
            let entry = entry?;
            let kind = entry.file_type()?;
            if !kind.is_file() && !kind.is_dir() {
                continue;
            }
            let name = entry
                .file_name()
                .into_string()
                .map_err(|_| io::Error::other("non-UTF-8 archive name"))?;
            let full = child(path, &name);
            if let Some(rules) = &self.rules
                && (name == ".git" || rules.excludes(&full, kind.is_dir()))
            {
                continue;
            }
            if !valid_name(&name) || name.contains(':') {
                return Err(io::Error::other("unsupported archive name"));
            }
            let member = child(relative, &name);
            self.entries += 1;
            self.names += member.len() + 1;
            if self.entries > MAX_ENTRIES || self.names > MAX_NAMES {
                return Err(io::Error::other("archive entry limit exceeded"));
            }
            if kind.is_dir() {
                let file = directory(dir, &name)?;
                self.zip
                    .add_directory(&member, SimpleFileOptions::default())?;
                self.visit(&file, &full, &member, depth + 1)?;
            } else {
                let (mut file, meta) = regular(dir, &name)?;
                self.zip
                    .start_file(&member, options(&member, meta.len(), meta.mode()))?;
                let mut left = meta.len();
                while left > 0 {
                    self.sink.check()?;
                    let n = left.min(CHUNK as u64) as usize;
                    file.read_exact(&mut self.buffer[..n])?;
                    self.zip.write_all(&self.buffer[..n])?;
                    left -= n as u64;
                }
                unchanged(&file, &meta)?;
            }
        }
        if let Some(rules) = &mut self.rules {
            rules.stack.truncate(mark);
        }
        Ok(())
    }
}

pub(super) fn write(dir: &File, path: &str, rules: Option<Rules>, sink: &Sink) -> io::Result<()> {
    sink.check()?;
    let mut out = BufWriter::with_capacity(CHUNK, sink);
    let mut archive = Archive {
        zip: ZipWriter::new_stream(&mut out),
        rules,
        sink,
        buffer: vec![0; CHUNK],
        entries: 0,
        names: 0,
    };
    if let Err(error) = archive.visit(dir, path, "", 0) {
        sink.discard.set(true);
        return Err(error);
    }
    archive.zip.finish()?.flush()
}
