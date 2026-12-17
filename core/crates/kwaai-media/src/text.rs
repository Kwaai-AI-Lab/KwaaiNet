//! Turns streamed markdown reply text into speakable sentences.
//!
//! [`Speakable`] is fed tokens as they arrive and yields whole sentences as
//! soon as each one ends, so speech can start before the reply finishes.

/// A sentence with no terminator is cut here so TTS never waits on run-on text.
const MAX_SENTENCE_CHARS: usize = 300;

/// Bounds on a quick start's opening piece, in characters. One shorter than
/// the minimum would finish playing before the next piece is synthesised.
const MIN_OPENING_CHARS: usize = 12;
const MAX_OPENING_CHARS: usize = 60;

const ABBREVIATIONS: &[&str] = &[
    "e.g", "i.e", "etc", "vs", "mr", "mrs", "ms", "dr", "prof", "st", "approx", "fig",
];

#[derive(Debug, Default)]
pub struct Speakable {
    lines: LineFilter,
    sentences: SentenceSplitter,
}

impl Speakable {
    pub fn new() -> Self {
        Self::default()
    }

    /// As [`Self::new`], but the first piece may be less than a sentence: it
    /// ends at a comma or after about [`MAX_OPENING_CHARS`].
    pub fn quick_start() -> Self {
        let mut s = Self::default();
        s.sentences.opening = true;
        s
    }

    /// Appends reply text; returns the sentences it completed.
    pub fn push(&mut self, text: &str) -> Vec<String> {
        let filtered = self.lines.push(text);
        self.sentences.push(&filtered)
    }

    /// Flushes whatever remains as a final sentence.
    pub fn finish(&mut self) -> Vec<String> {
        let filtered = self.lines.finish();
        let mut out = self.sentences.push(&filtered);
        out.extend(self.sentences.finish());
        out
    }
}

/// Line-level markdown: drops fenced code, strips heading/list/quote markers.
#[derive(Debug, Default)]
struct LineFilter {
    mode: LineMode,
    in_code: bool,
}

#[derive(Debug)]
enum LineMode {
    /// Start of a line, held until it is clear what kind of line it is.
    Pending(String),
    Passing,
    Dropping,
}

impl Default for LineMode {
    fn default() -> Self {
        LineMode::Pending(String::new())
    }
}

impl LineFilter {
    fn push(&mut self, text: &str) -> String {
        let mut out = String::new();
        for c in text.chars() {
            match &mut self.mode {
                LineMode::Pending(p) if c == '\n' => {
                    let line = std::mem::take(p);
                    self.decide(&line, &mut out);
                    if matches!(self.mode, LineMode::Passing) {
                        out.push('\n');
                    }
                    self.mode = LineMode::default();
                }
                LineMode::Pending(p) => {
                    p.push(c);
                    if !" \t#>-*+0123456789.`".contains(c) {
                        let line = std::mem::take(p);
                        self.decide(&line, &mut out);
                    }
                }
                LineMode::Passing | LineMode::Dropping if c == '\n' => {
                    if matches!(self.mode, LineMode::Passing) {
                        out.push('\n');
                    }
                    self.mode = LineMode::default();
                }
                LineMode::Passing => out.push(c),
                LineMode::Dropping => {}
            }
        }
        out
    }

    fn finish(&mut self) -> String {
        let mut out = String::new();
        if let LineMode::Pending(p) = std::mem::take(&mut self.mode) {
            self.decide(&p, &mut out);
        }
        out
    }

    /// Classifies a line from its start; switches mode and emits the kept prefix.
    fn decide(&mut self, line: &str, out: &mut String) {
        if line.trim_start().starts_with("```") {
            self.in_code = !self.in_code;
            self.mode = LineMode::Dropping;
            return;
        }
        if self.in_code {
            self.mode = LineMode::Dropping;
            return;
        }
        out.push_str(strip_line_markers(line));
        self.mode = LineMode::Passing;
    }
}

fn strip_line_markers(line: &str) -> &str {
    let mut s = line.trim_start();
    s = s.trim_start_matches(['#', '>']).trim_start();
    for bullet in ["- ", "* ", "+ "] {
        if let Some(rest) = s.strip_prefix(bullet) {
            return rest.trim_start();
        }
    }
    let digits = s.chars().take_while(char::is_ascii_digit).count();
    if digits > 0 {
        if let Some(rest) = s[digits..].strip_prefix(". ") {
            return rest.trim_start();
        }
    }
    s
}

#[derive(Debug, Default)]
struct SentenceSplitter {
    buf: String,
    /// Nothing spoken yet, and the first piece is to be short.
    opening: bool,
}

impl SentenceSplitter {
    /// Linear in the text pushed: each boundary search looks at no more than
    /// one sentence's worth of the buffer, and the buffer is shifted once.
    fn push(&mut self, text: &str) -> Vec<String> {
        self.buf.push_str(text);
        let mut out = Vec::new();
        let mut start = 0;
        while let Some(len) = boundary(&self.buf[start..], self.opening) {
            let spoken = clean_inline(&self.buf[start..start + len]);
            self.opening &= spoken.is_none();
            out.extend(spoken);
            start += len;
        }
        self.buf.drain(..start);
        out
    }

    fn finish(&mut self) -> Option<String> {
        clean_inline(&std::mem::take(&mut self.buf))
    }
}

/// Byte offset just past the first complete sentence in `b`, if there is one.
/// A sentence never runs past [`MAX_SENTENCE_CHARS`]: no terminator by then
/// means a cut, so nothing beyond it is scanned. With `opening`, the piece
/// also ends at a comma or after [`MAX_OPENING_CHARS`].
fn boundary(b: &str, opening: bool) -> Option<usize> {
    let mut it = b.char_indices().peekable();
    let mut chars = 0;
    while let Some((i, c)) = it.next() {
        if i > MAX_SENTENCE_CHARS {
            break;
        }
        chars += 1;
        let next = it.peek().map(|&(_, n)| n);
        let end = i + c.len_utf8();
        if c == '\n' {
            return Some(end);
        }
        if matches!(c, '.' | '!' | '?')
            && next.is_some_and(char::is_whitespace)
            && !(c == '.' && is_abbreviation(&b[..i], &b[end..]))
        {
            return Some(end);
        }
        if opening && !in_link(&b[..i]) {
            let comma = matches!(c, ',' | ';' | ':')
                && chars >= MIN_OPENING_CHARS
                && next.is_some_and(char::is_whitespace);
            // A space, so that no word is split.
            if comma || (chars > MAX_OPENING_CHARS && c == ' ') {
                return Some(end);
            }
        }
    }
    (b.len() > MAX_SENTENCE_CHARS).then(|| {
        let cut = floor_char_boundary(b, MAX_SENTENCE_CHARS);
        b[..cut]
            .rfind(", ")
            .map(|i| i + 2)
            .or_else(|| b[..cut].rfind(' ').map(|i| i + 1))
            .unwrap_or(cut)
    })
}

/// Whether the '.' between `before` and `after` ends an abbreviation, an
/// initial or a list number rather than a sentence.
fn is_abbreviation(before: &str, after: &str) -> bool {
    let word = before
        .rsplit(|c: char| c.is_whitespace() || c == '(')
        .next()
        .unwrap_or("");
    let lower = word.to_lowercase();
    // An initial, as in "J. R. R. Tolkien"; not "I", which ends sentences.
    let initial = word.len() == 1 && word != "I" && word.chars().all(|c| c.is_ascii_uppercase());
    // "No." only before a number, as in "No. 5". Undecided until the next word
    // arrives, which holds the boundary back rather than guessing.
    let number_sign = lower == "no"
        && after
            .trim_start()
            .chars()
            .next()
            .is_none_or(|c| c.is_ascii_digit());
    (!word.is_empty() && word.chars().all(|c| c.is_ascii_digit()))
        || ABBREVIATIONS.contains(&lower.as_str())
        || initial
        || number_sign
}

/// Whether `before` ends inside a markdown link, which must reach
/// [`clean_inline`] whole.
fn in_link(before: &str) -> bool {
    before
        .rfind('[')
        .is_some_and(|open| !before[open..].contains(')'))
}

fn floor_char_boundary(s: &str, mut i: usize) -> usize {
    while !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

/// Strips inline markdown; `None` when nothing speakable remains.
fn clean_inline(s: &str) -> Option<String> {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(open) = rest.find('[') {
        out.push_str(&rest[..open]);
        let after = &rest[open + 1..];
        match after.find("](").and_then(|mid| {
            after[mid + 2..]
                .find(')')
                .map(|close| (mid, mid + 2 + close + 1))
        }) {
            Some((mid, end)) => {
                out.push_str(&after[..mid]);
                rest = &after[end..];
            }
            None => {
                out.push('[');
                rest = after;
            }
        }
    }
    out.push_str(rest);
    let words: Vec<&str> = out
        .split_whitespace()
        .map(|w| {
            if w.starts_with("http://") || w.starts_with("https://") {
                "link"
            } else {
                w
            }
        })
        .collect();
    let joined = words
        .join(" ")
        .replace("**", "")
        .replace("__", "")
        .replace("~~", "")
        .replace(['*', '`'], "");
    joined
        .chars()
        .any(char::is_alphanumeric)
        .then(|| joined.trim().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn all(chunks: &[&str]) -> Vec<String> {
        let mut s = Speakable::new();
        let mut out: Vec<String> = chunks.iter().flat_map(|c| s.push(c)).collect();
        out.extend(s.finish());
        out
    }

    #[test]
    fn sentences_emit_as_they_complete() {
        let mut s = Speakable::new();
        assert!(s.push("Hello there").is_empty());
        assert_eq!(s.push(". How are"), vec!["Hello there."]);
        assert!(s.push(" you?").is_empty(), "no whitespace after '?' yet");
        assert_eq!(s.push(" Fine"), vec!["How are you?"]);
        assert_eq!(s.finish(), vec!["Fine"]);
    }

    #[test]
    fn token_by_token_matches_whole() {
        let text = "First one. Second, with e.g. an abbreviation! Third? Done";
        let whole = all(&[text]);
        let chars: Vec<String> = text.chars().map(String::from).collect();
        let per_char = all(&chars.iter().map(String::as_str).collect::<Vec<_>>());
        assert_eq!(whole, per_char);
        assert_eq!(
            whole,
            vec![
                "First one.",
                "Second, with e.g. an abbreviation!",
                "Third?",
                "Done"
            ]
        );
    }

    fn quick(text: &str) -> Vec<String> {
        let mut s = Speakable::quick_start();
        let mut out: Vec<String> = text
            .chars()
            .flat_map(|c| s.push(c.encode_utf8(&mut [0; 4])))
            .collect();
        out.extend(s.finish());

        let mut whole = Speakable::quick_start();
        let mut at_once = whole.push(text);
        at_once.extend(whole.finish());
        assert_eq!(out, at_once, "however the text arrives");
        out
    }

    #[test]
    fn quick_start_shortens_only_the_first_piece() {
        assert_eq!(
            quick("In most cases, yes, it works. After that, whole sentences."),
            vec![
                "In most cases,",
                "yes, it works.",
                "After that, whole sentences."
            ]
        );
        let long = "The quick brown fox jumps over the lazy dog and then it \
                    carries on running through the forest. Then, rest.";
        assert_eq!(
            quick(long),
            vec![
                "The quick brown fox jumps over the lazy dog and then it carries",
                "on running through the forest.",
                "Then, rest."
            ]
        );
    }

    #[test]
    fn quick_start_leaves_short_openings_numbers_and_links_whole() {
        assert_eq!(quick("Yes, it does. Ok"), vec!["Yes, it does.", "Ok"]);
        assert_eq!(
            quick("It has about 12,000 of them. Ok"),
            vec!["It has about 12,000 of them.", "Ok"]
        );
        assert_eq!(
            quick("Please read [the guide, part two](https://x.y/z) first. Ok"),
            vec!["Please read the guide, part two first.", "Ok"]
        );
    }

    #[test]
    fn quick_start_waits_for_something_to_say() {
        assert_eq!(
            quick("---\nIn most cases, yes."),
            vec!["In most cases,", "yes."]
        );
    }

    #[test]
    fn code_blocks_are_skipped() {
        let out = all(&["Run this:\n```rust\nfn main() {}\n```\nThat is all."]);
        assert_eq!(out, vec!["Run this:", "That is all."]);
    }

    #[test]
    fn line_markers_and_inline_markdown_stripped() {
        let out = all(&[
            "# Title\n- **Bold** item\n2. Numbered `code` item\n> quoted\nSee [the docs](https://x.y/z) or https://a.b",
        ]);
        assert_eq!(
            out,
            vec![
                "Title",
                "Bold item",
                "Numbered code item",
                "quoted",
                "See the docs or link"
            ]
        );
    }

    #[test]
    fn numbers_are_not_boundaries() {
        assert_eq!(
            all(&["It costs 3.5 dollars. Step 2. is next."]),
            vec!["It costs 3.5 dollars.", "Step 2. is next."]
        );
    }

    #[test]
    fn run_on_text_is_cut() {
        let long = "word, ".repeat(100);
        let out = all(&[&long]);
        assert!(out.len() > 1);
        assert!(out.iter().all(|s| s.len() <= MAX_SENTENCE_CHARS));
    }

    #[test]
    fn single_letters_and_no_end_sentences() {
        assert_eq!(
            all(&["So do I. Then we left. I said no. Then J. R. R. Tolkien wrote No. 5 of them."]),
            vec![
                "So do I.",
                "Then we left.",
                "I said no.",
                "Then J. R. R. Tolkien wrote No. 5 of them."
            ]
        );
        let mut s = Speakable::new();
        assert!(
            s.push("Item No. ").is_empty(),
            "undecided until the next word"
        );
        assert_eq!(s.push("5 is gone. Next"), vec!["Item No. 5 is gone."]);
    }

    /// One large push must cost time in proportion to its length. Before,
    /// each 300-byte cut rescanned and copied the whole rest of the buffer.
    #[test]
    fn a_large_push_is_linear() {
        let time = |n: usize| {
            let text = "word ".repeat(n / 5);
            let t = std::time::Instant::now();
            let out = all(&[&text]);
            assert!(out.iter().all(|s| s.len() <= MAX_SENTENCE_CHARS));
            t.elapsed()
        };
        let small = time(200_000);
        let large = time(1_600_000);
        // 8x the input: linear is ~8x, the old quadratic splitter ~64x.
        assert!(
            large < small * 24,
            "{small:?} for 200 KB, {large:?} for 1.6 MB"
        );
    }

    #[test]
    fn nothing_speakable_is_dropped() {
        assert!(all(&["```\nonly code\n```\n", "---\n"]).is_empty());
    }
}
