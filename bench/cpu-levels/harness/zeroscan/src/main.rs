//! Deterministic, LLM-free micro-harness for CPU-level (target-cpu) A/B tests.
//!
//! Every workload is a pure function of its inputs and prints a digest of its
//! result, so a build at any `-C target-cpu` level can be checked for
//! byte-identical output (the harness itself is a correctness oracle) while its
//! wall time is measured. Output format, one line per run:
//!
//! ```text
//! <workload> <iterations> <digest-hex>
//! ```
//!
//! `--timed` runs the full per-workload iteration count and only prints the
//! timing-relevant marker (`timed <elapsed-millis>`) — the shell driver takes
//! the median of >=10 such runs. Without `--timed` it runs once and prints the
//! digests, which `run.sh` diffs across levels to prove the optimization moved
//! no bits.
//!
//! Usage: `zeroscan <input-repo> <workdir> [--timed | --digest]`

use std::collections::BTreeMap;
use std::fs;
use std::hash::{Hash, Hasher};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Instant;

use std::hint::black_box;

// --- tiny workloads --------------------------------------------------------

const WORKLOADS: &[&str] = &[
    "scan", "diff", "pack", "json", "hash", "regex",
];

/// Probe workloads exercise identical code with data small enough to stay in
/// L1/L2, so they measure the *binary's* ISA code paths and nothing else. They
/// are the regression test's positive control: a binary built for a higher
/// target-cpu must beat the v2 binary on these, proving the CPU-level pipeline
/// works before any main-workload number (which is memory-bound) is believed.
const PROBES: &[&str] = &["probe_ctz", "probe_hash"];

/// A file we decided to read: relative path plus its text.
struct FileText {
    path: String,
    text: String,
}

/// Deterministic digest of a byte stream (SipHash; ISA-independent).
fn digest_bytes(bytes: &[u8]) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    bytes.hash(&mut h);
    h.finish()
}

fn hex(v: u64) -> String {
    format!("{v:016x}")
}

// --- workload 1: repo scan -------------------------------------------------

/// Walk `root` and return every non-hidden regular file below it, sorted.
fn collect_files(root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(rd) = fs::read_dir(&dir) else { continue };
        for entry in rd.flatten() {
            let path = entry.path();
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.starts_with('.') && name != "." {
                continue;
            }
            let Ok(ft) = entry.file_type() else { continue };
            if ft.is_dir() {
                // Skip build and VCS scratch trees; they are not inputs.
                if name == "target" || name == "node_modules" {
                    continue;
                }
                stack.push(path);
            } else if ft.is_file() {
                out.push(path);
            }
        }
    }
    out.sort();
    out
}

/// Scan: for every text file, count lines / words / bytes and keep a digest of
/// the whole corpus. This is the "repo scan" path: directory walk + read +
/// byte classification, the pattern zoder uses when it inventories a repo.
fn work_scan(files: &[FileText], iterations: usize) -> u64 {
    let mut acc = 0u64;
    for _ in 0..iterations {
        let mut lines = 0usize;
        let mut words = 0usize;
        let mut bytes = 0usize;
        let mut line_bytes = 0usize;
        for f in files {
            bytes += f.text.len();
            for b in f.text.bytes() {
                if b == b'\n' {
                    lines += 1;
                    if line_bytes > 0 {
                        words += 1;
                    }
                    line_bytes = 0;
                } else if b == b' ' || b == b'\t' {
                    if line_bytes > 0 {
                        words += 1;
                    }
                    line_bytes = 0;
                } else {
                    line_bytes += 1;
                }
            }
            if line_bytes > 0 {
                words += 1;
                line_bytes = 0;
            }
        }
        acc = acc
            .wrapping_mul(31)
            .wrapping_add((lines as u64) ^ ((words as u64) << 20) ^ (bytes as u64));
    }
    acc
}

// --- workload 2: unified-diff parsing --------------------------------------

/// Minimal unified-diff parser: per file, count `+`/`-` lines and the hunk
/// headers, and sum the added/removed byte lengths. This mirrors zoder's
/// `review_diff` chunking (line-oriented parsing of a large diff).
fn work_diff(diff: &str, iterations: usize) -> u64 {
    let mut acc = 0u64;
    for _ in 0..iterations {
        let mut file_bytes = 0u64;
        let mut adds = 0usize;
        let mut dels = 0usize;
        let mut hunks = 0usize;
        let mut added_bytes = 0usize;
        let mut removed_bytes = 0usize;
        for line in diff.split_inclusive('\n') {
            if let Some(rest) = line.strip_prefix("diff --git ") {
                // Keep the bytes after "diff --git " so the digest mixes in
                // every file header, not just the last one.
                file_bytes = file_bytes.wrapping_add(rest.len() as u64);
                continue;
            }
            if line.starts_with("+++ ") || line.starts_with("--- ") {
                continue;
            }
            if line.starts_with("@@") {
                hunks += 1;
                continue;
            }
            if let Some(body) = line.strip_prefix('+') {
                adds += 1;
                added_bytes += body.len();
            } else if let Some(body) = line.strip_prefix('-') {
                dels += 1;
                removed_bytes += body.len();
            }
        }
        acc = acc
            .wrapping_mul(131)
            .wrapping_add((adds as u64) ^ ((dels as u64) << 8) ^ ((hunks as u64) << 24))
            .wrapping_add(file_bytes)
            .wrapping_add(added_bytes as u64)
            .wrapping_add(removed_bytes as u64);
    }
    acc
}

/// Scan a tree and render it as a large synthetic unified diff. Used as the
/// deterministic diff fixture: the same tree always yields the same bytes.
fn render_diff(files: &[FileText]) -> String {
    let mut out = String::new();
    for f in files {
        out.push_str(&format!("diff --git a/{p} b/{p}\n", p = f.path));
        out.push_str(&format!("--- a/{p}\n+++ b/{p}\n", p = f.path));
        let n = f.text.lines().count();
        out.push_str(&format!("@@ -1,{n} +1,{n} @@\n"));
        for line in f.text.lines() {
            out.push('+');
            out.push_str(line);
            out.push('\n');
        }
    }
    out
}

// --- workload 3: context packing -------------------------------------------

/// A message-shaped turn (role + content) for the packer.
#[derive(Clone)]
struct Turn {
    role: &'static str,
    content: String,
}

/// Packing: estimate bytes -> tokens, cap oversized tool output, then fold
/// stale turns into a digest. This is the zoder context-optimizer hot path
/// (`estimate_tokens`, `cap_tool_output`, `elide_stale`, `digest_turns`)
/// reproduced without its crate dependencies so any Rust toolchain can
/// build the harness.
fn work_pack(turns: &[Turn], iterations: usize) -> u64 {
    let mut acc = 0u64;
    for _ in 0..iterations {
        // 1. token estimate (bytes / 4, the standard rule of thumb)
        let bytes_before: u64 = turns.iter().map(|t| t.content.len() as u64).sum();
        let tokens = bytes_before / 4;

        // 2. cap every tool result to 64 KiB, stubbing the excess.
        let capped: Vec<Turn> = turns
            .iter()
            .map(|t| {
                if t.role == "tool" && t.content.len() > 64 * 1024 {
                    let mut c = String::with_capacity(64 * 1024 + 64);
                    c.push_str("[elided: ");
                    // Slice on a char boundary: fixture text is UTF-8.
                    let mut cut = 64.min(t.content.len());
                    while !t.content.is_char_boundary(cut) {
                        cut -= 1;
                    }
                    c.push_str(&t.content[..cut]);
                    c.push_str(&format!(" bytes={}]", t.content.len()));
                    Turn {
                        role: t.role,
                        content: c,
                    }
                } else {
                    t.clone()
                }
            })
            .collect();

        // 3. fold every turn older than the last 24 into a digest of paths
        //    and decisions.
        let keep = 24.min(capped.len());
        let cutoff = capped.len() - keep;
        let mut files: BTreeMap<String, usize> = BTreeMap::new();
        let mut digest_bytes = 0usize;
        for t in &capped[..cutoff] {
            digest_bytes += t.content.len();
            for word in t.content.split_whitespace() {
                if word.contains('/') && word.len() > 2 {
                    *files.entry(word.to_string()).or_insert(0) += 1;
                }
            }
        }
        let digest_len: usize = files.keys().map(|k| k.len() + 2).sum();

        acc = acc
            .wrapping_mul(17)
            .wrapping_add(tokens)
            .wrapping_add((digest_len as u64) << 12)
            .wrapping_add((digest_bytes as u64) << 1);
    }
    acc
}

// --- workload 4: transcript JSON (de)serialization -------------------------

/// A transcript record: enough fields that the JSON writer walks a wide struct.
#[derive(Clone)]
struct Record {
    role: String,
    content: String,
    tokens: u64,
    files: Vec<String>,
}

fn json_escape_into(s: &str, out: &mut String) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
}

fn serialize_records(records: &[Record]) -> String {
    let mut out = String::with_capacity(records.len() * 256);
    out.push('[');
    for (i, r) in records.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push_str("{\"role\":");
        json_escape_into(&r.role, &mut out);
        out.push_str(",\"tokens\":");
        out.push_str(&r.tokens.to_string());
        out.push_str(",\"files\":[");
        for (j, f) in r.files.iter().enumerate() {
            if j > 0 {
                out.push(',');
            }
            json_escape_into(f, &mut out);
        }
        out.push_str("],\"content\":");
        json_escape_into(&r.content, &mut out);
        out.push('}');
    }
    out.push(']');
    out
}

/// Deserialize by finding `"tokens":<n>` / `"content":"..."` substrings: a
/// byte-wise scan over a large JSON document (the regex-free path serde_json
/// takes for simple shapes).
fn parse_tokens_sum(json: &str) -> u64 {
    let mut sum = 0u64;
    let mut i = 0usize;
    let bytes = json.as_bytes();
    while i + 9 < bytes.len() {
        if &bytes[i..i + 9] == b"\"tokens\":" {
            let mut j = i + 9;
            let mut n = 0u64;
            while j < bytes.len() && bytes[j].is_ascii_digit() {
                n = n * 10 + (bytes[j] - b'0') as u64;
                j += 1;
            }
            sum += n;
            i = j;
        } else {
            i += 1;
        }
    }
    sum
}

fn work_json(records: &[Record], iterations: usize) -> u64 {
    let mut acc = 0u64;
    for _ in 0..iterations {
        let text = serialize_records(records);
        let tokens = parse_tokens_sum(&text);
        acc = acc
            .wrapping_mul(29)
            .wrapping_add(text.len() as u64)
            .wrapping_add(tokens << 3)
            .wrapping_add(digest_bytes(text.as_bytes()));
    }
    acc
}

// --- workload 5: hashing / compression-ish checksum ------------------------

/// A tiny two-lane checksum over a byte stream. The accumulate loop is the
/// shape of the hashing crates zoder/zeroclaw use for cache keys; without
/// pulling them in, `blake3`-class crates still exercise SIMD through their
/// own code, so this lane only measures the generic scalar path. It exists so
/// the report has a hashing number, not as a proxy for `blake3`.
fn checksum(data: &[u8]) -> (u64, u64) {
    let mut a = 1u64;
    let mut b = 0u64;
    let mut i = 0usize;
    while i + 8 <= data.len() {
        let w = u64::from_le_bytes(data[i..i + 8].try_into().unwrap());
        a = a.wrapping_mul(0x1000000_01b3) ^ w;
        b = b.rotate_left(5) ^ a;
        i += 8;
    }
    while i < data.len() {
        a = a.wrapping_mul(0x1000000_01b3) ^ data[i] as u64;
        b = b.rotate_left(5) ^ a;
        i += 1;
    }
    (a, b)
}

fn work_hash(files: &[FileText], iterations: usize) -> u64 {
    let mut acc = 0u64;
    for _ in 0..iterations {
        for f in files {
            let (a, b) = checksum(f.text.as_bytes());
            acc = acc.wrapping_add(a).wrapping_add(b.rotate_left(21));
        }
    }
    acc
}

// --- workload 6: regex-free grep --------------------------------------------

/// Grep: count lines matching a needle with the classic first-byte skip
/// (`std::str::find`), the memchr-style path a regex crate's literal
/// prefilter takes when the pattern has no metacharacters.
fn work_grep(files: &[FileText], needles: &[&str], iterations: usize) -> u64 {
    let mut acc = 0u64;
    for _ in 0..iterations {
        let mut hits = 0usize;
        for f in files {
            for line in f.text.lines() {
                for n in needles {
                    if line.contains(n) {
                        hits += 1;
                    }
                }
            }
        }
        acc = acc.wrapping_mul(13).wrapping_add(hits as u64);
    }
    acc
}

// --- probes: pure ISA micro-workloads for the regression test --------------

/// Pure scalar arithmetic with no overflow checks and no vectorizable loop:
/// LLVM emits it unchanged at every target-cpu, so it is the *baseline-stable*
/// half of the probe pair. The regression test divides ISA-sensitive time by
/// this ratio to cancel machine noise before comparing levels.
fn work_probe_ctz(iterations: usize) -> u64 {
    let mut acc = 0x2545f4914f6cdd1du64;
    let mut seed: u64 = 0x0123_4567_89ab_cdef;
    for _ in 0..iterations {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        acc = acc.wrapping_mul(seed | 1);
        acc = (acc.rotate_left(11) ^ acc.rotate_right(5)).rotate_right(3);
        black_box(seed);
    }
    acc
}

/// Small-buffer byte hashing (4 KiB working set, eight independent lanes).
/// LLVM auto-vectorizes the lane accumulators with SSE2 at v2 and 256-bit AVX2
/// at v3, so a v3 binary is faster and a v4 binary (which keeps 256-bit
/// vectors for integer code) lands near v3. This is the ISA-sensitive half of
/// the probe pair.
fn work_probe_hash(iterations: usize) -> u64 {
    let buf: Vec<u8> = (0..4096).map(|i| (i * 31 + 7) as u8).collect();
    let mut acc = 0u64;
    for _ in 0..iterations {
        let mut lanes = [0u8; 256];
        for chunk in buf.chunks_exact(256) {
            for (lane, b) in lanes.iter_mut().zip(chunk) {
                *lane = lane.wrapping_add(*b);
            }
        }
        let sum = lanes.iter().map(|b| *b as u64).sum::<u64>();
        acc = acc.wrapping_mul(0x9e37_79b9_7f4a_7c15).wrapping_add(sum);
        black_box(&buf);
    }
    acc
}

// --- driver ----------------------------------------------------------------

/// Per-workload iteration counts: enough work that each workload takes tens of
/// milliseconds, so the timing noise stays well under a 1% effect size.
fn iterations_for(workload: &str) -> usize {
    match workload {
        "scan" => 20,
        "diff" => 12,
        "pack" => 60,
        "json" => 40,
        "hash" => 60,
        "regex" => 25,
        _ => unreachable!(),
    }
}

fn read_text_files(root: &Path) -> Vec<FileText> {
    let mut out = Vec::new();
    for path in collect_files(root) {
        // Only text-ish sources: skip anything that does not look like UTF-8.
        let Ok(bytes) = fs::read(&path) else { continue };
        let Ok(text) = String::from_utf8(bytes) else {
            continue;
        };
        let rel = path
            .strip_prefix(root)
            .unwrap_or(&path)
            .to_string_lossy()
            .into_owned();
        out.push(FileText { path: rel, text });
    }
    out
}

fn main() {
    let mut args = std::env::args().skip(1);
    let input = PathBuf::from(args.next().expect("usage: zeroscan <repo> <workdir> [--timed]"));
    let workdir = PathBuf::from(args.next().expect("usage: zeroscan <repo> <workdir> [--timed]"));
    let mode = args.next().unwrap_or_else(|| "--timed".into());
    let timed = match mode.as_str() {
        "--timed" => true,
        "--digest" => false,
        "--probe" => true,
        other => panic!("unknown mode {other}"),
    };
    let probe_only = mode == "--probe";

    fs::create_dir_all(&workdir).expect("create workdir");

    let files = read_text_files(&input);
    let diff = render_diff(&files);

    // A transcript with mixed short and very long tool results.
    let mut turns: Vec<Turn> = Vec::new();
    let roles = ["system", "user", "assistant", "tool"];
    for (i, f) in files.iter().enumerate().take(2000) {
        let role = roles[i % roles.len()];
        let content = if role == "tool" {
            // Oversized tool output so cap_tool_output has real work to do.
            // Cap the per-file payload so a corpus with a few very large files
            // cannot balloon the transcript into an out-of-memory allocation
            // (2000 files x 4x an unbounded file would grow without limit).
            const TOOL_BLOB_CAP: usize = 64 * 1024;
            let mut body = f.text.repeat(4);
            body.truncate(TOOL_BLOB_CAP);
            format!("{} {}", f.path, body)
        } else {
            format!("please review {}", f.path)
        };
        turns.push(Turn { role, content });
    }
    let records: Vec<Record> = files
        .iter()
        .take(1200)
        .map(|f| Record {
            role: "assistant".into(),
            content: f.text.chars().take(20_000).collect(),
            tokens: (f.text.len() / 4) as u64,
            files: vec![f.path.clone(), f.path.to_uppercase()],
        })
        .collect();
    let needles = ["fn ", "pub struct", "impl ", "use std::", "target-cpu"];

    let mut digest_out = vec![];
    let mut run = |w: &str, iters: usize| {
        let start = Instant::now();
        let acc = match w {
            "scan" => work_scan(&files, iters),
            "diff" => work_diff(&diff, iters),
            "pack" => work_pack(&turns, iters),
            "json" => work_json(&records, iters),
            "hash" => work_hash(&files, iters),
            "regex" => work_grep(&files, &needles, iters),
            "probe_ctz" => work_probe_ctz(iters),
            "probe_hash" => work_probe_hash(iters),
            _ => unreachable!(),
        };
        let elapsed = start.elapsed();
        black_box(acc);
        if timed {
            println!("timed {} {} {}", w, elapsed.as_micros(), hex(acc));
        } else {
            digest_out.push(format!("{} {} {}", w, iters, hex(acc)));
        }
    };

    let selected: Vec<&str> = if probe_only {
        PROBES.to_vec()
    } else {
        WORKLOADS.to_vec()
    };
    for w in selected {
        let iters = if w.starts_with("probe_") { 400_000 } else { iterations_for(w) };
        run(w, iters);
    }

    if !timed {
        let mut fh = fs::File::create(workdir.join("digests.txt")).expect("write digests");
        writeln!(fh, "files={} diff_bytes={}", files.len(), diff.len()).expect("write digests");
        for line in digest_out {
            writeln!(fh, "{line}").expect("write digests");
        }
    }
}
