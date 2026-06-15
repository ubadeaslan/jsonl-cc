# vsk — internals and real-data notes

This document is specific to the vsk codec: candidate-path choices, stream-level
breakdown, failed experiments (negative results), and calibration on real
transcripts. The neutral leaderboard and the comparison across all tools live in
the separate **jsonl-bench** repo.

## 1. Internal path choices and stream breakdown

For each file vsk races candidate paths and keeps the smallest (never-lose):

| File | Chosen path | Note |
|---|---|---|
| agent_buyuk | split+bwt | columnar split; text stream via bwt3 |
| agent_orta | split+bwt | same |
| agent_kucuk | split+brotli | on the small file brotli won the text |
| apilog_buyuk | split+bwt | UUID dictionary + timestamp-delta columns |
| apilog_orta | split+brotli | same structure, brotli won the text |

### agent_buyuk stream-level comparison

vsk's split transform divides the file into two streams. Compressing the same
streams with zpaq-m5 as well gives an engine-independent comparison:

| Stream | Raw (B) | vsk | zpaq-m5 | Leader |
|---|---|---|---|---|
| STRUCT | 609,374 | **192,323** (brotli) | 194,442 | vsk |
| TEXT | 12,807,143 | 698,770 (bwt3) | **641,124** | zpaq (8.2%) |
| total (streams) | 13,416,517 | 891,093* | 835,566 | |
| raw file (whole) | 16,000,057 | 891,105 | 854,743 | |

*stream total excluding container overhead.

Two takeaways: (1) vsk's remaining gap to zpaq is entirely in the text engine; on
structure coding vsk leads. (2) **The split transform carries engine-independent
value:** zpaq compresses vsk's separated streams (835,566) 2.2% better than its
own whole-file result (854,743). The transform helps even when bolted onto a rival
engine.

## 2. Negative results (failed experiments)

| Experiment | Result | Why |
|---|---|---|
| Use PAQ-lite CM as the TEXT backend | 1,961,743 B (2.8x of bwt3), 62s | 1M-entry match table + order≤6 can't model long-range repetition in a 12.8 MB stream |
| XWRT-style word-dictionary pre-transform | +2,178 B (700,948 vs 698,770) | BWT already models word repetition; the codes break letter contexts |
| Use zstd-3 as the candidate-elimination predictor | split path lost on 3 files | small window mispredicts the family ranking (the predictor must be zstd-19) |
| O2 counter cap 2048/4096 | +63/+85 B | 1024 is optimal |
| Hash table 22→24 bit | -182 B (marginal) | collisions weren't the bottleneck |
| BWT decay T=48/64/128/192 | all ≥ T=96 | 96 is optimal |

## 3. Real-transcript validation (local, not redistributed)

corpus v1 is synthetic; the benchmark's corpus-composition note already says the
absolute ratios don't generalize. This section **measures** that: a run on 6 real
`~/.claude/projects` transcripts (~25 MB total). These files are private, are not
redistributed, and are not part of the corpus — but the method is reproducible by
anyone on their own transcripts: `vsk diag <file>` (exception rate) +
`vsk bench <files>` (ratio + roundtrip).

### 3.1 Exception rate + roundtrip

**Exceptions = 0 on all six files** (every line went through the columnar path)
and roundtrip is 6/6 byte-exact OK. The columnar parse is not a synthetic
artifact; it holds 100% on the real Claude transcript format.

| File | Lines | column-OK | exceptions | keys | shapes |
|---|---|---|---|---|---|
| T1 | 991 | 991 | 0 | 34 | 14 |
| T2 | 1663 | 1663 | 0 | 34 | 14 |
| T3 | 1513 | 1513 | 0 | 38 | 18 |
| T4 | 928 | 928 | 0 | 28 | 13 |
| T5 | 1120 | 1120 | 0 | 37 | 17 |
| T6 | 100 | 100 | 0 | 26 | 9 |

### 3.2 Ratio — on real data vsk ≈ brotli

Files anonymized by size. brotli = the in-binary brotli-11-w24; positive = vsk
smaller.

| File | Raw (B) | brotli (B) | bz2 (B) | vsk (B) | method | vs-br | vs-bz2 |
|---|---|---|---|---|---|---|---|
| T1 | 7,878,640 | 4,211,013 | 4,798,928 | **4,205,164** | T+brotli | +0.1% | +12.4% |
| T2 | 7,408,936 | 2,778,126 | 3,073,766 | **2,768,401** | T+brotli | +0.4% | +9.9% |
| T3 | 4,789,608 | 1,255,312 | 1,633,762 | **1,252,870** | split+brotli | +0.2% | +23.3% |
| T4 | 2,424,505 | 714,658 | 820,836 | **707,755** | split+brotli | +1.0% | +13.8% |
| T5 | 2,370,523 | 510,662 | 612,017 | **503,239** | split+brotli-rs | +1.5% | +17.8% |
| T6 | 418,207 | 86,181 | 103,104 | **85,470** | split+brotli | +0.8% | +17.1% |
| **TOTAL** | **25,290,419** | 9,555,952 | 11,042,413 | **9,522,899** | — | **+0.35%** | **+13.8%** |

Overall ratio 2.66x. vsk is smallest on every file (never-lose holds), but the
margin over brotli is **+0.1%…+1.5%, +0.35% overall** — a practical tie. The +25%
gap on the synthetic agent corpus is not realistic.

### 3.3 Why? — transcripts are ~99% text, brotli is already at the floor

Stream breakdown of the largest file (T1) via `vsk xdump`:

| Stream | Raw (B) | Compressed (B) | Share |
|---|---|---|---|
| STRUCT | 70,428 | 14,942 | ~1% of raw |
| TEXT | 7,564,862 | 4,190,311 | ~99% of raw |

Two takeaways: (1) A real agent transcript is almost entirely free-text payload;
vsk's main strength, the columnar structure coder, touches ~1% of the bytes.
(2) The text goes 7.56M → 4.19M = only 1.8x; real prose/code is high-entropy and
brotli's 16 MB window already spans **the whole file** and captures the long-range
repetition. So the text stream is near its entropy floor with no room left on top
— that is why vsk ties brotli.

Compare: on synthetic agent_buyuk the text was Markov-generated (12.8M → 0.70M =
18x); that big gap was an artifact of **low-entropy synthetic text**.

### 3.4 Cross-session dedup experiment

brotli compresses each file independently; a project's sessions, however, share a
lot of content (system prompt, CLAUDE.md, re-read files). Three transcripts of one
project, concatenated and measured:

| | Size (B) |
|---|---|
| sum of separate vsk | 1,296,464 |
| combined vsk | **1,253,146** (−3.3%) |
| combined brotli | 1,268,428 |

Cross-session repetition **exists but is small** (~3.3%), and once concatenated
brotli captures most of it too. So no easy large win here either.

### 3.5 Conclusion — sharpening the niche

The real data is clear: **on free-text-heavy agent transcripts vsk is tied with
brotli** (with a byte-exact guarantee and never-lose, but a negligible ratio
edge). vsk's real, double-digit, defensible advantage is on **structured/log
data** (apilog-type: +10–23% over brotli — see the API-log rows in the jsonl-bench
results), because there most of the bytes are columnar structure. The claim should
be positioned accordingly; for agent transcripts the correct sentence is "tied
with brotli, with a byte-exact guarantee."
