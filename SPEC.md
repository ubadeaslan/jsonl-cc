# `.vsk` container format (v2)

This document specifies the on-disk format produced by `vsk cc` and consumed by
`vsk dc`, well enough to write an independent decoder. All multi-byte integers
are explicitly tagged below as either **BE** (big-endian fixed) or **uvarint**
(LEB128 unsigned, 7 bits/byte, low groups first). `zigzag(n) = (n << 1) ^ (n >> 63)`.

The encoder races several candidate pipelines and keeps the smallest, so the same
input may produce any of the methods below. Decoding is driven entirely by the
header — the decoder never needs to know which heuristic the encoder used.

## 1. File header

| Field | Type | Notes |
|---|---|---|
| magic | 4 bytes | ASCII `VSK2` |
| trailing | u8 | 1 if the original file ended with `\n`, else 0 |
| method | u8 | `0x00–0x05` = raw, `0xFE` = T, `0xFF` = split |

The decoder reconstructs lines, then joins them with `\n`, appending a final
`\n` iff `trailing == 1`.

Backend ids (used wherever a backend is named): `0` zstd-19, `1` bz2-9,
`2` brotli-11-w24 (C), `3` bwt (internal BWT + context-mixing), `4` brotli-11-w24
(Rust), `5` cm (internal PAQ-lite context-mixing).

## 2. Method payloads

### 2.1 Raw (`method = bk`, `bk ∈ 0..=5`)
The rest of the file is `backend[bk]`-compressed original bytes. Decode =
`bk_decompress(bk, rest)`.

### 2.2 T (`method = 0xFE`) — single combined stream
| Field | Type |
|---|---|
| bk | u8 (backend id) |
| sl | uvarint (uncompressed STRUCT length) |
| comp | bytes (to EOF) |

`blob = bk_decompress(bk, comp)`; `STRUCT = blob[..sl]`, `TEXT = blob[sl..]`;
then decode §3.

### 2.3 Split (`method = 0xFF`) — two streams, two backends
| Field | Type |
|---|---|
| bks | u8 (STRUCT backend) |
| bkx | u8 (TEXT backend) |
| ls | u32 BE (compressed STRUCT length) |
| comp_struct | `ls` bytes |
| comp_text | bytes (to EOF) |

`STRUCT = bk_decompress(bks, comp_struct)`, `TEXT = bk_decompress(bkx, comp_text)`;
then decode §3.

## 3. STRUCT / TEXT streams (columnar model)

The STRUCT stream is parsed sequentially; the TEXT stream is a side-channel of
raw bytes read in the order referenced below.

```
STRUCT:
  n            uvarint                       # line count
  bitmap       ceil(n/8) bytes              # bit j = 1 -> line j uses M_PY spacing
  n_exc        uvarint                       # exception (raw) line count
  exc[n_exc]:  delta_j uvarint, len uvarint  # delta from previous exc index;
                                             # `len` raw bytes live in TEXT
  n_shapes     uvarint
  shapes[]:    sl uvarint, then sl × (key_index uvarint)
  shape_id[]   uvarint  per NON-exception line, in line order
  nk           uvarint                       # number of distinct keys
  keys[nk]:    len uvarint, len UTF-8 bytes
  columns[nk]:                               # one block per key
    tags       n bytes                       # one tag per line (see below)
    imode      u8                            # 0 plain, 1 delta
    ilen       uvarint, ilen bytes           # zigzag uvarints (delta if imode=1)
    flen       uvarint, flen bytes           # f64 little-endian × (flen/8)
    smode      u8                            # 0 dict, 1 uuid
      dict:    nu uvarint                     # unique strings are in TEXT as
                                             #   (len uvarint, bytes) × nu
               ns uvarint, ns × (idx uvarint) # index into the unique list
      uuid:    ns uvarint, ns × 16 bytes      # 36-char UUID packed to 16 bytes
TEXT:
  (exception raw lines, concatenated in exc order)
  (then, per dict column in column order: the nu unique strings, each
   len uvarint + bytes)
```

Tag values: `0` missing, `1` null, `2` false, `3` true, `4` int, `5` float,
`6` string, `7` nested-JSON (stored compact in the dict/TEXT path; re-spaced on
decode for M_PY lines).

Each non-exception line is rebuilt from its shape (the key order) and the
per-column cells, serialized in one of two canonical forms (compact `{"k":v}` or
Python `{"k": v}`) selected by the bitmap bit. Exception lines are emitted
verbatim from TEXT.

## 4. Internal BWT sub-format (backend id `3`)

When a stream is compressed with backend `3`, its bytes are:

```
0x01  coder:u8  t:u16 BE  nb:u32 BE
nb × ( primary:u32 BE  clen:u32 BE  block[clen] )
```

`coder` selects the post-BWT model (1/2/3); `t` is the count-decay threshold.
Each `block` is the context-mixing-coded BWT of one ≤16 MiB chunk; the block's
own first 4 bytes are the chunk's decoded length (u32 BE). A leading `0x00`
instead of `0x01` denotes the legacy header-less layout (`coder=1, t=96`).

## 5. Decoder robustness (normative)

A conforming decoder MUST NOT panic, hang, or exhaust memory on arbitrary or
truncated input. This implementation guarantees:

- Header length, magic, method byte, and every offset are bounds-checked and
  surface as a typed `DecodeError` (`Truncated` / `BadMagic` / `BadMethod` /
  `Corrupt`).
- Every count/length read from a stream is bounded against the remaining input
  size before it drives an allocation or loop.
- Total decoded output per decoder call is capped (`MAX_DECODE_OUT`, 256 MiB by
  default) so a small corrupt file cannot claim a huge output.
- A `catch_unwind` backstop converts any residual panic into `DecodeError::Corrupt`
  (defense-in-depth, not the primary mechanism).

See `docs/codec-notes.md` and the `fuzz` test module for the validation harness.
