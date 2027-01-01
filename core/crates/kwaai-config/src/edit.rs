//! Edits to `config.yaml` that keep a person's comments and key order.
//!
//! `serde_yaml` drops comments when it writes, so an edit is never a
//! re-serialization of the document. It is a change to the *text*, the way
//! the GUI's `yaml_edit` writer works: find the line that holds the key, and
//!
//! - **set** replaces that key's value on its own line, keeping the key's
//!   indentation and any trailing `# comment`; a key that is not there is
//!   added at the end of its mapping, with any missing parent mappings;
//! - **remove** deletes the key's line and the lines of its value. A parent
//!   mapping left with no keys is removed too, so an unset key leaves nothing
//!   behind.
//!
//! Every other line — comments, blank lines, keys, their order, quoting and
//! the line endings — comes back byte for byte.
//!
//! The editor understands block-style YAML, which is what `kwaainet` writes
//! and what people write by hand. [`apply`] checks its own work: the edited
//! text must parse to exactly the document the edits describe, applied to
//! the parsed original. When it does not (a flow-style `{…}` mapping on the
//! way to the key, an anchor, a layout it cannot follow) it falls back to
//! writing the whole document with `serde_yaml` — but only when the original
//! has no comments to lose. Otherwise the edit is refused with
//! [`EditError::WouldLoseComments`] and the file is left alone.
//!
//! [`write_atomic`] replaces the file through a temporary file in the same
//! directory, flushed and renamed over it, so a reader sees the old file or
//! the new one and never a partial or empty one. [`lock`] serialises
//! read-modify-write cycles across processes.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde_yaml::{Mapping, Value};

/// One change to the document. Paths are the key names from the top level
/// down, so `["shard", "max_tokens"]` is `shard.max_tokens`.
#[derive(Debug, Clone, PartialEq)]
pub enum Op {
    /// Write `value` at the path, creating parent mappings as needed.
    Set(Vec<String>, Value),
    /// Remove the key at the path, and any parent left empty. Removing a key
    /// that is not there does nothing.
    Remove(Vec<String>),
}

impl Op {
    /// The dotted key the op changes.
    pub fn key(&self) -> String {
        match self {
            Op::Set(p, _) | Op::Remove(p) => p.join("."),
        }
    }
}

/// Split a dotted key into a path.
pub fn path(key: &str) -> Vec<String> {
    key.split('.').map(str::to_string).collect()
}

/// Why an edit was not made.
#[derive(Debug, thiserror::Error)]
pub enum EditError {
    /// The original text is not YAML, or its top level is not a mapping.
    #[error("the file does not parse: {0}")]
    Parse(String),
    /// The edit could only be written by rewriting the whole file, and the
    /// file has comments that a rewrite would drop.
    #[error(
        "{key} could not be edited in place, and rewriting the file would drop its comments; \
         edit it by hand, or replace the whole file with `kwaainet config replace`"
    )]
    WouldLoseComments { key: String },
}

/// Apply `ops` to the YAML `text` and return the new text.
///
/// The result is checked: it must parse to the original document with the
/// ops applied, and nothing else. See the module docs for what happens when
/// the text cannot be edited in place.
pub fn apply(text: &str, ops: &[Op]) -> Result<String, EditError> {
    let original = parse_doc(text).map_err(EditError::Parse)?;
    let mut expected = original.clone();
    for op in ops {
        apply_to_value(&mut expected, op);
    }

    let mut lines = Lines::parse(text);
    let mut in_place = true;
    for op in ops {
        if lines.apply(op).is_err() {
            in_place = false;
            break;
        }
    }
    if in_place {
        let out = lines.render();
        if parse_doc(&out).ok().as_ref() == Some(&expected) {
            return Ok(out);
        }
    }

    // Could not edit in place. A whole-document rewrite is only acceptable
    // when there is nothing in the text that the document does not hold.
    if has_comments(text) {
        let key = ops.first().map(Op::key).unwrap_or_default();
        return Err(EditError::WouldLoseComments { key });
    }
    let mut out = serde_yaml::to_string(&expected).map_err(|e| EditError::Parse(e.to_string()))?;
    if is_empty_mapping(&expected) {
        out = String::new();
    }
    Ok(out)
}

/// Parse config text as a document: a missing, empty or all-comment file is
/// an empty mapping. A leading UTF-8 BOM is ignored, as the loader does.
pub fn parse_doc(text: &str) -> Result<Value, String> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    match serde_yaml::from_str::<Value>(text) {
        Ok(Value::Null) => Ok(Value::Mapping(Mapping::new())),
        Ok(v @ Value::Mapping(_)) => Ok(v),
        Ok(_) => Err("the top level is not a mapping of keys to values".to_string()),
        Err(e) => Err(e.to_string()),
    }
}

fn is_empty_mapping(v: &Value) -> bool {
    matches!(v, Value::Mapping(m) if m.is_empty())
}

/// The value at `path` in a document, if it holds one.
pub fn get_path<'a>(doc: &'a Value, path: &[String]) -> Option<&'a Value> {
    let mut cur = doc;
    for key in path {
        cur = cur.as_mapping()?.get(Value::String(key.clone()))?;
    }
    Some(cur)
}

/// Apply one op to a parsed document, exactly as [`Lines::apply`] does to
/// the text. The text editor is checked against this.
pub fn apply_to_value(doc: &mut Value, op: &Op) {
    match op {
        Op::Set(path, value) => set_value(doc, path, value.clone()),
        Op::Remove(path) => {
            remove_value(doc, path);
        }
    }
}

fn set_value(doc: &mut Value, path: &[String], value: Value) {
    let Some((last, parents)) = path.split_last() else {
        return;
    };
    let mut cur = doc;
    for key in parents {
        if !matches!(cur, Value::Mapping(_)) {
            *cur = Value::Mapping(Mapping::new());
        }
        let map = cur.as_mapping_mut().expect("just made a mapping");
        let k = Value::String(key.clone());
        let child = map
            .entry(k)
            .or_insert_with(|| Value::Mapping(Mapping::new()));
        if !matches!(child, Value::Mapping(_)) {
            *child = Value::Mapping(Mapping::new());
        }
        cur = child;
    }
    if !matches!(cur, Value::Mapping(_)) {
        *cur = Value::Mapping(Mapping::new());
    }
    cur.as_mapping_mut()
        .expect("a mapping")
        .insert(Value::String(last.clone()), value);
}

/// Remove `path`; true when the mapping holding it is now empty.
fn remove_value(doc: &mut Value, path: &[String]) -> bool {
    let Some(map) = doc.as_mapping_mut() else {
        return false;
    };
    match path {
        [] => false,
        [last] => {
            map.remove(Value::String(last.clone()));
            map.is_empty()
        }
        [first, rest @ ..] => {
            let k = Value::String(first.clone());
            let Some(child) = map.get_mut(&k) else {
                return false;
            };
            if remove_value(child, rest) {
                map.remove(&k);
            }
            map.is_empty()
        }
    }
}

/// Whether the text holds a YAML comment anywhere. Errs towards yes: a `#`
/// that starts a token, outside quotes, counts.
pub fn has_comments(text: &str) -> bool {
    text.lines().any(|l| split_comment(l).1.is_some())
}

// ---------------------------------------------------------------------------
// The text editor
// ---------------------------------------------------------------------------

/// The edit could not be made in place; [`apply`] falls back.
#[derive(Debug)]
struct Unsupported;

struct Lines {
    bom: bool,
    newline: &'static str,
    trailing_newline: bool,
    lines: Vec<String>,
}

/// A mapping in the text: the lines `start..end` at indentation `indent`.
#[derive(Debug, Clone, Copy)]
struct Block {
    start: usize,
    end: usize,
    /// `None` while the mapping has no keys: new keys take the indentation
    /// [`Block::child_indent`] gives them.
    indent: Option<usize>,
    child_indent: usize,
}

/// One `key: value` entry: the key's line, and `end`, one past the last line
/// of its value (trailing comments and blank lines are not part of it).
#[derive(Debug, Clone)]
struct Entry {
    key: String,
    line: usize,
    end: usize,
    indent: usize,
}

impl Lines {
    fn parse(text: &str) -> Self {
        let bom = text.starts_with('\u{feff}');
        let text = text.strip_prefix('\u{feff}').unwrap_or(text);
        let newline = if text.contains("\r\n") { "\r\n" } else { "\n" };
        let trailing_newline = text.is_empty() || text.ends_with('\n');
        let lines = text
            .lines()
            .map(|l| l.strip_suffix('\r').unwrap_or(l).to_string())
            .collect();
        Self {
            bom,
            newline,
            trailing_newline,
            lines,
        }
    }

    fn render(&self) -> String {
        let mut out = String::new();
        if self.bom {
            out.push('\u{feff}');
        }
        out.push_str(&self.lines.join(self.newline));
        if self.trailing_newline && !self.lines.is_empty() {
            out.push_str(self.newline);
        }
        out
    }

    /// The indentation one nesting level adds: the smallest indentation of
    /// any key line, else two spaces.
    fn indent_unit(&self) -> usize {
        self.lines
            .iter()
            .filter(|l| !is_blank_or_comment(l))
            .map(|l| indent_of(l))
            .filter(|&i| i > 0)
            .min()
            .unwrap_or(2)
    }

    fn top(&self) -> Result<Block, Unsupported> {
        let mut start = 0;
        // Skip a leading document marker.
        for (i, l) in self.lines.iter().enumerate() {
            if is_blank_or_comment(l) {
                continue;
            }
            if l.trim_end() == "---" {
                start = i + 1;
            }
            break;
        }
        let mut end = self.lines.len();
        for (i, l) in self.lines.iter().enumerate().skip(start) {
            let t = l.trim_end();
            if t == "..." || t == "---" || t.starts_with("--- ") {
                end = i;
                break;
            }
        }
        let first = (start..end).find(|&i| !is_blank_or_comment(&self.lines[i]));
        let Some(first) = first else {
            return Ok(Block {
                start,
                end,
                indent: None,
                child_indent: 0,
            });
        };
        let line = &self.lines[first];
        // An empty flow mapping: what yaml_edit starts from for a new file.
        if split_comment(line).0.trim() == "{}" {
            return Ok(Block {
                start,
                end,
                indent: None,
                child_indent: 0,
            });
        }
        Ok(Block {
            start,
            end,
            indent: Some(indent_of(line)),
            child_indent: indent_of(line),
        })
    }

    /// The entries of `block`, in order.
    fn entries(&self, block: Block) -> Result<Vec<Entry>, Unsupported> {
        let Some(indent) = block.indent else {
            return Ok(Vec::new());
        };
        let mut out: Vec<Entry> = Vec::new();
        for i in block.start..block.end {
            let line = &self.lines[i];
            if is_blank_or_comment(line) {
                continue;
            }
            let ind = indent_of(line);
            if ind > indent {
                // Part of the current entry's value.
                let last = out.last_mut().ok_or(Unsupported)?;
                last.end = i + 1;
                continue;
            }
            if ind < indent {
                return Err(Unsupported);
            }
            let body = &line[ind..];
            if body == "-" || body.starts_with("- ") {
                // A sequence written at its key's own indentation, as
                // serde_yaml writes them.
                let last = out.last_mut().ok_or(Unsupported)?;
                if !inline_value(&self.lines[last.line], last.indent)?.is_empty() {
                    return Err(Unsupported);
                }
                last.end = i + 1;
                continue;
            }
            let key = parse_key(body).ok_or(Unsupported)?.0;
            out.push(Entry {
                key,
                line: i,
                end: i + 1,
                indent,
            });
        }
        Ok(out)
    }

    /// The mapping that is `entry`'s value. `Unsupported` when the value is
    /// something else: a scalar, a sequence, a non-empty flow mapping.
    fn child_block(&self, entry: &Entry, unit: usize) -> Result<Block, Unsupported> {
        let inline = inline_value(&self.lines[entry.line], entry.indent)?;
        let empty_inline = inline.is_empty() || inline == "{}" || inline == "null" || inline == "~";
        if !empty_inline {
            return Err(Unsupported);
        }
        let first = (entry.line + 1..entry.end).find(|&i| !is_blank_or_comment(&self.lines[i]));
        match first {
            None => Ok(Block {
                start: entry.line + 1,
                end: entry.line + 1,
                indent: None,
                child_indent: entry.indent + unit,
            }),
            Some(f) => {
                if !inline.is_empty() {
                    return Err(Unsupported);
                }
                let ind = indent_of(&self.lines[f]);
                let body = &self.lines[f][ind..];
                if ind <= entry.indent || body.starts_with('-') {
                    return Err(Unsupported);
                }
                Ok(Block {
                    start: entry.line + 1,
                    end: entry.end,
                    indent: Some(ind),
                    child_indent: ind,
                })
            }
        }
    }

    fn apply(&mut self, op: &Op) -> Result<(), Unsupported> {
        match op {
            Op::Set(path, value) => self.set(path, value),
            Op::Remove(path) => self.remove(path),
        }
    }

    fn set(&mut self, path: &[String], value: &Value) -> Result<(), Unsupported> {
        let unit = self.indent_unit();
        let mut block = self.top()?;
        let mut depth = 0;
        loop {
            let entries = self.entries(block)?;
            let key = &path[depth];
            let found = entries.iter().find(|e| &e.key == key).cloned();
            match found {
                Some(entry) if depth + 1 == path.len() => {
                    return self.replace_value(&entry, value, unit);
                }
                Some(entry) => {
                    let child = self.child_block(&entry, unit)?;
                    if child.indent.is_none() {
                        // `key:` with nothing under it, or `key: {}`: drop the
                        // inline marker so the new children read as its value.
                        let (head, comment) =
                            key_line_parts(&self.lines[entry.line], entry.indent)?;
                        self.lines[entry.line] = join_comment(format!("{head}:"), comment);
                    }
                    block = child;
                    depth += 1;
                }
                None => {
                    let indent = block.indent.unwrap_or(block.child_indent);
                    let new = render_entry(&path[depth..], value, indent, unit)?;
                    if block.indent.is_some() {
                        let at = entries.last().map(|e| e.end).unwrap_or(block.start);
                        self.insert(at, new);
                        return Ok(());
                    }
                    // A mapping with no keys yet. A top-level `{}` (what
                    // yaml_edit starts a new file from) gives way to the new
                    // keys, keeping any comment after it.
                    if let Some(i) = (block.start..block.end)
                        .find(|&i| split_comment(&self.lines[i]).0.trim() == "{}")
                    {
                        let comment = split_comment(&self.lines[i])
                            .1
                            .map(|c| c.trim().to_string());
                        self.lines.remove(i);
                        let mut at = i;
                        if let Some(c) = comment {
                            self.lines.insert(i, c);
                            at += 1;
                        }
                        self.insert(at, new);
                        return Ok(());
                    }
                    // An empty or comment-only file takes them at its end; a
                    // `key:` with nothing under it, right below the key.
                    let at = if depth == 0 { block.end } else { block.start };
                    self.insert(at.min(self.lines.len()), new);
                    return Ok(());
                }
            }
        }
    }

    fn insert(&mut self, at: usize, new: Vec<String>) {
        for (n, l) in new.into_iter().enumerate() {
            self.lines.insert(at + n, l);
        }
    }

    fn replace_value(
        &mut self,
        entry: &Entry,
        value: &Value,
        unit: usize,
    ) -> Result<(), Unsupported> {
        let (head, comment) = key_line_parts(&self.lines[entry.line], entry.indent)?;
        let (inline, below) = render_value(value, entry.indent, unit)?;
        let first = match inline {
            Some(v) => join_comment(format!("{head}: {v}"), comment),
            None => join_comment(format!("{head}:"), comment),
        };
        let mut new = vec![first];
        new.extend(below);
        self.lines.splice(entry.line..entry.end, new);
        Ok(())
    }

    fn remove(&mut self, path: &[String]) -> Result<(), Unsupported> {
        let unit = self.indent_unit();
        let mut block = self.top()?;
        let mut chain: Vec<Entry> = Vec::new();
        for (depth, key) in path.iter().enumerate() {
            let entries = self.entries(block)?;
            let Some(entry) = entries.iter().find(|e| &e.key == key).cloned() else {
                return Ok(()); // already absent
            };
            if depth + 1 < path.len() {
                block = match self.child_block(&entry, unit) {
                    Ok(b) => b,
                    // The parent holds a scalar: the key cannot be there.
                    Err(_) if !inline_value(&self.lines[entry.line], entry.indent)?.is_empty() => {
                        return Ok(())
                    }
                    Err(e) => return Err(e),
                };
            }
            chain.push(entry);
        }
        // Remove the leaf, then every parent it leaves without keys. Lines
        // above a removed entry do not move, so the parents' indices hold.
        let leaf = chain.pop().expect("a non-empty path");
        self.lines.drain(leaf.line..leaf.end);
        while let Some(parent) = chain.pop() {
            let end = self.extent_end(parent.line, parent.indent);
            let has_keys = (parent.line + 1..end).any(|i| !is_blank_or_comment(&self.lines[i]));
            if has_keys || !inline_value(&self.lines[parent.line], parent.indent)?.is_empty() {
                break;
            }
            self.lines.drain(parent.line..end);
        }
        Ok(())
    }

    /// One past the last line of the value of the key on `line`.
    fn extent_end(&self, line: usize, indent: usize) -> usize {
        let mut end = line + 1;
        for i in line + 1..self.lines.len() {
            let l = &self.lines[i];
            if is_blank_or_comment(l) {
                continue;
            }
            let ind = indent_of(l);
            if ind > indent || (ind == indent && (l[ind..] == *"-" || l[ind..].starts_with("- "))) {
                end = i + 1;
            } else {
                break;
            }
        }
        end
    }
}

fn indent_of(line: &str) -> usize {
    line.len() - line.trim_start_matches(' ').len()
}

fn is_blank_or_comment(line: &str) -> bool {
    let t = line.trim();
    t.is_empty() || t.starts_with('#')
}

/// A key at the start of `body`: its name, and the byte offset just past the
/// `:`. Plain or quoted; `None` for anything else (`? ` keys, `- ` items,
/// flow collections, anchors).
fn parse_key(body: &str) -> Option<(String, usize)> {
    let first = body.chars().next()?;
    match first {
        '"' => {
            let (s, len) = parse_double_quoted(body)?;
            let rest = &body[len..];
            let rest_trim = rest.trim_start_matches(' ');
            let colon = len + (rest.len() - rest_trim.len());
            (rest_trim.starts_with(':') && after_colon_ok(&body[colon + 1..]))
                .then(|| (s, colon + 1))
        }
        '\'' => {
            let (s, len) = parse_single_quoted(body)?;
            let rest = &body[len..];
            let rest_trim = rest.trim_start_matches(' ');
            let colon = len + (rest.len() - rest_trim.len());
            (rest_trim.starts_with(':') && after_colon_ok(&body[colon + 1..]))
                .then(|| (s, colon + 1))
        }
        '-' | '?' | '{' | '[' | '&' | '*' | '!' | '|' | '>' | '%' | '@' | '`' | '#' => None,
        _ => {
            let mut search = 0;
            loop {
                let i = body[search..].find(':')? + search;
                if after_colon_ok(&body[i + 1..]) {
                    let key = body[..i].trim_end();
                    if key.is_empty() || key.contains(" #") {
                        return None;
                    }
                    return Some((key.to_string(), i + 1));
                }
                search = i + 1;
            }
        }
    }
}

fn after_colon_ok(rest: &str) -> bool {
    rest.is_empty() || rest.starts_with(' ') || rest.starts_with('\t')
}

fn parse_double_quoted(s: &str) -> Option<(String, usize)> {
    let mut chars = s.char_indices().skip(1);
    let mut escaped = false;
    for (i, c) in chars.by_ref() {
        if escaped {
            escaped = false;
            continue;
        }
        match c {
            '\\' => escaped = true,
            '"' => {
                let raw = &s[..=i];
                let v: String = serde_yaml::from_str(raw).ok()?;
                return Some((v, i + 1));
            }
            _ => {}
        }
    }
    None
}

fn parse_single_quoted(s: &str) -> Option<(String, usize)> {
    let bytes = s.as_bytes();
    let mut i = 1;
    while i < bytes.len() {
        if bytes[i] == b'\'' {
            if bytes.get(i + 1) == Some(&b'\'') {
                i += 2;
                continue;
            }
            return Some((s[1..i].replace("''", "'"), i + 1));
        }
        i += 1;
    }
    None
}

/// Split a line into its content and a trailing comment (from the `#`).
/// A `#` inside quotes, or not preceded by whitespace, is not a comment.
fn split_comment(line: &str) -> (&str, Option<&str>) {
    let bytes = line.as_bytes();
    let mut in_single = false;
    let mut in_double = false;
    let mut i = 0;
    while i < bytes.len() {
        let c = bytes[i];
        if in_double {
            if c == b'\\' {
                i += 2;
                continue;
            }
            if c == b'"' {
                in_double = false;
            }
        } else if in_single {
            if c == b'\'' {
                in_single = false;
            }
        } else {
            match c {
                b'"' if i == 0
                    || matches!(
                        bytes[i - 1],
                        b' ' | b'\t' | b':' | b'[' | b'{' | b',' | b'-'
                    ) =>
                {
                    in_double = true
                }
                b'\''
                    if i == 0
                        || matches!(
                            bytes[i - 1],
                            b' ' | b'\t' | b':' | b'[' | b'{' | b',' | b'-'
                        ) =>
                {
                    in_single = true
                }
                b'#' if i == 0 || matches!(bytes[i - 1], b' ' | b'\t') => {
                    return (&line[..i], Some(&line[i..]));
                }
                _ => {}
            }
        }
        i += 1;
    }
    (line, None)
}

/// A key line's `indent + key` part (everything before the `:`) and its
/// trailing comment, with the whitespace before it.
fn key_line_parts(line: &str, indent: usize) -> Result<(String, Option<String>), Unsupported> {
    let body = &line[indent..];
    let (_, colon) = parse_key(body).ok_or(Unsupported)?;
    let head = line[..indent + colon - 1].to_string();
    let rest = &line[indent + colon..];
    let (_, comment) = split_comment(rest);
    let comment = comment.map(|c| {
        // Keep the gap the person left before the comment.
        let at = rest.find(c).unwrap_or(0);
        let before = &rest[..at];
        let gap = &before[before.trim_end().len()..];
        format!("{}{c}", if gap.is_empty() { " " } else { gap })
    });
    Ok((head, comment))
}

/// The value written on the key's own line, without a comment.
fn inline_value(line: &str, indent: usize) -> Result<String, Unsupported> {
    let body = &line[indent..];
    let (_, colon) = parse_key(body).ok_or(Unsupported)?;
    let rest = &line[indent + colon..];
    Ok(split_comment(rest).0.trim().to_string())
}

fn join_comment(head: String, comment: Option<String>) -> String {
    match comment {
        Some(c) => format!("{head}{c}"),
        None => head,
    }
}

/// A key as YAML: plain when it reads back as the same string, quoted
/// otherwise.
fn render_key(key: &str) -> String {
    let plain = !key.is_empty()
        && key
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        && key.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
        && serde_yaml::from_str::<Value>(key).ok() == Some(Value::String(key.to_string()));
    if plain {
        key.to_string()
    } else {
        serde_json::to_string(key).expect("a string serializes")
    }
}

/// A scalar as YAML on one line.
fn render_scalar(v: &Value) -> Result<String, Unsupported> {
    match v {
        Value::Null => Ok("null".to_string()),
        Value::Bool(_) | Value::Number(_) => Ok(serde_yaml::to_string(v)
            .map_err(|_| Unsupported)?
            .trim_end()
            .to_string()),
        Value::String(s) => {
            let y = serde_yaml::to_string(v).map_err(|_| Unsupported)?;
            let y = y.trim_end();
            // serde_yaml writes multi-line strings as block scalars; a JSON
            // string is a valid YAML double-quoted scalar on one line.
            if y.contains('\n') || y.starts_with('|') || y.starts_with('>') {
                Ok(serde_json::to_string(s).map_err(|_| Unsupported)?)
            } else {
                Ok(y.to_string())
            }
        }
        _ => Err(Unsupported),
    }
}

/// A value under a key at `indent`: what goes after `key:` on its line, and
/// the lines below it.
fn render_value(
    value: &Value,
    indent: usize,
    unit: usize,
) -> Result<(Option<String>, Vec<String>), Unsupported> {
    let pad = " ".repeat(indent + unit);
    match value {
        Value::Sequence(items) if items.is_empty() => Ok((Some("[]".to_string()), Vec::new())),
        Value::Sequence(items) => {
            let mut below = Vec::new();
            for item in items {
                below.push(format!("{pad}- {}", render_scalar(item)?));
            }
            Ok((None, below))
        }
        Value::Mapping(map) if map.is_empty() => Ok((Some("{}".to_string()), Vec::new())),
        Value::Mapping(map) => {
            let mut below = Vec::new();
            for (k, v) in map {
                let k = k.as_str().ok_or(Unsupported)?;
                let (inline, more) = render_value(v, indent + unit, unit)?;
                below.push(match inline {
                    Some(i) => format!("{pad}{}: {i}", render_key(k)),
                    None => format!("{pad}{}:", render_key(k)),
                });
                below.extend(more);
            }
            Ok((None, below))
        }
        Value::Tagged(_) => Err(Unsupported),
        scalar => Ok((Some(render_scalar(scalar)?), Vec::new())),
    }
}

/// New lines for `path` (the keys still missing) holding `value`.
fn render_entry(
    path: &[String],
    value: &Value,
    indent: usize,
    unit: usize,
) -> Result<Vec<String>, Unsupported> {
    let pad = " ".repeat(indent);
    let key = render_key(&path[0]);
    if path.len() == 1 {
        let (inline, below) = render_value(value, indent, unit)?;
        let mut out = vec![match inline {
            Some(v) => format!("{pad}{key}: {v}"),
            None => format!("{pad}{key}:"),
        }];
        out.extend(below);
        return Ok(out);
    }
    let mut out = vec![format!("{pad}{key}:")];
    out.extend(render_entry(&path[1..], value, indent + unit, unit)?);
    Ok(out)
}

// ---------------------------------------------------------------------------
// Writing the file
// ---------------------------------------------------------------------------

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Replace `path` with `contents` atomically: write a temporary file in the
/// same directory, flush it to disk, and rename it over `path`. A symlink is
/// written through, not replaced, and the file keeps its permissions.
pub fn write_atomic(path: &Path, contents: &str) -> std::io::Result<()> {
    let target = resolve_link(path);
    let dir = target
        .parent()
        .filter(|d| !d.as_os_str().is_empty())
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    std::fs::create_dir_all(&dir)?;
    let name = target
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "config.yaml".to_string());
    let tmp = dir.join(format!(
        ".{name}.{}.{}.tmp",
        std::process::id(),
        TMP_SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let result = (|| {
        let mut f = OpenOptions::new().write(true).create_new(true).open(&tmp)?;
        f.write_all(contents.as_bytes())?;
        f.sync_all()?;
        if let Ok(meta) = std::fs::metadata(&target) {
            std::fs::set_permissions(&tmp, meta.permissions())?;
        }
        drop(f);
        std::fs::rename(&tmp, &target)?;
        // The rename itself is durable only once the directory is.
        #[cfg(unix)]
        if let Ok(d) = File::open(&dir) {
            let _ = d.sync_all();
        }
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

fn resolve_link(path: &Path) -> PathBuf {
    match std::fs::symlink_metadata(path) {
        Ok(m) if m.file_type().is_symlink() => {
            std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
        }
        _ => path.to_path_buf(),
    }
}

/// An exclusive lock on edits to the config file, held until dropped.
///
/// Taken around every read-modify-write, so two writers — in this process or
/// another — apply their edits one after the other instead of one dropping
/// the other's. It is advisory: readers never take it, and do not need to,
/// because [`write_atomic`] never shows them a partial file.
pub struct WriteLock {
    _file: File,
}

/// Take the edit lock for `config`, waiting for any other holder. The lock
/// file sits beside it, as `<name>.lock`.
pub fn lock(config: &Path) -> std::io::Result<WriteLock> {
    let target = resolve_link(config);
    let mut name = target
        .file_name()
        .map(|n| n.to_os_string())
        .unwrap_or_else(|| "config.yaml".into());
    name.push(".lock");
    let lock_path = target.with_file_name(name);
    if let Some(dir) = lock_path.parent() {
        if !dir.as_os_str().is_empty() {
            std::fs::create_dir_all(dir)?;
        }
    }
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)?;
    file.lock()?;
    Ok(WriteLock { _file: file })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set(key: &str, v: Value) -> Op {
        Op::Set(path(key), v)
    }
    fn s(v: &str) -> Value {
        Value::String(v.to_string())
    }

    /// A hand-edited file: comments everywhere, keys in no particular order,
    /// mixed quoting, a sequence at its key's indentation and a nested block.
    const HAND_EDITED: &str = "\
# My node. Do not lose this comment.
public_name: \"alice-m4\"   # what the map shows

# Ports
port: 8080
shard:
  # chain settings
  forward_chain:
    serve: true # keep serving
  max_tokens: 256
initial_peers:
- /dns/a.example/tcp/1/p2p/QmA   # first
- /dns/b.example/tcp/2/p2p/QmB
model: 'unsloth/Llama-3.1-8B-Instruct'

# trailing comment
";

    #[test]
    fn set_changes_only_the_value_and_keeps_the_comment() {
        let out = apply(HAND_EDITED, &[set("port", Value::from(9000))]).unwrap();
        assert_eq!(out, HAND_EDITED.replace("port: 8080", "port: 9000"));
        let out = apply(HAND_EDITED, &[set("public_name", s("bob"))]).unwrap();
        assert_eq!(
            out,
            HAND_EDITED.replace(
                "public_name: \"alice-m4\"   # what the map shows",
                "public_name: bob   # what the map shows"
            )
        );
    }

    #[test]
    fn set_a_nested_key_in_place() {
        let out = apply(
            HAND_EDITED,
            &[set("shard.forward_chain.serve", Value::Bool(false))],
        )
        .unwrap();
        assert_eq!(
            out,
            HAND_EDITED.replace("serve: true # keep serving", "serve: false # keep serving")
        );
    }

    #[test]
    fn a_new_key_goes_at_the_end_of_its_mapping() {
        let out = apply(HAND_EDITED, &[set("shard.backend", s("mlx"))]).unwrap();
        assert_eq!(
            out,
            HAND_EDITED.replace("  max_tokens: 256\n", "  max_tokens: 256\n  backend: mlx\n")
        );
        let out = apply(HAND_EDITED, &[set("use_gpu", Value::Bool(false))]).unwrap();
        assert_eq!(
            out,
            HAND_EDITED.replace(
                "model: 'unsloth/Llama-3.1-8B-Instruct'\n",
                "model: 'unsloth/Llama-3.1-8B-Instruct'\nuse_gpu: false\n"
            )
        );
    }

    #[test]
    fn missing_parents_are_created() {
        let out = apply(HAND_EDITED, &[set("contribute.shards", Value::Bool(true))]).unwrap();
        assert_eq!(
            out,
            HAND_EDITED.replace(
                "model: 'unsloth/Llama-3.1-8B-Instruct'\n",
                "model: 'unsloth/Llama-3.1-8B-Instruct'\ncontribute:\n  shards: true\n"
            )
        );
    }

    #[test]
    fn remove_takes_the_key_and_its_value_and_nothing_else() {
        let out = apply(HAND_EDITED, &[Op::Remove(path("initial_peers"))]).unwrap();
        assert_eq!(
            out,
            HAND_EDITED.replace(
                "initial_peers:\n- /dns/a.example/tcp/1/p2p/QmA   # first\n- /dns/b.example/tcp/2/p2p/QmB\n",
                ""
            )
        );
    }

    #[test]
    fn removing_the_last_key_removes_the_empty_parent() {
        let text = "a: 1\nshard:\n  max_tokens: 5\nb: 2\n";
        let out = apply(text, &[Op::Remove(path("shard.max_tokens"))]).unwrap();
        assert_eq!(out, "a: 1\nb: 2\n");
        let out = apply(
            HAND_EDITED,
            &[Op::Remove(path("shard.forward_chain.serve"))],
        )
        .unwrap();
        assert_eq!(
            out,
            HAND_EDITED.replace("  forward_chain:\n    serve: true # keep serving\n", "")
        );
    }

    #[test]
    fn removing_an_absent_key_changes_nothing() {
        for key in ["nope", "shard.nope", "port.nope", "nope.deeper"] {
            assert_eq!(
                apply(HAND_EDITED, &[Op::Remove(path(key))]).unwrap(),
                HAND_EDITED,
                "{key}"
            );
        }
    }

    #[test]
    fn a_sequence_value_replaces_a_scalar() {
        let text = "a: 1\nlist: x # note\nb: 2\n";
        let out = apply(text, &[set("list", Value::Sequence(vec![s("p"), s("q")]))]).unwrap();
        assert_eq!(out, "a: 1\nlist: # note\n  - p\n  - q\nb: 2\n");
    }

    #[test]
    fn strings_that_would_read_as_something_else_are_quoted() {
        let out = apply(
            "a: 1\n",
            &[
                set("name", s("true")),
                set("n", s("08")),
                set("multi", s("x\ny")),
            ],
        )
        .unwrap();
        let doc = parse_doc(&out).unwrap();
        assert_eq!(get_path(&doc, &path("name")), Some(&s("true")));
        assert_eq!(get_path(&doc, &path("n")), Some(&s("08")));
        assert_eq!(get_path(&doc, &path("multi")), Some(&s("x\ny")));
    }

    #[test]
    fn an_empty_file_and_an_empty_flow_mapping_take_new_keys() {
        for text in ["", "\n", "# just a comment\n", "{}\n", "---\n"] {
            let out = apply(
                text,
                &[set("port", Value::from(1)), set("shard.backend", s("mlx"))],
            )
            .unwrap();
            let doc = parse_doc(&out).unwrap();
            assert_eq!(
                get_path(&doc, &path("port")),
                Some(&Value::from(1)),
                "{text:?} -> {out:?}"
            );
            assert_eq!(
                get_path(&doc, &path("shard.backend")),
                Some(&s("mlx")),
                "{text:?} -> {out:?}"
            );
            if text.contains('#') {
                assert!(out.contains("# just a comment"), "{out:?}");
            }
        }
    }

    #[test]
    fn an_empty_nested_mapping_takes_new_keys() {
        // yaml_edit leaves `shard: {}` behind when it removes the last key.
        for text in [
            "shard: {}\nport: 1\n",
            "shard:\nport: 1\n",
            "shard: {} # keep\nport: 1\n",
        ] {
            let out = apply(text, &[set("shard.max_tokens", Value::from(9))]).unwrap();
            let doc = parse_doc(&out).unwrap();
            assert_eq!(
                get_path(&doc, &path("shard.max_tokens")),
                Some(&Value::from(9)),
                "{out}"
            );
            assert!(out.ends_with("port: 1\n"), "{out}");
            if text.contains("# keep") {
                assert!(out.contains("# keep"), "{out}");
            }
        }
    }

    #[test]
    fn crlf_and_a_bom_survive() {
        let text = "\u{feff}# c\r\nport: 1\r\nblocks: 4\r\n";
        let out = apply(text, &[set("port", Value::from(2))]).unwrap();
        assert_eq!(out, "\u{feff}# c\r\nport: 2\r\nblocks: 4\r\n");
    }

    #[test]
    fn a_flow_mapping_without_comments_is_rewritten() {
        let text = "{port: 1, shard: {backend: mlx}}\n";
        let out = apply(text, &[set("shard.max_tokens", Value::from(3))]).unwrap();
        let doc = parse_doc(&out).unwrap();
        assert_eq!(
            get_path(&doc, &path("shard.max_tokens")),
            Some(&Value::from(3))
        );
        assert_eq!(get_path(&doc, &path("port")), Some(&Value::from(1)));
    }

    #[test]
    fn a_layout_it_cannot_follow_with_comments_is_refused() {
        let text = "# mine\nshard: {backend: mlx}\n";
        let err = apply(text, &[set("shard.max_tokens", Value::from(3))]).unwrap_err();
        assert!(matches!(err, EditError::WouldLoseComments { .. }), "{err}");
    }

    #[test]
    fn a_file_that_does_not_parse_is_refused() {
        assert!(matches!(
            apply("port: [1\n", &[set("port", Value::from(2))]),
            Err(EditError::Parse(_))
        ));
        assert!(matches!(
            apply("- a\n- b\n", &[set("port", Value::from(2))]),
            Err(EditError::Parse(_))
        ));
    }

    #[test]
    fn a_hash_inside_a_value_is_not_a_comment() {
        let text = "url: http://h/#frag\nname: 'a # b' # real\n";
        let out = apply(text, &[set("name", s("c"))]).unwrap();
        assert_eq!(out, "url: http://h/#frag\nname: c # real\n");
        assert!(!has_comments("url: http://h/#frag\n"));
        assert!(has_comments("url: x # y\n"));
    }

    #[test]
    fn several_ops_apply_in_order() {
        let out = apply(
            HAND_EDITED,
            &[
                set("port", Value::from(1)),
                Op::Remove(path("shard.max_tokens")),
                set("shard.local_route", s("only")),
            ],
        )
        .unwrap();
        let want = HAND_EDITED
            .replace("port: 8080", "port: 1")
            .replace("  max_tokens: 256\n", "  local_route: only\n");
        assert_eq!(out, want);
    }

    #[test]
    fn write_atomic_replaces_and_keeps_permissions() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("config.yaml");
        std::fs::write(&p, "a: 1\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        write_atomic(&p, "a: 2\n").unwrap();
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "a: 2\n");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&p).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        let leftovers: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "temp files left: {leftovers:?}");
    }

    #[cfg(unix)]
    #[test]
    fn write_atomic_writes_through_a_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real.yaml");
        let link = dir.path().join("config.yaml");
        std::fs::write(&real, "a: 1\n").unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();
        write_atomic(&link, "a: 2\n").unwrap();
        assert!(std::fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(std::fs::read_to_string(&real).unwrap(), "a: 2\n");
    }
}
