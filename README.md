# jsonl-cc

A from-scratch, **structure-aware lossless compressor** for JSONL — built for
LLM agent transcripts and structured logs. Single Rust binary (`vsk`). Every
output is **byte-exact** by construction.

> **Honest headline.** On *synthetic* transcript data this codec beats general
> compressors by ~25%. But I tested it on my own *real* Claude transcripts and it
> ends up **roughly tied with brotli** (+0.35%). I dug into why (real transcript
> text is ~99% high-entropy prose that brotli's window already captures) and
> found the real, double-digit win is on **structured/log data**, not free text.
> The full story is in [docs/design.md](docs/design.md). I'd rather show you the
> honest number than a benchmark I rigged for myself.

## What I implemented from scratch (no compression libraries for the core)

- **Binary arithmetic coder** — carryless range coder (lpaq-style).
- **Context-mixing predictor (PAQ-class)** — order-0..6 byte contexts, word /
  word-bigram models, a match model, logistic mixing, and two SSE/APM refinement
  stages. Fully integer / deterministic.
- **BWT pipeline** — Burrows–Wheeler transform via suffix array, plus bespoke
  post-BWT models (run-length factorization + order-0/1/2/3 contexts with
  adaptive count decay) instead of the classic MTF+RLE.
- **Columnar transform for JSONL** — records are transposed into typed columns
  (tag / int / float / string / nested-json), with zigzag+delta varint integers,
  packed UUIDs, dictionary string coding, and a record-shape dictionary. Numbers
  and text are routed to separate streams so each compresses with the backend
  that suits it.
- **Correctness by construction** (see below).

## Results

**Real Claude transcripts** — 6 files, ~25 MB, 0 exceptions, byte-exact:

| | raw | brotli-11 | bz2-9 | **vsk** |
|---|---|---|---|---|
| total bytes | 25,290,419 | 9,555,952 | 11,042,413 | **9,522,899** |
| vs vsk | — | +0.35% | +13.8% | — |

→ a practical tie with brotli on real transcripts (they're mostly opaque text).

**Synthetic structured logs** (API logs, where the columnar transform pays off):

| | brotli-11 | xz-9e | zstd-22 | **vsk** |
|---|---|---|---|---|
| 16 MB API log | 2,042,364 | 1,998,400 | 2,109,336 | **1,505,939** |

→ ~26% smaller than brotli when the data is genuinely structured.

Neutral, tool-agnostic benchmark (and how to reproduce): the **jsonl-bench**
repo.

## Correctness by construction

Lossless compressors are only useful if they never corrupt data, so correctness
is enforced two ways:

1. **Per-line verification.** Each JSONL line is parsed and re-serialized in
   canonical form; if it doesn't reproduce the original *byte-for-byte*, that line
   is stored raw as an exception. So formatting edge cases (float repr, spacing,
   unicode escapes) can only cost ratio, never correctness.
2. **Whole-file self-check.** `cc` compresses, decompresses, and byte-compares on
   every run; a mismatch aborts before anything is written.

## Robustness (decoding untrusted input)

A decompressor is fed adversarial bytes by definition, so `dc` never panics,
hangs, or exhausts memory on corrupt or truncated input — it returns a typed
`DecodeError` and a non-zero exit code instead:

- The header (magic, method, every offset) is bounds-checked; bad input yields
  `Truncated` / `BadMagic` / `BadMethod` / `Corrupt`.
- Every count/length read from a stream is bounded against the remaining input
  before it drives an allocation or loop, and total decoded output per call is
  capped — so a 10-byte file can't claim a 4 GB output. A `catch_unwind` backstop
  converts any residual panic into a clean error (defense-in-depth).
- A dependency-free fuzz harness (`cargo test`) throws ~230k random / truncated /
  bit-flipped inputs at the decoder and asserts it never panics. For
  coverage-guided fuzzing see [`fuzz/`](fuzz/) (cargo-fuzz; Linux/CI — libFuzzer
  is awkward on native Windows).

The container format is specified in [SPEC.md](SPEC.md).

## Build & use

```sh
cargo build --release          # -> target/release/vsk

vsk cc input.jsonl out.vsk     # compress (self-verified)
vsk dc out.vsk back.jsonl      # decompress
vsk bench file...              # quick in-binary comparison vs brotli/bz2
vsk diag file.jsonl            # exception-rate diagnostics
```

The crate is **library + binary**: the CLI is a thin shell over a reusable API
(`vsk::split::{compress_file, decompress_file}`, the latter returning a typed
`Result`). `cargo test` runs the robustness/fuzz suite.

## More

- Design & the synthetic-vs-real benchmark story: [docs/design.md](docs/design.md)
- Internal path choices, negative results, real-data calibration:
  [docs/codec-notes.md](docs/codec-notes.md)
- Independent benchmark / leaderboard: **jsonl-bench** repo
