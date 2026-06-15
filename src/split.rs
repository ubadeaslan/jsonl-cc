// split.rs — codec_split.py + codec.py'nin tek-binary Rust portu.
// Sutun-yonlendirme: yapisal kolonlar (tag/int/float/dict-indeks/uuid) STRUCT
// akisina, metin payload'lari TEXT akisina ayrilir; her akis icin en iyi backend
// secilir. ASLA-KAYBETME: ham/T/split adaylarinin kucugu kazanir.
// Kanonik bicime birebir uymayan satirlar istisna olarak ham saklanir; boylece
// dosya duzeyinde byte-exact roundtrip her zaman garantidir.

use crate::jsonl::{self, Val, M_COMPACT, M_PY};
use rayon::prelude::*;
use std::collections::HashMap;
use std::time::Instant;

const T_MISSING: u8 = 0;
const T_NULL: u8 = 1;
const T_FALSE: u8 = 2;
const T_TRUE: u8 = 3;
const T_INT: u8 = 4;
const T_FLOAT: u8 = 5;
const T_STR: u8 = 6;
const T_JSON: u8 = 7;

const SM_DICT: u8 = 0;
const SM_UUID: u8 = 1;

const MAGIC: [u8; 4] = *b"VSK2";
const M_T: u8 = 0xFE; // tek akis: struct||text birlikte
const M_SPLIT: u8 = 0xFF; // iki akis, iki backend

const BK_ZSTD: u8 = 0;
const BK_BZ2: u8 = 1;
const BK_BR: u8 = 2; // C brotli (brotlic)
const BK_BWT: u8 = 3;
const BK_BRRS: u8 = 4; // Rust brotli portu: yapisal akislarda bazen C'den iyi
const BK_CM: u8 = 5; // PAQ-lite baglam-karisim motoru: metin akisinda CM sinifi aday
pub const BK_NAME: [&str; 6] = ["zstd", "bz2", "brotli", "bwt", "brotli-rs", "cm"];

// ---------- backend'ler ----------
pub fn bk_c(id: u8, data: &[u8]) -> Vec<u8> {
    match id {
        0 => zstd::stream::encode_all(data, 19).expect("zstd"),
        1 => {
            use std::io::Write;
            let mut e = bzip2::write::BzEncoder::new(Vec::new(), bzip2::Compression::new(9));
            e.write_all(data).unwrap();
            e.finish().unwrap()
        }
        2 => {
            use std::io::Write;
            let enc = brotlic::BrotliEncoderOptions::new()
                .quality(brotlic::Quality::new(11).unwrap())
                .window_size(brotlic::WindowSize::new(24).unwrap())
                .build()
                .unwrap();
            let mut w = brotlic::CompressorWriter::with_encoder(enc, Vec::new());
            w.write_all(data).unwrap();
            w.into_inner().unwrap()
        }
        3 => crate::file_bwt_compress(data),
        4 => {
            let mut out = Vec::new();
            let mut p = brotli::enc::BrotliEncoderParams::default();
            p.quality = 11;
            p.lgwin = 24;
            brotli::enc::BrotliCompress(&mut &data[..], &mut out, &p).expect("brotli-rs");
            out
        }
        5 => crate::compress(data),
        _ => unreachable!(),
    }
}

pub fn bk_d(id: u8, data: &[u8]) -> Vec<u8> {
    match id {
        0 => zstd::stream::decode_all(data).expect("zstd"),
        1 => {
            use std::io::Read;
            let mut d = bzip2::read::BzDecoder::new(data);
            let mut out = Vec::new();
            d.read_to_end(&mut out).unwrap();
            out
        }
        2 => {
            use std::io::Read;
            let mut d = brotlic::DecompressorReader::new(data);
            let mut out = Vec::new();
            d.read_to_end(&mut out).unwrap();
            out
        }
        3 => crate::file_bwt_decompress(data),
        4 => {
            use std::io::Read;
            let mut d = brotli::Decompressor::new(data, 1 << 16);
            let mut out = Vec::new();
            d.read_to_end(&mut out).unwrap();
            out
        }
        5 => crate::decompress(data),
        _ => unreachable!(),
    }
}

// ---------- varint / zigzag / uuid ----------
pub(crate) fn w_uv(buf: &mut Vec<u8>, mut n: u64) {
    loop {
        let b = (n & 0x7F) as u8;
        n >>= 7;
        if n != 0 {
            buf.push(b | 0x80);
        } else {
            buf.push(b);
            return;
        }
    }
}

pub(crate) fn r_uv(b: &[u8], pos: &mut usize) -> u64 {
    let mut shift = 0;
    let mut val = 0u64;
    loop {
        let x = b[*pos];
        *pos += 1;
        val |= ((x & 0x7F) as u64) << shift;
        if x & 0x80 == 0 {
            return val;
        }
        shift += 7;
    }
}

fn zz(n: i64) -> u64 {
    (n.wrapping_shl(1) ^ (n >> 63)) as u64
}

fn unzz(z: u64) -> i64 {
    ((z >> 1) as i64) ^ -((z & 1) as i64)
}

fn is_uuid(s: &[u8]) -> bool {
    if s.len() != 36 {
        return false;
    }
    for (i, &c) in s.iter().enumerate() {
        if i == 8 || i == 13 || i == 18 || i == 23 {
            if c != b'-' {
                return false;
            }
        } else if !(c.is_ascii_digit() || (b'a'..=b'f').contains(&c)) {
            return false;
        }
    }
    true
}

fn uuid_to_bytes(s: &[u8], out: &mut Vec<u8>) {
    let hex: Vec<u8> = s.iter().copied().filter(|&c| c != b'-').collect();
    for p in hex.chunks(2) {
        let h = (p[0] as char).to_digit(16).unwrap() * 16 + (p[1] as char).to_digit(16).unwrap();
        out.push(h as u8);
    }
}

fn bytes_to_uuid(b: &[u8]) -> Vec<u8> {
    let h: String = b.iter().map(|x| format!("{:02x}", x)).collect();
    format!(
        "{}-{}-{}-{}-{}",
        &h[0..8],
        &h[8..12],
        &h[12..16],
        &h[16..20],
        &h[20..32]
    )
    .into_bytes()
}

// ---------- sutunlu encode ----------
struct Row {
    fields: Vec<(usize, Val)>, // kaydin KENDI alan sirasi (sekil bunu korur)
    mode: u8,
    shape: u32, // sekil sozlugu indeksi: anahtar dizilisi
}

/// Satiri verilen alan sirasiyla yeniden uret (decode ile ayni insa).
fn ser_line(fields: &[(usize, Val)], keys: &[String], mode: u8, out: &mut Vec<u8>) {
    let spaced = mode == M_PY;
    out.push(b'{');
    for (i, (ki, v)) in fields.iter().enumerate() {
        if i > 0 {
            out.push(b',');
            if spaced {
                out.push(b' ');
            }
        }
        jsonl::ser_str(&keys[*ki], out);
        out.push(b':');
        if spaced {
            out.push(b' ');
        }
        jsonl::ser_val(v, spaced, spaced, out);
    }
    out.push(b'}');
}

pub fn encode_split(lines: &[&[u8]]) -> (Vec<u8>, Vec<u8>) {
    let n = lines.len();
    // 1) ayristir
    let parsed: Vec<Option<Vec<(String, Val)>>> =
        lines.par_iter().map(|l| jsonl::parse_obj_line(l)).collect();
    // 2) global anahtar sirasi (ilk gorulme)
    let mut keys: Vec<String> = Vec::new();
    let mut kidx: HashMap<String, usize> = HashMap::new();
    for p in parsed.iter().flatten() {
        for (k, _) in p {
            if !kidx.contains_key(k) {
                kidx.insert(k.clone(), keys.len());
                keys.push(k.clone());
            }
        }
    }
    // 3) dogrula: kaydin KENDI alan sirasiyla orijinal satir birebir uretilmeli;
    //    uretemeyen satir istisna (None) olur.
    let verified: Vec<Option<(Vec<(usize, Val)>, u8)>> = parsed
        .into_par_iter()
        .zip(lines.par_iter())
        .map(|(p, line)| {
            let f = p?;
            let fields: Vec<(usize, Val)> =
                f.into_iter().map(|(k, v)| (kidx[&k], v)).collect();
            for mode in [M_COMPACT, M_PY] {
                let mut t = Vec::with_capacity(line.len());
                ser_line(&fields, &keys, mode, &mut t);
                if t.as_slice() == *line {
                    return Some((fields, mode));
                }
            }
            None
        })
        .collect();
    // sekil sozlugu: anahtar dizilisi -> id
    let mut shapes: Vec<Vec<usize>> = Vec::new();
    let mut sidx: HashMap<Vec<usize>, u32> = HashMap::new();
    let rows: Vec<Option<Row>> = verified
        .into_iter()
        .map(|v| {
            let (fields, mode) = v?;
            let key_order: Vec<usize> = fields.iter().map(|x| x.0).collect();
            let shape = *sidx.entry(key_order.clone()).or_insert_with(|| {
                shapes.push(key_order);
                (shapes.len() - 1) as u32
            });
            Some(Row { fields, mode, shape })
        })
        .collect();

    // 4) akislari yaz
    let mut buf = Vec::new();
    let mut text = Vec::new();
    w_uv(&mut buf, n as u64);
    let mut bm = vec![0u8; n.div_ceil(8)];
    for (j, r) in rows.iter().enumerate() {
        if let Some(r) = r {
            if r.mode == M_PY {
                bm[j / 8] |= 1 << (j % 8);
            }
        }
    }
    buf.extend_from_slice(&bm);
    let exc: Vec<usize> = rows
        .iter()
        .enumerate()
        .filter(|(_, r)| r.is_none())
        .map(|(j, _)| j)
        .collect();
    w_uv(&mut buf, exc.len() as u64);
    let mut prev = 0usize;
    for &j in &exc {
        w_uv(&mut buf, (j - prev) as u64);
        prev = j;
        w_uv(&mut buf, lines[j].len() as u64);
        text.extend_from_slice(lines[j]);
    }
    w_uv(&mut buf, shapes.len() as u64);
    for s in &shapes {
        w_uv(&mut buf, s.len() as u64);
        for &ki in s {
            w_uv(&mut buf, ki as u64);
        }
    }
    for r in rows.iter().flatten() {
        w_uv(&mut buf, r.shape as u64);
    }
    w_uv(&mut buf, keys.len() as u64);
    for k in &keys {
        w_uv(&mut buf, k.len() as u64);
        buf.extend_from_slice(k.as_bytes());
    }

    for ki in 0..keys.len() {
        let mut tags = Vec::with_capacity(n);
        let mut ivals: Vec<i64> = Vec::new();
        let mut floats = Vec::new();
        let mut strs: Vec<Vec<u8>> = Vec::new(); // T_STR: ham utf8, T_JSON: kompakt json
        let mut has_json = false;
        for r in &rows {
            let v = r.as_ref().and_then(|r| {
                r.fields
                    .iter()
                    .find(|x| x.0 == ki)
                    .map(|x| (&x.1, r.mode))
            });
            match v {
                None => tags.push(T_MISSING),
                Some((Val::Null, _)) => tags.push(T_NULL),
                Some((Val::Bool(false), _)) => tags.push(T_FALSE),
                Some((Val::Bool(true), _)) => tags.push(T_TRUE),
                Some((Val::Int(x), _)) => {
                    tags.push(T_INT);
                    ivals.push(*x);
                }
                Some((Val::Float(x), _)) => {
                    tags.push(T_FLOAT);
                    floats.extend_from_slice(&x.to_le_bytes());
                }
                Some((Val::Str(s), _)) => {
                    tags.push(T_STR);
                    strs.push(s.as_bytes().to_vec());
                }
                Some((v, mode)) => {
                    tags.push(T_JSON);
                    has_json = true;
                    let mut sb = Vec::new();
                    jsonl::ser_val(v, false, mode == M_PY, &mut sb);
                    strs.push(sb);
                }
            }
        }
        buf.extend_from_slice(&tags);
        // int modu: duz zigzag mi, delta zigzag mi kucukse o (timestamp kolonlari)
        let mut plain = Vec::new();
        let mut delta = Vec::new();
        let mut prev = 0i64;
        for &v in &ivals {
            w_uv(&mut plain, zz(v));
            w_uv(&mut delta, zz(v.wrapping_sub(prev)));
            prev = v;
        }
        // mod secimi ham boyutla degil zstd-hizli tahminle: kisa ama yuksek
        // entropili delta, backend'de duz varint'lerden kotu sikisabiliyor.
        let (imode, ints) = if ivals.len() >= 64 {
            let zp = zstd::bulk::compress(&plain, 3).map(|c| c.len()).unwrap_or(usize::MAX);
            let zd = zstd::bulk::compress(&delta, 3).map(|c| c.len()).unwrap_or(usize::MAX);
            if zd < zp { (1u8, delta) } else { (0u8, plain) }
        } else if delta.len() < plain.len() {
            (1u8, delta)
        } else {
            (0u8, plain)
        };
        buf.push(imode);
        w_uv(&mut buf, ints.len() as u64);
        buf.extend_from_slice(&ints);
        w_uv(&mut buf, floats.len() as u64);
        buf.extend_from_slice(&floats);

        // UUID modu sadece sozlukten gercekten kucukse: tekrarli kolonlarda
        // (ornegin sessionId) sozluk 16B/deger yerine tek kopya saklar.
        let all_uuid = !has_json && !strs.is_empty() && strs.iter().all(|s| is_uuid(s));
        let use_uuid = all_uuid && {
            let n_uniq = strs.iter().collect::<std::collections::HashSet<_>>().len();
            n_uniq * 4 > strs.len() * 3
        };
        if use_uuid {
            buf.push(SM_UUID);
            w_uv(&mut buf, strs.len() as u64);
            for s in &strs {
                uuid_to_bytes(s, &mut buf);
            }
        } else {
            buf.push(SM_DICT);
            let mut uniq: Vec<&[u8]> = Vec::new();
            let mut idx: HashMap<&[u8], u64> = HashMap::new();
            for s in &strs {
                if !idx.contains_key(s.as_slice()) {
                    idx.insert(s.as_slice(), uniq.len() as u64);
                    uniq.push(s.as_slice());
                }
            }
            w_uv(&mut buf, uniq.len() as u64);
            for u in &uniq {
                w_uv(&mut text, u.len() as u64); // METIN -> ayri akis (BWT'ye gider)
                text.extend_from_slice(u);
            }
            w_uv(&mut buf, strs.len() as u64);
            for s in &strs {
                w_uv(&mut buf, idx[s.as_slice()]);
            }
        }
    }
    (buf, text)
}

// ---------- sutunlu decode ----------
enum Cell {
    Null,
    False,
    True,
    Int(i64),
    Float(f64),
    Str(Vec<u8>),
    Json(Vec<u8>),
}

pub fn decode_split(structb: &[u8], textb: &[u8]) -> Vec<Vec<u8>> {
    let b = structb;
    let mut pos = 0usize;
    let n = r_uv(b, &mut pos) as usize;
    // Faz 4 kaynak siniri: sayim/uzunluk alanlari girdiden buyuk olamaz
    // (bozuk varint hatasiz dev alloc/dongu tetiklemesin). Gecerli sayimlar
    // her zaman veri boyutundan kucuktur; bu sinir gecerli roundtrip'i etkilemez.
    let cap = b.len().saturating_add(textb.len());
    assert!(n <= cap.saturating_mul(8), "bozuk: satir sayisi siniri");
    let bm = &b[pos..pos + n.div_ceil(8)];
    pos += n.div_ceil(8);
    let mut tpos = 0usize;
    let n_exc = r_uv(b, &mut pos) as usize;
    assert!(n_exc <= cap, "bozuk: istisna sayisi siniri");
    let mut exc: HashMap<usize, &[u8]> = HashMap::new();
    let mut prev = 0usize;
    for _ in 0..n_exc {
        let j = prev + r_uv(b, &mut pos) as usize;
        prev = j;
        let ln = r_uv(b, &mut pos) as usize;
        exc.insert(j, &textb[tpos..tpos + ln]);
        tpos += ln;
    }
    let n_shapes = r_uv(b, &mut pos) as usize;
    assert!(n_shapes <= cap, "bozuk: sekil sayisi siniri");
    let mut shapes: Vec<Vec<usize>> = Vec::with_capacity(n_shapes.min(1 << 16));
    for _ in 0..n_shapes {
        let sl = r_uv(b, &mut pos) as usize;
        assert!(sl <= cap, "bozuk: sekil uzunlugu siniri");
        shapes.push((0..sl).map(|_| r_uv(b, &mut pos) as usize).collect());
    }
    let mut shape_of: HashMap<usize, usize> = HashMap::new();
    for j in 0..n {
        if !exc.contains_key(&j) {
            shape_of.insert(j, r_uv(b, &mut pos) as usize);
        }
    }
    let nk = r_uv(b, &mut pos) as usize;
    assert!(nk <= cap, "bozuk: anahtar sayisi siniri");
    let mut keys: Vec<String> = Vec::with_capacity(nk.min(1 << 16));
    for _ in 0..nk {
        let ln = r_uv(b, &mut pos) as usize;
        keys.push(String::from_utf8(b[pos..pos + ln].to_vec()).unwrap());
        pos += ln;
    }

    let mut recs: Vec<Vec<(usize, Cell)>> = (0..n).map(|_| Vec::new()).collect();
    for ki in 0..nk {
        let tags = &b[pos..pos + n];
        pos += n;
        let imode = b[pos];
        pos += 1;
        let ilen = r_uv(b, &mut pos) as usize;
        let iend = pos + ilen;
        let mut ints = Vec::new();
        let mut prev = 0i64;
        while pos < iend {
            let v = unzz(r_uv(b, &mut pos));
            let v = if imode == 1 { prev.wrapping_add(v) } else { v };
            prev = v;
            ints.push(v);
        }
        let flen = r_uv(b, &mut pos) as usize;
        assert!(flen <= cap, "bozuk: float blok siniri");
        let mut floats = Vec::with_capacity((flen / 8).min(1 << 16));
        for c in b[pos..pos + flen].chunks_exact(8) {
            floats.push(f64::from_le_bytes(c.try_into().unwrap()));
        }
        pos += flen;
        let smode = b[pos];
        pos += 1;
        let mut svals: Vec<Vec<u8>> = Vec::new();
        if smode == SM_UUID {
            let ns = r_uv(b, &mut pos) as usize;
            for _ in 0..ns {
                svals.push(bytes_to_uuid(&b[pos..pos + 16]));
                pos += 16;
            }
        } else {
            let nu = r_uv(b, &mut pos) as usize;
            assert!(nu <= cap, "bozuk: sozluk boyutu siniri");
            let mut uniq: Vec<&[u8]> = Vec::with_capacity(nu.min(1 << 16));
            for _ in 0..nu {
                let ln = r_uv(textb, &mut tpos) as usize;
                uniq.push(&textb[tpos..tpos + ln]);
                tpos += ln;
            }
            let ns = r_uv(b, &mut pos) as usize;
            for _ in 0..ns {
                let ix = r_uv(b, &mut pos) as usize;
                svals.push(uniq[ix].to_vec());
            }
        }
        let (mut ii, mut fi, mut si) = (0usize, 0usize, 0usize);
        for (j, &t) in tags.iter().enumerate() {
            let cell = match t {
                T_MISSING => continue,
                T_NULL => Cell::Null,
                T_FALSE => Cell::False,
                T_TRUE => Cell::True,
                T_INT => {
                    ii += 1;
                    Cell::Int(ints[ii - 1])
                }
                T_FLOAT => {
                    fi += 1;
                    Cell::Float(floats[fi - 1])
                }
                T_STR => {
                    si += 1;
                    Cell::Str(std::mem::take(&mut svals[si - 1]))
                }
                T_JSON => {
                    si += 1;
                    Cell::Json(std::mem::take(&mut svals[si - 1]))
                }
                _ => unreachable!(),
            };
            recs[j].push((ki, cell));
        }
    }

    // satirlari insa et (encode'daki ser_line ile birebir ayni bicim)
    (0..n)
        .map(|j| {
            if let Some(e) = exc.get(&j) {
                return e.to_vec();
            }
            let py = bm[j / 8] & (1 << (j % 8)) != 0;
            let mut out = Vec::new();
            out.push(b'{');
            // sekil, alanlarin orijinal dizilisini verir; hucreler ki-sirali geldi
            let ordered: Vec<&(usize, Cell)> = shapes[shape_of[&j]]
                .iter()
                .map(|ki| {
                    let i = recs[j].binary_search_by_key(ki, |x| x.0).unwrap();
                    &recs[j][i]
                })
                .collect();
            for (i, (ki, cell)) in ordered.into_iter().enumerate() {
                if i > 0 {
                    out.push(b',');
                    if py {
                        out.push(b' ');
                    }
                }
                jsonl::ser_str(&keys[*ki], &mut out);
                out.push(b':');
                if py {
                    out.push(b' ');
                }
                match cell {
                    Cell::Null => out.extend_from_slice(b"null"),
                    Cell::False => out.extend_from_slice(b"false"),
                    Cell::True => out.extend_from_slice(b"true"),
                    Cell::Int(x) => out.extend_from_slice(x.to_string().as_bytes()),
                    Cell::Float(x) => {
                        out.extend_from_slice(jsonl::fmt_f64(*x, py).as_bytes())
                    }
                    Cell::Str(s) => jsonl::ser_str(std::str::from_utf8(s).unwrap(), &mut out),
                    Cell::Json(s) => {
                        if py {
                            jsonl::respace(s, &mut out);
                        } else {
                            out.extend_from_slice(s);
                        }
                    }
                }
            }
            out.push(b'}');
            out
        })
        .collect()
}

// ---------- dosya konteyneri ----------
fn join_lines(lines: &[Vec<u8>], trailing: bool) -> Vec<u8> {
    let mut out = Vec::new();
    for (i, l) in lines.iter().enumerate() {
        if i > 0 {
            out.push(b'\n');
        }
        out.extend_from_slice(l);
    }
    if trailing {
        out.push(b'\n');
    }
    out
}

pub fn compress_file(data: &[u8]) -> Vec<u8> {
    let trailing = data.last() == Some(&b'\n');
    let mut lines: Vec<&[u8]> = if data.is_empty() {
        Vec::new()
    } else {
        data.split(|&c| c == b'\n').collect()
    };
    if trailing {
        lines.pop();
    }

    let (structb, textb) = encode_split(&lines);
    // ic dogrulama: split yolu satirlari birebir uretebiliyor mu?
    let split_ok = {
        let dec = decode_split(&structb, &textb);
        dec.len() == lines.len() && dec.iter().zip(&lines).all(|(a, b)| a.as_slice() == *b)
    };

    #[derive(Clone, Copy)]
    enum Task {
        Raw(u8),
        T(u8),
        S(u8),
        X(u8),
    }
    let mut tblob = Vec::new();
    if split_ok {
        tblob.extend_from_slice(&structb);
        tblob.extend_from_slice(&textb);
    }
    let timing = std::env::var("VSK_TIMING").is_ok();
    let run = |tasks: &[Task]| -> Vec<(Task, Vec<u8>)> {
        tasks
            .par_iter()
            .map(|t| {
                let t0 = Instant::now();
                let (c, fam, bk, src_len) = match *t {
                    Task::Raw(bk) => (bk_c(bk, data), "ham", bk, data.len()),
                    Task::T(bk) => (bk_c(bk, &tblob), "T", bk, tblob.len()),
                    Task::S(bk) => (bk_c(bk, &structb), "S", bk, structb.len()),
                    Task::X(bk) => (bk_c(bk, &textb), "X", bk, textb.len()),
                };
                if timing {
                    eprintln!(
                        "  [gorev] {:>4}+{:<9} {:>9} -> {:>9} B  {:>6.2}s",
                        fam,
                        BK_NAME[bk as usize],
                        src_len,
                        c.len(),
                        t0.elapsed().as_secs_f64()
                    );
                }
                (*t, c)
            })
            .collect()
    };

    // Asama 1: zstd-19 dort akista — hem gercek aday, hem aile tahmincisi.
    // (zstd-3 ile denendi: kucuk pencere aile siralamasini ters ongordu; zstd-19
    // tahmininin brotli'ye karsi gozlenen sapmasi ~%0.02.)
    let mut stage1 = vec![Task::Raw(BK_ZSTD)];
    if split_ok {
        stage1.extend([Task::T(BK_ZSTD), Task::S(BK_ZSTD), Task::X(BK_ZSTD)]);
    }
    let mut results = run(&stage1);
    let zof = |fam_zstd: &dyn Fn(&Task) -> bool| -> usize {
        results
            .iter()
            .find(|(t, _)| fam_zstd(t))
            .map(|(_, c)| c.len())
            .unwrap_or(usize::MAX)
    };
    let e_raw = zof(&|t| matches!(t, Task::Raw(_)));

    // Asama 2: geri kalan her sey + tahminle elenmis brotli'ler.
    let mut tasks = vec![Task::Raw(BK_BZ2), Task::Raw(BK_BWT)];
    const BRRS_MAX: usize = 2 << 20; // rust-brotli kopyasi sadece kucuk akislarda
    if split_ok {
        let e_t = zof(&|t| matches!(t, Task::T(_)));
        let e_sx = zof(&|t| matches!(t, Task::S(_)))
            .saturating_add(zof(&|t| matches!(t, Task::X(_))));
        tasks.extend([
            Task::T(BK_BZ2),
            Task::S(BK_BZ2),
            Task::S(BK_BR),
            Task::X(BK_BZ2),
            Task::X(BK_BWT),
        ]);
        // PAQ-lite CM denemesi: metin akisinda BWT'den 2x kotu cikti (uzun
        // menzilli tekrari yakalayamiyor) — sadece deney bayragıyla kosulur.
        if std::env::var("VSK_CM").is_ok() {
            tasks.push(Task::X(BK_CM));
        }
        if structb.len() < BRRS_MAX {
            tasks.push(Task::S(BK_BRRS));
        }
        // %0.4 marj: tahmin hatasinin ~20 kati guvenlik payi (asla-kaybetme korunur)
        let emin = e_raw.min(e_t).min(e_sx) as f64 * 1.004;
        if e_raw as f64 <= emin {
            tasks.push(Task::Raw(BK_BR));
        }
        if e_t as f64 <= emin {
            tasks.push(Task::T(BK_BR));
            if tblob.len() < BRRS_MAX {
                tasks.push(Task::T(BK_BRRS));
            }
        }
        if e_sx as f64 <= emin {
            tasks.push(Task::X(BK_BR));
            if textb.len() < BRRS_MAX {
                tasks.push(Task::X(BK_BRRS));
            }
        }
    } else {
        tasks.push(Task::Raw(BK_BR));
    }
    results.extend(run(&tasks));

    let pick = |f: &dyn Fn(&Task) -> Option<u8>| -> Option<(u8, &Vec<u8>)> {
        results
            .iter()
            .filter_map(|(t, c)| f(t).map(|bk| (bk, c)))
            .min_by_key(|(_, c)| c.len())
    };
    let best_raw = pick(&|t| match t {
        Task::Raw(bk) => Some(*bk),
        _ => None,
    })
    .unwrap();
    let mut out = MAGIC.to_vec();
    out.push(trailing as u8);

    let mut best: Vec<u8> = vec![best_raw.0]; // ham yol: method = backend id
    best.extend_from_slice(best_raw.1);
    if split_ok {
        let bt = pick(&|t| match t {
            Task::T(bk) => Some(*bk),
            _ => None,
        })
        .unwrap();
        let mut cand = vec![M_T, bt.0];
        w_uv(&mut cand, structb.len() as u64);
        cand.extend_from_slice(bt.1);
        if cand.len() < best.len() {
            best = cand;
        }
        let bs = pick(&|t| match t {
            Task::S(bk) => Some(*bk),
            _ => None,
        })
        .unwrap();
        let bx = pick(&|t| match t {
            Task::X(bk) => Some(*bk),
            _ => None,
        })
        .unwrap();
        let mut cand = vec![M_SPLIT, bs.0, bx.0];
        cand.extend_from_slice(&(bs.1.len() as u32).to_be_bytes());
        cand.extend_from_slice(bs.1);
        cand.extend_from_slice(bx.1);
        if cand.len() < best.len() {
            best = cand;
        }
    }
    out.extend_from_slice(&best);
    out
}

// Decode hatasi: bozuk/eksik/desteklenmeyen .vsk girdisi. CLI bunu temiz bir
// mesaja cevirir; panic ETMEZ (Faz 4 sertlestirme).
#[derive(Debug)]
pub enum DecodeError {
    Truncated,
    BadMagic,
    BadMethod(u8),
    Corrupt,
}
impl std::fmt::Display for DecodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DecodeError::Truncated => write!(f, "bozuk: dosya cok kisa (truncated)"),
            DecodeError::BadMagic => write!(f, "bozuk: VSK2 imzasi yok (bu bir .vsk dosyasi degil)"),
            DecodeError::BadMethod(b) => write!(f, "bozuk: bilinmeyen yontem bayti 0x{:02x}", b),
            DecodeError::Corrupt => write!(f, "bozuk: akis cozulemedi (gecersiz veya eksik veri)"),
        }
    }
}
impl std::error::Error for DecodeError {}

pub fn decompress_file(blob: &[u8]) -> Result<Vec<u8>, DecodeError> {
    // Sig dogrulama: net hatalar uret.
    if blob.len() < 6 {
        return Err(DecodeError::Truncated);
    }
    if blob[0..4] != MAGIC {
        return Err(DecodeError::BadMagic);
    }
    match blob[5] {
        M_SPLIT | M_T | 0..=5 => {}
        b => return Err(DecodeError::BadMethod(b)),
    }
    // Dispatch katmani noktasal Err uretir (offset/uzunluk dogrulamasi). Derin
    // cozuculer (bk_d / decode_split / file_bwt_decompress) yine de hostil baytta
    // panikleyebilir; catch_unwind son bir savunma agidir (defense-in-depth) —
    // kaynak sinirlari + sig dogrulama ile birlikte. Encode yolu kendini dogrular;
    // bu yalniz decode tarafidir.
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| decompress_file_inner(blob))) {
        Ok(r) => r,
        Err(_) => Err(DecodeError::Corrupt),
    }
}

fn decompress_file_inner(blob: &[u8]) -> Result<Vec<u8>, DecodeError> {
    let trailing = blob[4] != 0;
    let m = blob[5];
    let p = &blob[6..];
    match m {
        M_SPLIT => {
            if p.len() < 6 {
                return Err(DecodeError::Truncated);
            }
            let (bks, bkx) = (p[0], p[1]);
            let ls = u32::from_be_bytes(p[2..6].try_into().unwrap()) as usize;
            if 6 + ls > p.len() {
                return Err(DecodeError::Corrupt);
            }
            let (structb, textb) = rayon::join(
                || bk_d(bks, &p[6..6 + ls]),
                || bk_d(bkx, &p[6 + ls..]),
            );
            Ok(join_lines(&decode_split(&structb, &textb), trailing))
        }
        M_T => {
            if p.is_empty() {
                return Err(DecodeError::Truncated);
            }
            let bk = p[0];
            let mut pos = 1usize;
            let sl = r_uv(p, &mut pos) as usize;
            let blob2 = bk_d(bk, &p[pos..]);
            if sl > blob2.len() {
                return Err(DecodeError::Corrupt);
            }
            Ok(join_lines(&decode_split(&blob2[..sl], &blob2[sl..]), trailing))
        }
        bk => Ok(bk_d(bk, p)), // ham yol: dosyanin tamami
    }
}

pub fn method_of(blob: &[u8]) -> String {
    match blob[5] {
        M_SPLIT => format!("split+{}", BK_NAME[blob[7] as usize]),
        M_T => format!("T+{}", BK_NAME[blob[6] as usize]),
        bk => format!("ham+{}", BK_NAME[bk as usize]),
    }
}

// ---------- teshis ----------
/// Akislari ham olarak disari ver (xdump CLI modu icin).
pub fn dump_streams(data: &[u8]) -> (Vec<u8>, Vec<u8>) {
    let trailing = data.last() == Some(&b'\n');
    let mut lines: Vec<&[u8]> = if data.is_empty() {
        Vec::new()
    } else {
        data.split(|&c| c == b'\n').collect()
    };
    if trailing {
        lines.pop();
    }
    encode_split(&lines)
}

/// Istisna nedenlerini say: satirlarin ne kadari ayristirilamiyor, ne kadari
/// kendi sirasiyla uretilebilirken global anahtar sirasina uymuyor, vb.
pub fn diag(data: &[u8]) {
    let trailing = data.last() == Some(&b'\n');
    let mut lines: Vec<&[u8]> = if data.is_empty() {
        Vec::new()
    } else {
        data.split(|&c| c == b'\n').collect()
    };
    if trailing {
        lines.pop();
    }
    let parsed: Vec<Option<Vec<(String, Val)>>> =
        lines.par_iter().map(|l| jsonl::parse_obj_line(l)).collect();
    let mut keys: Vec<String> = Vec::new();
    let mut kidx: HashMap<String, usize> = HashMap::new();
    for p in parsed.iter().flatten() {
        for (k, _) in p {
            if !kidx.contains_key(k) {
                kidx.insert(k.clone(), keys.len());
                keys.push(k.clone());
            }
        }
    }
    let mut nshape: HashMap<Vec<usize>, u32> = HashMap::new();
    let (mut n_parse_fail, mut n_fmt_fail, mut n_ok) = (0, 0, 0);
    for (p, line) in parsed.iter().zip(&lines) {
        let Some(f) = p else {
            n_parse_fail += 1;
            continue;
        };
        let own: Vec<(usize, Val)> = f.iter().map(|(k, v)| (kidx[k], v.clone())).collect();
        let mut ok = false;
        for mode in [M_COMPACT, M_PY] {
            let mut t = Vec::new();
            ser_line(&own, &keys, mode, &mut t);
            if t.as_slice() == *line {
                ok = true;
                break;
            }
        }
        if ok {
            n_ok += 1;
            *nshape.entry(own.iter().map(|x| x.0).collect()).or_insert(0) += 1;
        } else {
            n_fmt_fail += 1;
        }
    }
    println!(
        "satir={}  kolon-OK={}  bicim-istisna={}  parse-istisna={}  anahtar={}  sekil={}",
        lines.len(),
        n_ok,
        n_fmt_fail,
        n_parse_fail,
        keys.len(),
        nshape.len()
    );
}

// ---------- benchmark ----------
fn kb(n: usize) -> String {
    if n < 1024 * 1024 {
        format!("{:.0}K", n as f64 / 1024.0)
    } else {
        format!("{:.1}M", n as f64 / 1024.0 / 1024.0)
    }
}

pub fn bench(paths: &[String]) {
    println!(
        "{:16} {:>7} | {:>9} {:>5} | {:>9} {:>5} | {:>9} {:>5} {:14} | {:>6} {:>7} RT",
        "konusma", "ham", "brotli", "s", "bz2", "s", "BIZ", "s", "yontem", "vs-br", "vs-bz2"
    );
    println!("{}", "-".repeat(116));
    for p in paths {
        let data = std::fs::read(p).expect("dosya okunamadi");
        let path = std::path::Path::new(p);
        let dirname = path
            .parent()
            .and_then(|d| d.file_name())
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_default();
        let name: String = if dirname.starts_with("c--") {
            dirname.replace("c--Users-ubade-", "").chars().take(16).collect()
        } else {
            path.file_stem().unwrap().to_string_lossy().chars().take(16).collect()
        };

        let t = Instant::now();
        let bsz = bk_c(BK_BR, &data).len();
        let bt = t.elapsed().as_secs_f64();
        let t = Instant::now();
        let zsz = bk_c(BK_BZ2, &data).len();
        let zt = t.elapsed().as_secs_f64();
        let t = Instant::now();
        let out = compress_file(&data);
        let ut = t.elapsed().as_secs_f64();
        let rt = decompress_file(&out).map(|d| d == data).unwrap_or(false);
        let usz = out.len();
        let vb = (bsz as f64 - usz as f64) / bsz as f64 * 100.0;
        let vz = (zsz as f64 - usz as f64) / zsz as f64 * 100.0;
        println!(
            "{:16} {:>7} | {:>9} {:>5.1} | {:>9} {:>5.1} | {:>9} {:>5.1} {:14} | {:>+5.1}% {:>+6.1}% {}",
            name,
            kb(data.len()),
            bsz,
            bt,
            zsz,
            zt,
            usz,
            ut,
            method_of(&out),
            vb,
            vz,
            if rt { "OK" } else { "X" }
        );
    }
    println!("{}", "-".repeat(116));
    println!("vs-br/vs-bz2: pozitif=BIZ daha kucuk. (brotli baz cizgisi: ayni binary icindeki brotli-11)");
}

// ---------- Faz 4 sertlestirme: bozuk girdi robustlugu ----------
// Bagimliliksiz fuzz: decode YOLU hicbir baytta panic ETMEMELI. Windows'ta
// `cargo test` ile kosar (cargo-fuzz nightly/libFuzzer gerektirir; o ayri).
#[cfg(test)]
mod fuzz {
    use super::*;

    // kucuk deterministik PRNG (xorshift64) — harici crate yok
    struct R(u64);
    impl R {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
        fn byte(&mut self) -> u8 {
            (self.next() & 0xff) as u8
        }
    }

    fn sample_blob() -> Vec<u8> {
        let jsonl = b"{\"id\":1,\"msg\":\"hello world\",\"ok\":true}\n\
                      {\"id\":2,\"msg\":\"foo bar baz\",\"ok\":false}\n\
                      {\"id\":3,\"msg\":\"hello world\",\"ok\":true}\n";
        compress_file(jsonl)
    }

    #[test]
    fn decode_never_panics_on_garbage() {
        let mut r = R(0x1234_5678_9abc_def0);
        // Smoke-fuzz: `cargo test` makul kalsin. Kaynak sinirlari sayesinde
        // bozuk girdiler artik hizli reddedilir (eskiden bazilari saniyelerce
        // surerdi). Agir surekli fuzzing ayri cargo-fuzz hedefindedir.
        // 1) tamamen rastgele baytlar (cogu BadMagic'e duser ama bazilari deeper)
        for _ in 0..150_000 {
            let n = (r.next() % 96) as usize;
            let data: Vec<u8> = (0..n).map(|_| r.byte()).collect();
            // decompress_file zaten ic backstop ile Err dondurur; disardan da
            // sararak paniklemedigini KESIN dogrula.
            let res = std::panic::catch_unwind(|| {
                let _ = decompress_file(&data);
            });
            assert!(res.is_ok(), "decode panic'ledi (rastgele {} bayt)", n);
        }
        // 2) gecerli ciktiyi boz: truncate + bit-flip (MAGIC sik korunur -> derin yol)
        let base = sample_blob();
        for _ in 0..80_000 {
            let mut data = base.clone();
            let cut = (r.next() as usize) % (data.len() + 1);
            data.truncate(cut);
            if !data.is_empty() {
                let flips = r.next() % 8;
                for _ in 0..flips {
                    let i = (r.next() as usize) % data.len();
                    data[i] ^= 1u8 << (r.next() % 8);
                }
            }
            let res = std::panic::catch_unwind(|| {
                let _ = decompress_file(&data);
            });
            assert!(res.is_ok(), "decode panic'ledi (bozulmus gecerli blob)");
        }
    }

    #[test]
    fn shallow_errors_are_clean() {
        assert!(matches!(decompress_file(&[]), Err(DecodeError::Truncated)));
        assert!(matches!(decompress_file(b"nope"), Err(DecodeError::Truncated)));
        assert!(matches!(decompress_file(b"XXXX\x00\xff"), Err(DecodeError::BadMagic)));
        // gecerli MAGIC + bilinmeyen yontem bayti
        assert!(matches!(
            decompress_file(b"VSK2\x00\x42"),
            Err(DecodeError::BadMethod(0x42))
        ));
    }

    #[test]
    fn roundtrip_still_exact() {
        let jsonl = b"{\"x\":10,\"s\":\"abc\"}\n{\"x\":11,\"s\":\"abcd\"}\n{\"x\":12,\"s\":\"abc\"}\n";
        let c = compress_file(jsonl);
        assert_eq!(decompress_file(&c).unwrap(), jsonl);
    }
}
