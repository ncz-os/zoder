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

#[allow(dead_code)]
fn estimate_tokens(bytes: u64) -> u64 {
    bytes.div_ceil(BYTES_PER_TOKEN)
}

/// Minimal reader for the fixture shape: {"turns":[{"role","source","content"}...]}.
/// Hand-written so the benchmark pulls in no serde build; the JSON decode is
/// not what is measured, the transcript traversal behind it is.
struct Json<'a> {
    b: &'a [u8],
    i: usize,
}

impl<'a> Json<'a> {
    fn new(s: &'a str) -> Self {
        Self { b: s.as_bytes(), i: 0 }
    }

    fn ws(&mut self) {
        while self.i < self.b.len() && (self.b[self.i] as char).is_ascii_whitespace() {
            self.i += 1;
        }
    }

    fn peek(&self) -> Option<u8> {
        self.b.get(self.i).copied()
    }

    fn expect(&mut self, c: u8) -> bool {
        self.ws();
        if self.peek() == Some(c) {
            self.i += 1;
            true
        } else {
            false
        }
    }

    /// A JSON string literal; escapes are decoded, invalid UTF-8 is replaced.
    fn string(&mut self) -> String {
        if !self.expect(b'"') {
            return String::new();
        }
        let mut out: Vec<u8> = Vec::new();
        while let Some(c) = self.peek() {
            self.i += 1;
            match c {
                b'"' => break,
                b'\\' => {
                    let e = match self.peek() {
                        Some(x) => {
                            self.i += 1;
                            x
                        }
                        None => break,
                    };
                    match e {
                        b'n' => out.push(b'\n'),
                        b't' => out.push(b'\t'),
                        b'r' => out.push(b'\r'),
                        b'/' => out.push(b'/'),
                        b'u' => {
                            let cp = self.hex4();
                            if (0xD800..=0xDBFF).contains(&cp) {
                                // High surrogate: only a well-formed `\uXXXX`
                                // low surrogate completes the pair. Anything
                                // else (missing, invalid or out-of-range) is
                                // replaced by a single U+FFFD, per the JSON
                                // spec.
                                if self.b.get(self.i..self.i + 2) == Some(b"\\u") {
                                    self.i += 2;
                                    let lo = self.hex4();
                                    if (0xDC00..=0xDFFF).contains(&lo) {
                                        let c = 0x10000
                                            + ((cp - 0xD800) << 10)
                                            + (lo - 0xDC00);
                                        self.push_cp(&mut out, c);
                                        continue;
                                    }
                                }
                                self.push_cp(&mut out, 0xfffd);
                            } else if (0xDC00..=0xDFFF).contains(&cp) {
                                self.push_cp(&mut out, 0xfffd);
                            } else {
                                self.push_cp(&mut out, cp);
                            }
                        }
                        other => out.push(other),
                    }
                }
                other => out.push(other),
            }
        }
        String::from_utf8_lossy(&out).into_owned()
    }

    /// Read the four hex digits of a \uXXXX escape.
    ///
    /// If fewer than four bytes remain, parse only the digits that are
    /// present (all invalid, so the value is replaced) and advance by the
    /// actual count, never past the end of the buffer.
    fn hex4(&mut self) -> u32 {
        let n = 4.min(self.b.len().saturating_sub(self.i));
        let hex = std::str::from_utf8(&self.b[self.i..self.i + n])
            .ok()
            .and_then(|h| u32::from_str_radix(h, 16).ok());
        self.i += n;
        match hex {
            Some(v) => v,
            None => 0xfffd,
        }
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
            Some(b'"') => {
                self.string();
            }
            Some(b'{') | Some(b'[') => {
                let start_is_obj = self.peek() == Some(b'{');
                let mut depth = 0i32;
                while let Some(c) = self.peek() {
                    self.i += 1;
                    match c {
                        b'"' => {
                            self.i -= 1;
                            // Inside an object the string is a key; consume
                            // its trailing ':' too, otherwise the colon
                            // would be scanned as value content and break
                            // nested-depth tracking.
                            self.string();
                            if start_is_obj {
                                self.ws();
                                if self.peek() == Some(b':') {
                                    self.i += 1;
                                }
                            }
                        }
                        b'{' | b'[' => depth += 1,
                        b'}' | b']' => {
                            depth -= 1;
                            if depth == 0 {
                                break;
                            }
                        }
                        _ => {}
                    }
                }
            }
            _ => {
                // number / true / false / null: consume the bare token
                while let Some(c) = self.peek() {
                    if c == b',' || c == b'}' || c == b']' {
                        break;
                    }
                    self.i += 1;
                }
            }
        }
    }

    fn turns(&mut self) -> Vec<Turn> {
        // Only a `"turns"` key belongs to the fixture object: it must sit at
        // brace depth 1 and in key position (right after `{` or `,`). A
        // "turns" string inside turn content — followed by ':', or inside an
        // array followed by a bare comma — must not be mistaken for it.
        let mut depth = 0i32;
        let mut last_brace = false;
        let mut key: Option<String> = None;
        while let Some(c) = self.peek() {
            match c {
                b'"' => {
                    let s = self.string();
                    if depth == 1 && last_brace {
                        let save = self.i;
                        self.ws();
                        if self.peek() == Some(b':') {
                            key = Some(s);
                        }
                        self.i = save;
                    }
                    last_brace = false;
                }
                b'{' => {
                    depth += 1;
                    self.i += 1;
                    last_brace = true;
                }
                b'}' => {
                    depth -= 1;
                    self.i += 1;
                    last_brace = false;
                    if depth <= 0 {
                        break;
                    }
                }
                b',' => {
                    self.i += 1;
                    self.ws();
                    last_brace = self.peek() == Some(b'{');
                    key = None;
                }
                b':' => {
                    self.i += 1;
                    self.ws();
                    // Only the top-level object's "turns" key is the array we
                    // want; turn content can itself contain the text "turns".
                    if key == Some("turns".to_string())
                        && depth == 1
                        && self.peek() == Some(b'[')
                    {
                        self.i += 1;
                        let mut out = Vec::new();
                        self.objects(&mut out);
                        return out;
                    }
                    self.skip_value();
                    key = None;
                }
                _ => self.i += 1,
            }
        }
        Vec::new()
    }

    fn objects(&mut self, out: &mut Vec<Turn>) {
        loop {
            self.ws();
            match self.peek() {
                None => return,
                Some(b']') => {
                    self.i += 1;
                    return;
                }
                Some(b'{') => {
                    self.i += 1;
                    out.push(self.object());
                }
                Some(_) => self.i += 1,
            }
        }
    }

    fn object(&mut self) -> Turn {
        let mut t = Turn {
            role: String::new(),
            content: String::new(),
            source: None,
        };
        while let Some(c) = self.peek() {
            self.ws();
            match self.peek() {
                Some(b'}') => {
                    self.i += 1;
                    return t;
                }
                Some(b'"') => {
                    let key = self.string();
                    self.ws();
                    if self.peek() == Some(b':') {
                        self.i += 1;
                    }
                    self.ws();
                    match key.as_str() {
                        "role" => t.role = self.string(),
                        "content" => t.content = self.string(),
                        "source" => {
                            t.source = Some(self.string());
                        }
                        _ => self.skip_value(),
                    }
                }
                _ => self.i += 1,
            }
            let _ = c;
        }
        t
    }
}

fn parse_turns(raw: &str) -> Vec<Turn> {
    Json::new(raw).turns()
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
    let (work, path) = (args[1].as_str(), args[2].as_str());
    let iters: usize = args.get(3).and_then(|n| n.parse().ok()).unwrap_or(1);
    let raw = std::fs::read_to_string(path).expect("read input");
    let turns = parse_turns(&raw);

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
