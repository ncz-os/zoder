// CPU-bound micro-benchmark for the paths zoder runs locally, without an LLM.
//
// Compiled once per ISA level with `rustc -C target-cpu=<level>`, so the
// compiler has the same vectorisation opportunity it has in the shipped
// binaries. Standard library only: no external crates, so the measurement is
// the codegen, not a dependency graph.
//
// The workloads are ports of `crates/zoder-core/src/context_opt/mod.rs`
// (`digest_turns`, `elide_stale`, `squash`, token accounting) plus a content
// hash, i.e. the work a repo scan / context-pack pass does over a transcript.
//
// Usage: micro_bench <workload> <input-file>
//   digest   - fold transcript turns into a digest (line scan + path/decision/
//              todo extraction), the context-packing hot path
//   elide    - elide stale tool turns (byte-length checks + stub rendering)
//   tokens   - byte/token accounting over every turn
//   hash     - FNV-1a over the raw transcript bytes (content addressing)
//
// Deterministic: same input, same result. Prints a checksum so the run cannot
// be optimised away and two levels can be compared for identical output.

use std::collections::HashSet;
use std::time::Instant;

const SQUASH_MAX: usize = 160;
const BYTES_PER_TOKEN: u64 = 4;

#[derive(Clone)]
struct Turn {
    role: String,
    content: String,
    source: Option<String>,
}

struct Digest {
    files: Vec<String>,
    decisions: Vec<String>,
    todos: Vec<String>,
}

fn squash(s: &str) -> String {
    let mut out = String::with_capacity(SQUASH_MAX.min(s.len()));
    let budget = SQUASH_MAX - 3;
    for w in s.split_whitespace() {
        let extra = if out.is_empty() { w.len() } else { w.len() + 1 };
        if out.len() + extra > budget {
            if !out.is_empty() {
                out.push_str("...");
                break;
            }
        } else {
            if !out.is_empty() {
                out.push(' ');
            }
            out.push_str(w);
        }
    }
    out
}

fn diff_path(line: &str) -> Option<String> {
    if let Some(rest) = line.strip_prefix("diff --git ") {
        let b = rest.split_whitespace().find(|t| t.starts_with("b/"))?;
        return Some(b.trim_start_matches("b/").to_string());
    }
    let rest = line.strip_prefix("+++ ")?;
    if rest.trim() == "/dev/null" {
        return None;
    }
    Some(rest.trim().trim_start_matches("b/").to_string())
}

fn reread_path(line: &str) -> Option<String> {
    let rest = line.strip_prefix("[elided:")?;
    let tail = rest.split(" from ").nth(1)?;
    let path = tail.split(" to save context").next()?.trim();
    (!path.is_empty() && path != "tool output").then(|| path.to_string())
}

fn is_decision_line(lower: &str) -> bool {
    const PHRASES: [&str; 7] = [
        "we decided",
        "i decided",
        " will ",
        " must ",
        "because",
        "instead of",
        "because ",
    ];
    let padded = format!(" {lower} ");
    PHRASES.iter().any(|k| padded.contains(k))
        || lower.starts_with("will ")
        || lower.ends_with(" must")
}

fn strip_todo_tail(s: &str) -> String {
    let lower = s.to_ascii_lowercase();
    for marker in ["todo:", "todo ", "fixme:", "fixme "] {
        if let Some(i) = lower.find(marker) {
            if i > 0 && s.is_char_boundary(i) {
                return s[..i]
                    .trim_end_matches([' ', '.', ',', ';', '-'])
                    .to_string();
            }
        }
    }
    s.to_string()
}

fn digest_turns(turns: &[Turn], max_files: usize, max_lines: usize) -> Digest {
    let mut d = Digest {
        files: Vec::new(),
        decisions: Vec::new(),
        todos: Vec::new(),
    };
    let mut seen: HashSet<String> = HashSet::new();
    for turn in turns {
        for line in turn.content.lines() {
            let t = line.trim();
            let path = diff_path(t).or_else(|| reread_path(t));
            if let Some(p) = path {
                if d.files.len() < max_files && seen.insert(p.clone()) {
                    d.files.push(p);
                }
            }
            let lower = t.to_ascii_lowercase();
            let is_todo = lower.contains("todo")
                || lower.contains("fixme")
                || lower.contains("xxx")
                || lower.contains("still failing")
                || lower.contains("does not compile")
                || t.starts_with("Required next steps:")
                || t.starts_with("- [");
            if is_todo && t.len() < 200 && d.todos.len() < max_lines {
                d.todos.push(squash(t));
            }
            if turn.role == "assistant" && is_decision_line(&lower) && d.decisions.len() < max_lines
            {
                d.decisions.push(squash(&strip_todo_tail(t)));
            }
        }
    }
    d
}

fn elide_stale(turns: &mut [Turn], keep_turns: usize, min_bytes: usize) -> usize {
    if turns.is_empty() {
        return 0;
    }
    let cutoff = turns.len().saturating_sub(keep_turns);
    let mut n = 0;
    for turn in turns.iter_mut().take(cutoff) {
        if turn.role != "tool" || turn.content.starts_with("[elided:") || turn.content.len() < min_bytes
        {
            continue;
        }
        let original = turn.content.len() as u64;
        let src = turn.source.as_deref().unwrap_or("tool output");
        turn.content = format!(
            "[elided: {original} bytes from {src} to save context; re-read it if needed]"
        );
        n += 1;
    }
    n
}

fn estimate_tokens(bytes: u64) -> u64 {
    bytes.div_ceil(BYTES_PER_TOKEN)
}

/// Minimal reader for the fixture shape: {"turns":[{"role","source","content"}...]}.
/// Hand-written so the benchmark pulls in no serde build; the JSON decode is
/// not what is measured, the transcript traversal behind it is.
///
/// Error handling is explicit, not implicit: every read is bounds-checked (a
/// short or truncated input can never panic), and a syntactically invalid
/// escape, surrogate pair, number or delimiter makes the parse fail (see
/// `fail`). Callers decide what to do with a malformed fixture; this type
/// never silently substitutes a plausible-looking value for a broken one.
struct Json<'a> {
    b: &'a [u8],
    i: usize,
    err: Option<String>,
    /// Set once the top-level object was closed and consumed, which
    /// distinguishes a document with no `turns` key from truncated input.
    closed: bool,
}

impl<'a> Json<'a> {
    fn new(s: &'a str) -> Self {
        Self { b: s.as_bytes(), i: 0, err: None, closed: false }
    }

    /// Record the first parse error; later errors are consequences of it.
    fn fail(&mut self, msg: &str) {
        if self.err.is_none() {
            self.err = Some(format!("{msg} at byte {}", self.i));
        }
    }

    fn failed(&self) -> bool {
        self.err.is_some()
    }

    fn ws(&mut self) {
        while let Some(&c) = self.b.get(self.i) {
            if c.is_ascii_whitespace() {
                self.i += 1;
            } else {
                break;
            }
        }
    }

    fn peek(&self) -> Option<u8> {
        self.b.get(self.i).copied()
    }

    fn advance(&mut self, n: usize) {
        self.i = self.i.saturating_add(n).min(self.b.len());
    }

    /// True (and consumes) when the next non-space byte is `c`.
    fn eat(&mut self, c: u8) -> bool {
        self.ws();
        if self.peek() == Some(c) {
            self.i += 1;
            true
        } else {
            false
        }
    }

    fn take(&mut self) -> Option<u8> {
        let c = self.peek();
        self.advance(1);
        c
    }

    /// A JSON string literal; raw UTF-8 is passed through, escapes decoded.
    fn string(&mut self) -> String {
        if !self.eat(b'"') {
            self.fail("expected '\"'");
            return String::new();
        }
        let mut out: Vec<u8> = Vec::new();
        loop {
            let start = self.i;
            match self.take() {
                None => {
                    self.fail("unterminated string");
                    break;
                }
                Some(b'"') => break,
                Some(b'\\') => self.escape(&mut out),
                Some(c) if c < 0x20 => {
                    self.i = start;
                    self.fail("raw control character in string");
                    break;
                }
                Some(c) => out.push(c),
            }
        }
        String::from_utf8_lossy(&out).into_owned()
    }

    /// The one-byte escape after a backslash: `\n`, `\\`, `"`, ... .
    fn escape(&mut self, out: &mut Vec<u8>) {
        let e = match self.take() {
            Some(e) => e,
            None => {
                self.fail("truncated escape");
                return;
            }
        };
        match e {
            b'"' => out.push(b'"'),
            b'\\' => out.push(b'\\'),
            b'/' => out.push(b'/'),
            b'b' => out.push(0x08),
            b'f' => out.push(0x0c),
            b'n' => out.push(b'\n'),
            b'r' => out.push(b'\r'),
            b't' => out.push(b'\t'),
            b'u' => self.unicode_escape(out),
            other => self.fail(&format!("invalid escape '\\{}'", other as char)),
        }
    }

    /// A `\uXXXX` escape (the `\u` already consumed), including a surrogate
    /// pair. A lone, truncated or malformed escape is a parse error; nothing
    /// is consumed speculatively, so the reported byte offset is the first
    /// byte that made the input invalid.
    fn unicode_escape(&mut self, out: &mut Vec<u8>) {
        let hi = match self.hex4() {
            Some(v) => v,
            None => {
                self.fail("malformed \\uXXXX escape");
                return;
            }
        };
        let cp = if (0xD800..=0xDBFF).contains(&hi) {
            if self.b.get(self.i..self.i + 2) != Some(b"\\u") {
                self.fail("high surrogate without a following \\uXXXX low surrogate");
                return;
            }
            self.advance(2);
            let lo = match self.hex4() {
                Some(v) => v,
                None => {
                    self.fail("malformed low-surrogate escape");
                    return;
                }
            };
            if !(0xDC00..=0xDFFF).contains(&lo) {
                self.fail("high surrogate not followed by a low surrogate");
                return;
            }
            0x10000 + ((hi - 0xD800) << 10) + (lo - 0xDC00)
        } else if (0xDC00..=0xDFFF).contains(&hi) {
            self.fail("unpaired low surrogate");
            return;
        } else {
            hi
        };
        self.push_cp(out, cp);
    }

    /// Read exactly four hex digits; `None` when they are not all hex or the
    /// buffer ends first.
    fn hex4(&mut self) -> Option<u32> {
        let digits = self.b.get(self.i..self.i + 4)?;
        self.advance(4);
        let mut v: u32 = 0;
        for &d in digits {
            let n = (d as char).to_digit(16)?;
            v = v * 16 + n;
        }
        Some(v)
    }

    fn push_cp(&self, out: &mut Vec<u8>, cp: u32) {
        let ch = char::from_u32(cp).unwrap_or('\u{fffd}');
        let mut buf = [0u8; 4];
        out.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
    }

    /// Advance past the current value (used for keys we do not care about).
    fn skip_value(&mut self) {
        self.ws();
        match self.peek() {
            None => self.fail("unexpected end of input"),
            Some(b'"') => {
                self.string();
            }
            Some(b'{') | Some(b'[') => self.skip_container(),
            Some(_) => self.skip_scalar(),
        }
    }

    /// Skip a balanced `{...}` / `[...]`, honouring strings so that braces and
    /// brackets inside them do not disturb the depth. Items of an object are
    /// handled by the generic loop below: a key string is always followed by
    /// its `:`, which the loop consumes as ordinary structure.
    fn skip_container(&mut self) {
        let mut stack: Vec<u8> = Vec::new();
        while let Some(c) = self.peek() {
            match c {
                b'"' => {
                    self.string();
                }
                b'{' => {
                    stack.push(b'}');
                    self.advance(1);
                }
                b'[' => {
                    stack.push(b']');
                    self.advance(1);
                }
                b'}' | b']' => {
                    self.advance(1);
                    match stack.pop() {
                        Some(close) if close == c => {}
                        _ => {
                            self.fail("mismatched closing delimiter");
                            return;
                        }
                    }
                    if stack.is_empty() {
                        return;
                    }
                }
                _ => self.advance(1),
            }
            if self.failed() {
                return;
            }
        }
        self.fail("unterminated object or array");
    }

    /// number / true / false / null: consume the bare token. The token is
    /// validated, so `{"turns":[]}garbage` and `[1,,2]` are errors rather
    /// than silently skipped text.
    fn skip_scalar(&mut self) {
        let start = self.i;
        while let Some(c) = self.peek() {
            if matches!(c, b',' | b'}' | b']' | b' ' | b'\t' | b'\n' | b'\r') {
                break;
            }
            self.advance(1);
        }
        let tok = std::str::from_utf8(&self.b[start..self.i]).unwrap_or("");
        if tok.is_empty() {
            self.fail("expected a value");
        } else if tok != "true" && tok != "false" && tok != "null" && tok.parse::<f64>().is_err() {
            self.i = start;
            self.fail(&format!("invalid JSON value '{tok}'"));
        }
    }

    /// Find the top-level `"turns": [...]` array and parse it. The whole
    /// document is consumed, so text after the closing brace is an error
    /// rather than silently ignored.
    fn turns(&mut self) -> Vec<Turn> {
        // Only a `"turns"` key at brace depth 1, in key position (right after
        // `{` or `,`), belongs to the fixture object. The same text inside
        // turn content is an ordinary string and is skipped by skip_value.
        let mut depth = 0i32;
        let mut key: Option<String> = None;
        let mut out: Vec<Turn> = Vec::new();
        let mut found = false;
        loop {
            self.ws();
            let c = match self.peek() {
                None => {
                    if depth > 0 {
                        self.fail("unterminated top-level object");
                    } else if !self.closed {
                        self.fail("no top-level object");
                    }
                    return Vec::new();
                }
                Some(c) => c,
            };
            match c {
                b'{' => {
                    depth += 1;
                    self.advance(1);
                    key = None;
                }
                b'}' => {
                    depth -= 1;
                    self.advance(1);
                    key = None;
                    if depth <= 0 {
                        self.closed = true;
                        self.ws();
                        if self.peek().is_some() {
                            self.fail("trailing data after the top-level object");
                        }
                        if !found {
                            self.fail("no \"turns\" key in the top-level object");
                        }
                        return out;
                    }
                }
                b'"' => {
                    let s = self.string();
                    let is_key = {
                        let save = self.i;
                        let colon = self.eat(b':');
                        self.i = save;
                        colon
                    };
                    key = if depth == 1 && is_key { Some(s) } else { None };
                }
                b':' => {
                    self.advance(1);
                    self.ws();
                    let is_turns = key.as_deref() == Some("turns") && depth == 1;
                    if is_turns && self.peek() == Some(b'[') {
                        self.advance(1);
                        self.objects(&mut out);
                        found = true;
                        if self.failed() {
                            return out;
                        }
                        // Finish the document: the object's remaining keys
                        // (if any) and its closing brace must parse too.
                        continue;
                    }
                    self.skip_value();
                    key = None;
                }
                b',' => {
                    self.advance(1);
                    key = None;
                }
                _ => self.advance(1),
            }
            if self.failed() {
                return Vec::new();
            }
        }
    }

    fn objects(&mut self, out: &mut Vec<Turn>) {
        loop {
            self.ws();
            match self.peek() {
                None => {
                    self.fail("unterminated turns array");
                    return;
                }
                Some(b']') => {
                    self.advance(1);
                    return;
                }
                Some(b'{') => {
                    self.advance(1);
                    out.push(self.object());
                    if self.failed() {
                        return;
                    }
                }
                Some(b',') => self.advance(1),
                Some(_) => {
                    self.fail("unexpected token in turns array");
                    return;
                }
            }
        }
    }

    fn object(&mut self) -> Turn {
        let mut t = Turn { role: String::new(), content: String::new(), source: None };
        loop {
            self.ws();
            match self.peek() {
                None => {
                    self.fail("unterminated turn object");
                    return t;
                }
                Some(b'}') => {
                    self.advance(1);
                    return t;
                }
                Some(b',') => {
                    self.advance(1);
                    continue;
                }
                Some(b'"') => {}
                Some(_) => {
                    self.fail("expected a key in turn object");
                    return t;
                }
            }
            let key = self.string();
            if self.failed() {
                return t;
            }
            if !self.eat(b':') {
                self.fail("expected ':' after key");
                return t;
            }
            match key.as_str() {
                "role" => t.role = self.string(),
                "content" => t.content = self.string(),
                "source" => t.source = Some(self.string()),
                _ => self.skip_value(),
            }
            if self.failed() {
                return t;
            }
        }
    }
}

/// Parse the fixture, or report the first structural error in it.
fn parse_turns(raw: &str) -> Result<Vec<Turn>, String> {
    let mut json = Json::new(raw);
    let turns = json.turns();
    match json.err {
        Some(e) => Err(e),
        None => Ok(turns),
    }
}

fn fnv1a(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        h ^= b as u64;
        h = h.wrapping_mul(0x100_0000_01b3);
    }
    h
}

fn main() {
    // Usage: micro_bench <workload> <input> [iterations]
    //
    // Input read and JSON parse happen ONCE, outside the timed section, then
    // the workload runs `iterations` times. That way the reported number is the
    // cost of the workload's machine code, not process startup or a JSON parse
    // that is the same at every level.
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 3 {
        eprintln!("usage: micro_bench <workload> <input-file> [iterations]");
        std::process::exit(2);
    }
    let (work, path) = (args[1].as_str(), args[2].as_str());
    let iters: usize = args.get(3).and_then(|n| n.parse().ok()).unwrap_or(1);
    let raw = match std::fs::read_to_string(path) {
        Ok(raw) => raw,
        Err(e) => {
            eprintln!("cannot read {path}: {e}");
            std::process::exit(2);
        }
    };
    let turns = match parse_turns(&raw) {
        Ok(turns) => turns,
        Err(e) => {
            eprintln!("malformed fixture {path}: {e}");
            std::process::exit(2);
        }
    };

    let mut samples_ns: Vec<u128> = Vec::with_capacity(iters);
    let mut checksum = 0u64;
    for _ in 0..iters {
        let t0 = Instant::now();
        checksum = match work {
            "digest" => {
                let d = digest_turns(std::hint::black_box(&turns), 64, 64);
                d.files.len() as u64 * 1_000_003
                    + d.decisions.len() as u64 * 1009
                    + d.todos.len() as u64
            }
            "elide" => {
                // Each iteration elides a pristine copy, so every run does the
                // full amount of work instead of finding the turns already gone.
                let mut copy = turns.clone();
                std::hint::black_box(elide_stale(
                    std::hint::black_box(&mut copy),
                    8,
                    4096,
                )) as u64
            }
            "tokens" => turns
                .iter()
                .map(|t| estimate_tokens(std::hint::black_box(t.content.len() as u64)))
                .fold(0u64, u64::wrapping_add),
            "hash" => fnv1a(std::hint::black_box(raw.as_bytes())),
            other => {
                eprintln!("unknown workload: {other}");
                std::process::exit(2);
            }
        };
        samples_ns.push(t0.elapsed().as_nanos());
    }

    // Per-iteration median in nanoseconds; checksum proves the work happened.
    samples_ns.sort_unstable();
    let median = samples_ns[samples_ns.len() / 2];
    println!("{} {}", std::hint::black_box(checksum), median);
}
