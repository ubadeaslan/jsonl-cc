// vsk — yapi-farkinda sikistirici, acoder2 (PAQ-lite) Rust portu.
// Ikili aritmetik kodlayici + baglam-karisim tahminci. Tamamen integer/deterministik.
// Python prototipinin (acoder2.py) sadik, hizli portu. Kendi icinde roundtrip-dogrulamali.


pub mod jsonl;
pub mod split;

const CTX_BITS: u32 = 22;
const CTX_SIZE: usize = 1 << CTX_BITS;
const CTX_MASK: u64 = (CTX_SIZE as u64) - 1;
const ORDERS: [u32; 7] = [0, 1, 2, 3, 4, 5, 6];
const N_ORD: usize = 7;
// StateMap indeksleri: 0..6 order, 7 kelime(cur), 8 kelime(prev+cur), 9 sparse
const SM_WCUR: usize = 7;
const SM_WPREV: usize = 8;
const SM_SPARSE: usize = 9;
const N_SM: usize = 10;
// mixer girisleri: 0..6 order, 7 wcur, 8 wprev, 9 sparse, 10 match
const I_WCUR: usize = 7;
const I_WPREV: usize = 8;
const I_SPARSE: usize = 9;
const I_MATCH: usize = 10;
const N_INPUTS: usize = 11;

// Faz 4 sertlestirme: tek bir decode cagrisinin uretebilecegi azami cozulmus
// boyut. Bozuk bir uzunluk alani hatasiz dev alloc/dongu tetiklemesin. Uretim
// yolunda blok <= 16MB; 256MiB comfortable bir tavandir (gercek transkript/log
// MB mertebesindedir). Asilirsa bozuk-girdi sayilir.
const MAX_DECODE_OUT: usize = 1 << 28;

// ---------- squash / stretch ----------
struct Tables {
    squash: Vec<i32>, // d+2048 -> p [1,4094]
    stretch: Vec<i32>, // p[0..4095] -> d
}
impl Tables {
    fn new() -> Self {
        let mut squash = vec![0i32; 4096];
        for i in 0..4096 {
            let d = i as f64 - 2048.0;
            let p = (4096.0 / (1.0 + (-d / 256.0).exp())) as i32;
            squash[i] = p.clamp(1, 4094);
        }
        let mut stretch = vec![0i32; 4096];
        let mut j = 0usize;
        for p in 0..4096 {
            while j < 4095 && squash[j] < p as i32 {
                j += 1;
            }
            stretch[p] = j as i32 - 2048;
        }
        Tables { squash, stretch }
    }
    #[inline]
    fn squash(&self, d: i32) -> i32 {
        let d = d.clamp(-2048, 2047);
        self.squash[(d + 2048) as usize]
    }
    #[inline]
    fn stretch(&self, p: i32) -> i32 {
        self.stretch[(p & 4095) as usize]
    }
}

// ---------- StateMap (adaptif oran) ----------
struct StateMap {
    p: Vec<u32>,
    c: Vec<u8>,
}
impl StateMap {
    fn new() -> Self {
        StateMap { p: vec![1u32 << 31; CTX_SIZE], c: vec![0u8; CTX_SIZE] }
    }
    #[inline]
    fn pr(&self, cx: usize) -> i32 {
        (self.p[cx] >> 20) as i32
    }
    #[inline]
    fn upd(&mut self, cx: usize, bit: i32) {
        let n = self.c[cx] as i64;
        let rate = 2 + n;
        let target: i64 = if bit != 0 { 0xFFFF_FFFF } else { 0 };
        let cur = self.p[cx] as i64;
        self.p[cx] = (cur + (target - cur) / rate) as u32;
        if n < 127 {
            self.c[cx] += 1;
        }
    }
}

// ---------- APM / SSE ----------
struct Apm {
    t: Vec<u16>,
    idx: usize,
}
impl Apm {
    fn new(n: usize, tb: &Tables) -> Self {
        let mut t = vec![0u16; n * 33];
        for i in 0..n {
            for j in 0..33 {
                t[i * 33 + j] = (tb.squash((j as i32 - 16) * 128) * 16) as u16;
            }
        }
        Apm { t, idx: 0 }
    }
    #[inline]
    fn pp(&mut self, pr: i32, cx: usize, tb: &Tables) -> i32 {
        let s = tb.stretch(pr) + 2048; // 0..4095
        let w = s & 127;
        let j = (s >> 7) as usize; // 0..31
        self.idx = cx * 33 + j;
        let a = self.t[self.idx] as i32;
        let b = self.t[self.idx + 1] as i32;
        (a * (128 - w) + b * w) >> 11
    }
    #[inline]
    fn upd(&mut self, bit: i32) {
        let g: i32 = if bit != 0 { 65535 } else { 0 };
        let i = self.idx;
        let a = self.t[i] as i32;
        self.t[i] = (a + ((g - a) >> 6)) as u16;
        let b = self.t[i + 1] as i32;
        self.t[i + 1] = (b + ((g - b) >> 6)) as u16;
    }
}

// ---------- Mixer (ogrenen) ----------
struct Mixer {
    w: Vec<i32>,
    x: [i32; N_INPUTS],
    base: usize,
    pr: i32,
}
impl Mixer {
    fn new(nctx: usize) -> Self {
        Mixer { w: vec![0i32; N_INPUTS * nctx], x: [0; N_INPUTS], base: 0, pr: 2048 }
    }
    #[inline]
    fn add(&mut self, i: usize, st: i32) {
        self.x[i] = st;
    }
    #[inline]
    fn mix(&mut self, ctx: usize, tb: &Tables) -> i32 {
        self.base = ctx * N_INPUTS;
        let mut dot: i64 = 0;
        for i in 0..N_INPUTS {
            dot += (self.w[self.base + i] as i64) * (self.x[i] as i64);
        }
        let d = (dot >> 16) as i32;
        self.pr = tb.squash(d);
        self.pr
    }
    #[inline]
    fn update(&mut self, bit: i32) {
        let err = ((bit << 12) - self.pr) * 7;
        for i in 0..N_INPUTS {
            self.w[self.base + i] += (self.x[i] * err) >> 10;
        }
    }
}

// ---------- Predictor ----------
struct Predictor {
    tb: Tables,
    sm: Vec<StateMap>,
    hist: u64,
    c0: u32,
    word: u32,
    prev_word: u32,
    mixer: Mixer,
    apm1: Apm,
    apm2: Apm,
    buf: Vec<u8>,
    match_tbl: Vec<i32>,
    match_ptr: i64,
    match_len: i64,
    cx: [usize; N_SM],
    pr_final: i32,
}
impl Predictor {
    fn new() -> Self {
        let tb = Tables::new();
        let apm1 = Apm::new(256, &tb);
        let apm2 = Apm::new(0x4000, &tb);
        let mut sm = Vec::with_capacity(N_SM);
        for _ in 0..N_SM {
            sm.push(StateMap::new());
        }
        Predictor {
            tb,
            sm,
            hist: 0,
            c0: 1,
            word: 0,
            prev_word: 0,
            mixer: Mixer::new(256),
            apm1,
            apm2,
            buf: Vec::new(),
            match_tbl: vec![-1i32; 1 << 20],
            match_ptr: -1,
            match_len: 0,
            cx: [0; N_SM],
            pr_final: 2048,
        }
    }

    #[inline]
    fn ctx_hash(&self, order: u32, c0: u32) -> usize {
        let base = if order == 0 { 0u64 } else { self.hist & ((1u64 << (8 * order)) - 1) };
        let h = base.wrapping_mul(0x9E3779B1)
            ^ (order as u64).wrapping_mul(0x85EBCA77)
            ^ (c0 as u64).wrapping_mul(0x27D4EB2F);
        (h & CTX_MASK) as usize
    }

    #[inline]
    fn predict(&mut self) -> i32 {
        let c0 = self.c0;
        for k in 0..N_ORD {
            let cx = self.ctx_hash(ORDERS[k], c0);
            self.cx[k] = cx;
            let st = self.tb.stretch(self.sm[k].pr(cx));
            self.mixer.add(k, st);
        }
        // kelime modeli (mevcut kelime)
        let wcur = ((self.word as u64).wrapping_mul(0xC2B2AE3D)
            ^ (c0 as u64).wrapping_mul(0x165667B1))
            & CTX_MASK;
        self.cx[SM_WCUR] = wcur as usize;
        self.mixer.add(I_WCUR, self.tb.stretch(self.sm[SM_WCUR].pr(wcur as usize)));
        // kelime modeli (onceki kelime + mevcut kelime = kelime-bigrami)
        let wprev = ((self.prev_word as u64).wrapping_mul(0x9E3779B1)
            ^ (self.word as u64).wrapping_mul(0x2545F491)
            ^ (c0 as u64).wrapping_mul(0x165667B1))
            & CTX_MASK;
        self.cx[SM_WPREV] = wprev as usize;
        self.mixer.add(I_WPREV, self.tb.stretch(self.sm[SM_WPREV].pr(wprev as usize)));
        // sparse baglam: byte t-1 ve t-3 (t-2 atlanir)
        let sval = (self.hist & 0xFF) | (((self.hist >> 16) & 0xFF) << 8);
        let scx = (sval.wrapping_mul(0x27D4EB2F) ^ (c0 as u64).wrapping_mul(0x85EBCA77)) & CTX_MASK;
        self.cx[SM_SPARSE] = scx as usize;
        self.mixer.add(I_SPARSE, self.tb.stretch(self.sm[SM_SPARSE].pr(scx as usize)));

        if self.match_len > 0 && (self.match_ptr as usize) < self.buf.len() {
            let pb = self.buf[self.match_ptr as usize];
            let nbits = (32 - self.c0.leading_zeros() - 1) as i32; // c0.bit_length()-1
            let predicted = ((pb >> (7 - nbits)) & 1) as i32;
            let conf = (self.match_len.min(32) * 64) as i32;
            self.mixer.add(I_MATCH, if predicted != 0 { conf } else { -conf });
        } else {
            self.mixer.add(I_MATCH, 0);
        }

        let p = self.mixer.mix((c0 & 0xFF) as usize, &self.tb);
        let p1 = self.apm1.pp(p, (self.hist & 0xFF) as usize, &self.tb);
        let p2 = self.apm2.pp(p, (self.hist & 0x3FFF) as usize, &self.tb);
        let mut pf = (p + p1 + 2 * p2) >> 2;
        if pf < 1 {
            pf = 1;
        } else if pf > 4094 {
            pf = 4094;
        }
        self.pr_final = pf;
        pf
    }

    #[inline]
    fn update(&mut self, bit: i32) {
        for k in 0..N_SM {
            self.sm[k].upd(self.cx[k], bit);
        }
        self.mixer.pr = self.pr_final;
        self.mixer.update(bit);
        self.apm1.upd(bit);
        self.apm2.upd(bit);

        self.c0 = (self.c0 << 1) | (bit as u32);
        if self.c0 >= 256 {
            let b = (self.c0 & 0xFF) as u8;
            self.buf.push(b);
            self.hist = ((self.hist << 8) | b as u64) & 0xFFFF_FFFF_FFFF;
            // kelime: harfse kucuk-harfe katlayip rolling hash'e ekle; degilse kelime bitti
            if (97..=122).contains(&b) || (65..=90).contains(&b) {
                let lower = (b | 0x20) as u32; // buyuk->kucuk
                self.word = self.word.wrapping_mul(0x6F).wrapping_add(lower);
            } else {
                if self.word != 0 {
                    self.prev_word = self.word;
                }
                self.word = 0;
            }
            let pos = self.buf.len();
            if self.match_ptr != -1
                && (self.match_ptr as usize) < pos - 1
                && self.buf[self.match_ptr as usize] == b
            {
                self.match_ptr += 1;
                self.match_len += 1;
            } else {
                self.match_len = 0;
                self.match_ptr = -1;
            }
            if pos >= 6 {
                let mut h: u64 = 0;
                for &x in &self.buf[pos - 6..pos] {
                    h = (h.wrapping_mul(0x9E3779B1).wrapping_add(x as u64)) & 0xFFFFF;
                }
                if self.match_len == 0 {
                    let p = self.match_tbl[h as usize];
                    if p != -1 {
                        self.match_ptr = p as i64;
                        self.match_len = 1;
                    }
                }
                self.match_tbl[h as usize] = pos as i32;
            }
            self.c0 = 1;
        }
    }
}

// ---------- YALIN post-BWT modeli (MTF cikti icin) ----------
// MTF cikti: kucuk tamsayilar, bol sifir, kosu yapisi. Genel CM fazla;
// burada sadece order-0 + order-1 + sifir-kosu-uzunlugu baglami.
const LEAN_N: usize = 4;
struct LeanPredictor {
    tb: Tables,
    m0: StateMap, // baglam: c0
    m1: StateMap, // baglam: onceki byte + c0
    m2: StateMap, // baglam: onceki 2 byte + c0 (order-2)
    mr: StateMap, // baglam: sifir-kosu kovasi + c0
    w: Vec<i32>,  // LEAN_N girisli mixer, c0 baglamli
    x: [i32; LEAN_N],
    base: usize,
    apm: Apm,
    apm2: Apm,
    prev: u32,
    prev2: u32,
    c0: u32,
    zrun: u32,
    cx: [usize; LEAN_N],
    mix_pr: i32,
    pr_final: i32,
}
impl LeanPredictor {
    fn new() -> Self {
        let tb = Tables::new();
        let apm = Apm::new(256, &tb);
        let apm2 = Apm::new(1024, &tb);
        LeanPredictor {
            tb,
            m0: StateMap::new(),
            m1: StateMap::new(),
            m2: StateMap::new(),
            mr: StateMap::new(),
            w: vec![0i32; LEAN_N * 256],
            x: [0; LEAN_N],
            base: 0,
            apm,
            apm2,
            prev: 0,
            prev2: 0,
            c0: 1,
            zrun: 0,
            cx: [0; LEAN_N],
            mix_pr: 2048,
            pr_final: 2048,
        }
    }
    #[inline]
    fn predict(&mut self) -> i32 {
        let c0 = self.c0;
        let cx0 = c0 as usize;
        let cx1 = ((self.prev << 8) | c0) as usize;
        let cx2 = ((((self.prev2 << 8) | self.prev).wrapping_mul(0x9E3779B1) ^ c0.wrapping_mul(0x85EBCA77))
            & (CTX_MASK as u32)) as usize;
        let zb = self.zrun.min(31);
        let cxr = ((zb << 8) | c0) as usize;
        self.cx = [cx0, cx1, cx2, cxr];
        self.x[0] = self.tb.stretch(self.m0.pr(cx0));
        self.x[1] = self.tb.stretch(self.m1.pr(cx1));
        self.x[2] = self.tb.stretch(self.m2.pr(cx2));
        self.x[3] = self.tb.stretch(self.mr.pr(cxr));
        self.base = (c0 & 0xFF) as usize * LEAN_N;
        let mut dot: i64 = 0;
        for i in 0..LEAN_N {
            dot += (self.w[self.base + i] as i64) * (self.x[i] as i64);
        }
        self.mix_pr = self.tb.squash((dot >> 16) as i32);
        let p1 = self.apm.pp(self.mix_pr, self.prev as usize, &self.tb);
        let p2 = self.apm2.pp(self.mix_pr, ((zb << 5) | (self.prev & 31)) as usize, &self.tb);
        let pf = ((p1 + 3 * p2) >> 2).clamp(1, 4094);
        self.pr_final = pf;
        pf
    }
    #[inline]
    fn update(&mut self, bit: i32) {
        self.m0.upd(self.cx[0], bit);
        self.m1.upd(self.cx[1], bit);
        self.m2.upd(self.cx[2], bit);
        self.mr.upd(self.cx[3], bit);
        let err = ((bit << 12) - self.mix_pr) * 7;
        for i in 0..LEAN_N {
            self.w[self.base + i] += (self.x[i] * err) >> 10;
        }
        self.apm.upd(bit);
        self.apm2.upd(bit);
        self.c0 = (self.c0 << 1) | (bit as u32);
        if self.c0 >= 256 {
            let b = self.c0 & 0xFF;
            if b == 0 {
                self.zrun += 1;
            } else {
                self.zrun = 0;
            }
            self.prev2 = self.prev;
            self.prev = b;
            self.c0 = 1;
        }
    }
}

pub fn lean_compress(data: &[u8]) -> Vec<u8> {
    let mut pr = LeanPredictor::new();
    let mut enc = Encoder::new();
    let mut out = (data.len() as u32).to_be_bytes().to_vec();
    for &byte in data {
        for s in (0..8).rev() {
            let bit = ((byte >> s) & 1) as i32;
            enc.encode(bit, pr.predict());
            pr.update(bit);
        }
    }
    out.extend_from_slice(&enc.flush());
    out
}

pub fn lean_decompress(blob: &[u8]) -> Vec<u8> {
    let n = u32::from_be_bytes([blob[0], blob[1], blob[2], blob[3]]) as usize;
    assert!(n <= MAX_DECODE_OUT, "kaynak siniri: cozulmus boyut absurd (bozuk uzunluk alani)");
    let mut pr = LeanPredictor::new();
    let mut dec = Decoder::new(&blob[4..]);
    let mut out = Vec::with_capacity(n.min(1 << 20));
    for _ in 0..n {
        let mut byte: u32 = 0;
        for _ in 0..8 {
            let p = pr.predict();
            let bit = dec.decode(p);
            pr.update(bit);
            byte = (byte << 1) | bit as u32;
        }
        out.push(byte as u8);
    }
    out
}

// ---------- MTF'SIZ ham-BWT modeli (Exp1: order-0/1 + hizli decay) ----------
#[inline]
pub fn freq_prob(n0: u32, n1: u32) -> i32 {
    let p = (((n1 as u64 + 1) << 12) / (n0 as u64 + n1 as u64 + 2)) as i32;
    p.clamp(1, 4094)
}

struct BwtPredictor {
    tb: Tables,
    // order-0: c0 (1..255) indeksli sayaclar
    o0n0: Vec<u32>,
    o0n1: Vec<u32>,
    // order-1: (prev*256 + c0)
    o1n0: Vec<u32>,
    o1n1: Vec<u32>,
    w: Vec<i32>, // 2 girisli mixer, c0 baglamli
    x: [i32; 2],
    base: usize,
    prev: usize,
    c0: u32,
    t: u32, // decay esigi
    cx0: usize,
    cx1: usize,
    pr: i32,
}
impl BwtPredictor {
    fn new(t: u32) -> Self {
        BwtPredictor {
            tb: Tables::new(),
            o0n0: vec![0; 256],
            o0n1: vec![0; 256],
            o1n0: vec![0; 256 * 256],
            o1n1: vec![0; 256 * 256],
            w: vec![0i32; 2 * 256],
            x: [0; 2],
            base: 0,
            prev: 0,
            c0: 1,
            t,
            cx0: 0,
            cx1: 0,
            pr: 2048,
        }
    }
    #[inline]
    fn predict(&mut self) -> i32 {
        let c0 = self.c0 as usize;
        self.cx0 = c0;
        self.cx1 = self.prev * 256 + c0;
        let p0 = freq_prob(self.o0n0[self.cx0], self.o0n1[self.cx0]);
        let p1 = freq_prob(self.o1n0[self.cx1], self.o1n1[self.cx1]);
        self.x[0] = self.tb.stretch(p0);
        self.x[1] = self.tb.stretch(p1);
        self.base = c0 * 2;
        let dot = (self.w[self.base] as i64) * (self.x[0] as i64)
            + (self.w[self.base + 1] as i64) * (self.x[1] as i64);
        self.pr = self.tb.squash((dot >> 16) as i32).clamp(1, 4094);
        self.pr
    }
    #[inline]
    fn update(&mut self, bit: i32) {
        if bit != 0 {
            self.o0n1[self.cx0] += 1;
            self.o1n1[self.cx1] += 1;
        } else {
            self.o0n0[self.cx0] += 1;
            self.o1n0[self.cx1] += 1;
        }
        let err = ((bit << 12) - self.pr) * 3;
        self.w[self.base] += (self.x[0] * err) >> 10;
        self.w[self.base + 1] += (self.x[1] * err) >> 10;

        self.c0 = (self.c0 << 1) | (bit as u32);
        if self.c0 >= 256 {
            // order-0 decay (root = c0==1)
            if self.o0n0[1] + self.o0n1[1] > self.t {
                for i in 0..256 {
                    self.o0n0[i] >>= 1;
                    self.o0n1[i] >>= 1;
                }
            }
            // order-1 decay (bu prev icin)
            let r = self.prev * 256 + 1;
            if self.o1n0[r] + self.o1n1[r] > self.t {
                let base = self.prev * 256;
                for i in 0..256 {
                    self.o1n0[base + i] >>= 1;
                    self.o1n1[base + i] >>= 1;
                }
            }
            self.prev = (self.c0 & 0xFF) as usize;
            self.c0 = 1;
        }
    }
}

pub fn bwt_compress(data: &[u8], t: u32) -> Vec<u8> {
    let mut pr = BwtPredictor::new(t);
    let mut enc = Encoder::new();
    let mut out = (data.len() as u32).to_be_bytes().to_vec();
    for &byte in data {
        for s in (0..8).rev() {
            let bit = ((byte >> s) & 1) as i32;
            enc.encode(bit, pr.predict());
            pr.update(bit);
        }
    }
    out.extend_from_slice(&enc.flush());
    out
}

pub fn bwt_decompress(blob: &[u8], t: u32) -> Vec<u8> {
    let n = u32::from_be_bytes([blob[0], blob[1], blob[2], blob[3]]) as usize;
    assert!(n <= MAX_DECODE_OUT, "kaynak siniri: cozulmus boyut absurd (bozuk uzunluk alani)");
    let mut pr = BwtPredictor::new(t);
    let mut dec = Decoder::new(&blob[4..]);
    let mut out = Vec::with_capacity(n.min(1 << 20));
    for _ in 0..n {
        let mut byte: u32 = 0;
        for _ in 0..8 {
            let p = pr.predict();
            let bit = dec.decode(p);
            pr.update(bit);
            byte = (byte << 1) | bit as u32;
        }
        out.push(byte as u8);
    }
    out
}

// ---------- Exp2: faktörize KOSU modeli + sembol modeli ----------
// Her sembolde once "kosu devam ediyor mu?" (s_i == s_{i-1}) ikili karari,
// baglam = bucket'lanmis kosu uzunlugu. Devamsa HIC sembol biti yok.
// Kirilirsa sembolu order-0/1 (decay'li) ile kodla; order-1[prev] dogal olarak
// prev'i downweight ogrenir (soft exclude).
pub fn bwt2_compress(data: &[u8], t: u32) -> Vec<u8> {
    let mut sym = BwtPredictor::new(t);
    let mut rn0 = [0u32; 64];
    let mut rn1 = [0u32; 64];
    let mut run_len: u32 = 0;
    let mut started = false;
    let mut enc = Encoder::new();
    let mut out = (data.len() as u32).to_be_bytes().to_vec();
    for &s in data {
        let bucket = run_len.min(63) as usize;
        let p_run = freq_prob(rn0[bucket], rn1[bucket]);
        let rc = if started && (s as usize == sym.prev) { 1 } else { 0 };
        enc.encode(rc, p_run);
        if rc != 0 { rn1[bucket] += 1 } else { rn0[bucket] += 1 }
        if rn0[bucket] + rn1[bucket] > 4096 { rn0[bucket] >>= 1; rn1[bucket] >>= 1 }
        if rc != 0 {
            run_len += 1;
        } else {
            for shift in (0..8).rev() {
                let bit = ((s >> shift) & 1) as i32;
                let p = sym.predict();
                enc.encode(bit, p);
                sym.update(bit);
            }
            run_len = 1;
            started = true;
        }
    }
    out.extend_from_slice(&enc.flush());
    out
}

pub fn bwt2_decompress(blob: &[u8], t: u32) -> Vec<u8> {
    let n = u32::from_be_bytes([blob[0], blob[1], blob[2], blob[3]]) as usize;
    assert!(n <= MAX_DECODE_OUT, "kaynak siniri: cozulmus boyut absurd (bozuk uzunluk alani)");
    let mut sym = BwtPredictor::new(t);
    let mut rn0 = [0u32; 64];
    let mut rn1 = [0u32; 64];
    let mut run_len: u32 = 0;
    let mut dec = Decoder::new(&blob[4..]);
    let mut out = Vec::with_capacity(n.min(1 << 20));
    while out.len() < n {
        let bucket = run_len.min(63) as usize;
        let p_run = freq_prob(rn0[bucket], rn1[bucket]);
        let rc = dec.decode(p_run);
        if rc != 0 { rn1[bucket] += 1 } else { rn0[bucket] += 1 }
        if rn0[bucket] + rn1[bucket] > 4096 { rn0[bucket] >>= 1; rn1[bucket] >>= 1 }
        if rc != 0 {
            out.push(sym.prev as u8);
            run_len += 1;
        } else {
            let mut byte: u32 = 0;
            for _ in 0..8 {
                let p = sym.predict();
                let bit = dec.decode(p);
                sym.update(bit);
                byte = (byte << 1) | bit as u32;
            }
            out.push(byte as u8);
            run_len = 1;
        }
    }
    out
}

// ---------- Exp3: kosu modeli + order-0/1/2 + APM (BSC-lite yonunde) ----------
// bwt2'nin kosu faktorizasyonu aynen; sembol modeli buyutuldu:
// order-2 (hash'li, u16 sayac, hizli yarilanma) + 3 girisli c0-baglamli mixer
// + prev-baglamli APM/SSE asamasi.
const B3_O2_BITS: u32 = 24;
const B3_O2_MASK: u64 = (1u64 << B3_O2_BITS) - 1;
const B3_O2_CAP: u16 = 1024; // kucuk tavan = tazelik (BWT yerel homojenligi)

struct Bwt3Predictor {
    tb: Tables,
    o0n0: Vec<u32>,
    o0n1: Vec<u32>,
    o1n0: Vec<u32>,
    o1n1: Vec<u32>,
    o2: Vec<u16>, // (n0,n1) ciftleri, hash'li
    o3: Vec<u16>, // order-3, hash'li
    w: Vec<i32>,  // 4 girdi x (c0 * 8 prev-bucket) baglam
    apm: Apm,     // prev anahtarli
    apm2: Apm,    // c0 anahtarli
    x: [i32; 4],
    base: usize,
    prev: usize,
    prev2: usize,
    prev3: usize,
    c0: u32,
    t: u32,
    cx0: usize,
    cx1: usize,
    cx2: usize,
    cx3: usize,
    pr_mix: i32,
    pr: i32,
}
impl Bwt3Predictor {
    fn new(t: u32) -> Self {
        let tb = Tables::new();
        let apm = Apm::new(256, &tb);
        let apm2 = Apm::new(256, &tb);
        Bwt3Predictor {
            tb,
            o0n0: vec![0; 256],
            o0n1: vec![0; 256],
            o1n0: vec![0; 256 * 256],
            o1n1: vec![0; 256 * 256],
            o2: vec![0u16; 2 << B3_O2_BITS],
            o3: vec![0u16; 2 << B3_O2_BITS],
            w: vec![0i32; 4 * 256 * 8],
            apm,
            apm2,
            x: [0; 4],
            base: 0,
            prev: 0,
            prev2: 0,
            prev3: 0,
            c0: 1,
            t,
            cx0: 0,
            cx1: 0,
            cx2: 0,
            cx3: 0,
            pr_mix: 2048,
            pr: 2048,
        }
    }
    #[inline]
    fn predict(&mut self) -> i32 {
        let c0 = self.c0 as usize;
        self.cx0 = c0;
        self.cx1 = self.prev * 256 + c0;
        let h = (self.prev2 as u64).wrapping_mul(0x9E3779B1)
            ^ (self.prev as u64).wrapping_mul(0x85EBCA77)
            ^ (c0 as u64).wrapping_mul(0x27D4EB2F);
        self.cx2 = (h & B3_O2_MASK) as usize;
        let h3 = h ^ (self.prev3 as u64).wrapping_mul(0xC2B2AE3D);
        self.cx3 = (h3 & B3_O2_MASK) as usize;
        let p0 = freq_prob(self.o0n0[self.cx0], self.o0n1[self.cx0]);
        let p1 = freq_prob(self.o1n0[self.cx1], self.o1n1[self.cx1]);
        let p2 = freq_prob(
            self.o2[2 * self.cx2] as u32,
            self.o2[2 * self.cx2 + 1] as u32,
        );
        let p3 = freq_prob(
            self.o3[2 * self.cx3] as u32,
            self.o3[2 * self.cx3 + 1] as u32,
        );
        self.x[0] = self.tb.stretch(p0);
        self.x[1] = self.tb.stretch(p1);
        self.x[2] = self.tb.stretch(p2);
        self.x[3] = self.tb.stretch(p3);
        self.base = (c0 * 8 + (self.prev >> 5)) * 4;
        let dot = (self.w[self.base] as i64) * (self.x[0] as i64)
            + (self.w[self.base + 1] as i64) * (self.x[1] as i64)
            + (self.w[self.base + 2] as i64) * (self.x[2] as i64)
            + (self.w[self.base + 3] as i64) * (self.x[3] as i64);
        self.pr_mix = self.tb.squash((dot >> 16) as i32).clamp(1, 4094);
        let pa = self.apm.pp(self.pr_mix, self.prev, &self.tb).clamp(1, 4094);
        let pb = self.apm2.pp(self.pr_mix, c0 & 0xFF, &self.tb).clamp(1, 4094);
        self.pr = ((self.pr_mix + pa + 2 * pb) >> 2).clamp(1, 4094);
        self.pr
    }
    #[inline]
    fn update(&mut self, bit: i32) {
        if bit != 0 {
            self.o0n1[self.cx0] += 1;
            self.o1n1[self.cx1] += 1;
            self.o2[2 * self.cx2 + 1] += 1;
            self.o3[2 * self.cx3 + 1] += 1;
        } else {
            self.o0n0[self.cx0] += 1;
            self.o1n0[self.cx1] += 1;
            self.o2[2 * self.cx2] += 1;
            self.o3[2 * self.cx3] += 1;
        }
        if self.o2[2 * self.cx2] + self.o2[2 * self.cx2 + 1] > B3_O2_CAP {
            self.o2[2 * self.cx2] >>= 1;
            self.o2[2 * self.cx2 + 1] >>= 1;
        }
        if self.o3[2 * self.cx3] + self.o3[2 * self.cx3 + 1] > B3_O2_CAP {
            self.o3[2 * self.cx3] >>= 1;
            self.o3[2 * self.cx3 + 1] >>= 1;
        }
        self.apm.upd(bit);
        self.apm2.upd(bit);
        let err = ((bit << 12) - self.pr_mix) * 3;
        self.w[self.base] += (self.x[0] * err) >> 10;
        self.w[self.base + 1] += (self.x[1] * err) >> 10;
        self.w[self.base + 2] += (self.x[2] * err) >> 10;
        self.w[self.base + 3] += (self.x[3] * err) >> 10;

        self.c0 = (self.c0 << 1) | (bit as u32);
        if self.c0 >= 256 {
            if self.o0n0[1] + self.o0n1[1] > self.t {
                for i in 0..256 {
                    self.o0n0[i] >>= 1;
                    self.o0n1[i] >>= 1;
                }
            }
            let r = self.prev * 256 + 1;
            if self.o1n0[r] + self.o1n1[r] > self.t {
                let base = self.prev * 256;
                for i in 0..256 {
                    self.o1n0[base + i] >>= 1;
                    self.o1n1[base + i] >>= 1;
                }
            }
            self.prev3 = self.prev2;
            self.prev2 = self.prev;
            self.prev = (self.c0 & 0xFF) as usize;
            self.c0 = 1;
        }
    }
}

pub fn bwt3_compress(data: &[u8], t: u32) -> Vec<u8> {
    let mut sym = Bwt3Predictor::new(t);
    // kosu modeli baglami: (onceki sembol, bucket'lanmis kosu uzunlugu)
    let mut rn0 = vec![0u32; 256 * 64];
    let mut rn1 = vec![0u32; 256 * 64];
    let mut run_len: u32 = 0;
    let mut started = false;
    let mut enc = Encoder::new();
    let mut out = (data.len() as u32).to_be_bytes().to_vec();
    for &s in data {
        let bucket = sym.prev * 64 + run_len.min(63) as usize;
        let p_run = freq_prob(rn0[bucket], rn1[bucket]);
        let rc = if started && (s as usize == sym.prev) { 1 } else { 0 };
        enc.encode(rc, p_run);
        if rc != 0 {
            rn1[bucket] += 1
        } else {
            rn0[bucket] += 1
        }
        if rn0[bucket] + rn1[bucket] > 4096 {
            rn0[bucket] >>= 1;
            rn1[bucket] >>= 1
        }
        if rc != 0 {
            run_len += 1;
        } else {
            for shift in (0..8).rev() {
                let bit = ((s >> shift) & 1) as i32;
                let p = sym.predict();
                enc.encode(bit, p);
                sym.update(bit);
            }
            run_len = 1;
            started = true;
        }
    }
    out.extend_from_slice(&enc.flush());
    out
}

pub fn bwt3_decompress(blob: &[u8], t: u32) -> Vec<u8> {
    let n = u32::from_be_bytes([blob[0], blob[1], blob[2], blob[3]]) as usize;
    assert!(n <= MAX_DECODE_OUT, "kaynak siniri: cozulmus boyut absurd (bozuk uzunluk alani)");
    let mut sym = Bwt3Predictor::new(t);
    let mut rn0 = vec![0u32; 256 * 64];
    let mut rn1 = vec![0u32; 256 * 64];
    let mut run_len: u32 = 0;
    let mut dec = Decoder::new(&blob[4..]);
    let mut out = Vec::with_capacity(n.min(1 << 20));
    while out.len() < n {
        let bucket = sym.prev * 64 + run_len.min(63) as usize;
        let p_run = freq_prob(rn0[bucket], rn1[bucket]);
        let rc = dec.decode(p_run);
        if rc != 0 {
            rn1[bucket] += 1
        } else {
            rn0[bucket] += 1
        }
        if rn0[bucket] + rn1[bucket] > 4096 {
            rn0[bucket] >>= 1;
            rn1[bucket] >>= 1
        }
        if rc != 0 {
            out.push(sym.prev as u8);
            run_len += 1;
        } else {
            let mut byte: u32 = 0;
            for _ in 0..8 {
                let p = sym.predict();
                let bit = dec.decode(p);
                sym.update(bit);
                byte = (byte << 1) | bit as u32;
            }
            out.push(byte as u8);
            run_len = 1;
        }
    }
    out
}

// ---------- sozluk on-donusumu (XWRT-lite) ----------
// Sik ASCII kelimeleri [esc, id_hi, id_lo] koduyla degistir; BWT kelime kodlari
// uzerinde daha verimli kumelenir. esc = harf-olmayan en nadir bayt; kelimeler
// salt harf oldugu icin escape kelime icine sizamaz -> kosulsuz tersinir.
// Format: [esc][uv n][kelimeler: uv len + bytes][donusturulmus akis]
// Akista: esc + id(2B BE); id=0 -> literal esc bayti.
pub fn dict_transform(data: &[u8]) -> Vec<u8> {
    use std::collections::HashMap;
    let n = data.len();
    let is_l = |b: u8| b.is_ascii_alphabetic();
    // 1) kelime frekanslari
    let mut freq: HashMap<&[u8], u32> = HashMap::new();
    let mut i = 0;
    while i < n {
        if is_l(data[i]) {
            let st = i;
            while i < n && is_l(data[i]) {
                i += 1;
            }
            if i - st >= 4 && i - st <= 64 {
                *freq.entry(&data[st..i]).or_insert(0) += 1;
            }
        } else {
            i += 1;
        }
    }
    // 2) kazandiran kelimeleri sec (kaba skor: tekrar x tasarruf > sozluk maliyeti)
    let mut cand: Vec<(&[u8], u32)> = freq
        .into_iter()
        .filter(|(w, f)| (*f as usize) * (w.len() - 3) > w.len() + 6)
        .collect();
    cand.sort_by(|a, b| {
        let sa = a.1 as usize * (a.0.len() - 3);
        let sb = b.1 as usize * (b.0.len() - 3);
        sb.cmp(&sa).then(a.0.cmp(b.0))
    });
    cand.truncate(65535);
    let dict: HashMap<&[u8], u16> = cand
        .iter()
        .enumerate()
        .map(|(i, (w, _))| (*w, (i + 1) as u16))
        .collect();
    // 3) escape: harf-olmayan en nadir bayt
    let mut cnt = [0usize; 256];
    for &b in data {
        cnt[b as usize] += 1;
    }
    let esc = (0u16..256)
        .filter(|&b| !(b as u8).is_ascii_alphabetic())
        .min_by_key(|&b| cnt[b as usize])
        .unwrap() as u8;
    // 4) cikti
    let mut out = vec![esc];
    split::w_uv(&mut out, cand.len() as u64);
    for (w, _) in &cand {
        split::w_uv(&mut out, w.len() as u64);
        out.extend_from_slice(w);
    }
    let mut i = 0;
    while i < n {
        let b = data[i];
        if is_l(b) {
            let st = i;
            let mut j = i;
            while j < n && is_l(data[j]) {
                j += 1;
            }
            if let Some(&id) = dict.get(&data[st..j]) {
                out.push(esc);
                out.push((id >> 8) as u8);
                out.push((id & 0xFF) as u8);
            } else {
                out.extend_from_slice(&data[st..j]);
            }
            i = j;
        } else if b == esc {
            out.push(esc);
            out.push(0);
            out.push(0);
            i += 1;
        } else {
            out.push(b);
            i += 1;
        }
    }
    out
}

pub fn dict_inverse(t: &[u8]) -> Vec<u8> {
    let esc = t[0];
    let mut pos = 1usize;
    let nw = split::r_uv(t, &mut pos) as usize;
    let mut words: Vec<&[u8]> = Vec::with_capacity(nw);
    for _ in 0..nw {
        let l = split::r_uv(t, &mut pos) as usize;
        words.push(&t[pos..pos + l]);
        pos += l;
    }
    let mut out = Vec::with_capacity(t.len() * 2);
    while pos < t.len() {
        let b = t[pos];
        if b == esc {
            let id = ((t[pos + 1] as usize) << 8) | t[pos + 2] as usize;
            if id == 0 {
                out.push(esc);
            } else {
                out.extend_from_slice(words[id - 1]);
            }
            pos += 3;
        } else {
            out.push(b);
            pos += 1;
        }
    }
    out
}

// ---------- ikili aritmetik kodlayici ----------
struct Encoder {
    x1: u32,
    x2: u32,
    out: Vec<u8>,
}
impl Encoder {
    fn new() -> Self {
        Encoder { x1: 0, x2: 0xFFFF_FFFF, out: Vec::new() }
    }
    #[inline]
    fn encode(&mut self, bit: i32, p: i32) {
        let range = (self.x2 - self.x1) as u64;
        let xmid = self.x1 + ((range * p as u64) >> 12) as u32;
        if bit != 0 {
            self.x2 = xmid;
        } else {
            self.x1 = xmid + 1;
        }
        while (self.x1 ^ self.x2) & 0xFF00_0000 == 0 {
            self.out.push((self.x2 >> 24) as u8);
            self.x1 <<= 8;
            self.x2 = (self.x2 << 8) | 0xFF;
        }
    }
    fn flush(mut self) -> Vec<u8> {
        for _ in 0..4 {
            self.out.push((self.x1 >> 24) as u8);
            self.x1 <<= 8;
        }
        self.out
    }
}

struct Decoder<'a> {
    x1: u32,
    x2: u32,
    x: u32,
    data: &'a [u8],
    pos: usize,
}
impl<'a> Decoder<'a> {
    fn new(data: &'a [u8]) -> Self {
        let mut d = Decoder { x1: 0, x2: 0xFFFF_FFFF, x: 0, data, pos: 0 };
        for _ in 0..4 {
            d.x = (d.x << 8) | d.next() as u32;
        }
        d
    }
    #[inline]
    fn next(&mut self) -> u8 {
        let b = if self.pos < self.data.len() { self.data[self.pos] } else { 0 };
        self.pos += 1;
        b
    }
    #[inline]
    fn decode(&mut self, p: i32) -> i32 {
        let range = (self.x2 - self.x1) as u64;
        let xmid = self.x1 + ((range * p as u64) >> 12) as u32;
        let bit = if self.x <= xmid {
            self.x2 = xmid;
            1
        } else {
            self.x1 = xmid + 1;
            0
        };
        while (self.x1 ^ self.x2) & 0xFF00_0000 == 0 {
            self.x1 <<= 8;
            self.x2 = (self.x2 << 8) | 0xFF;
            self.x = (self.x << 8) | self.next() as u32;
        }
        bit
    }
}

// ---------- high level ----------
pub fn compress(data: &[u8]) -> Vec<u8> {
    let mut pr = Predictor::new();
    let mut enc = Encoder::new();
    let mut out = (data.len() as u32).to_be_bytes().to_vec();
    for &byte in data {
        for s in (0..8).rev() {
            let bit = ((byte >> s) & 1) as i32;
            let p = pr.predict();
            enc.encode(bit, p);
            pr.update(bit);
        }
    }
    out.extend_from_slice(&enc.flush());
    out
}

pub fn decompress(blob: &[u8]) -> Vec<u8> {
    let n = u32::from_be_bytes([blob[0], blob[1], blob[2], blob[3]]) as usize;
    assert!(n <= MAX_DECODE_OUT, "kaynak siniri: cozulmus boyut absurd (bozuk uzunluk alani)");
    let mut pr = Predictor::new();
    let mut dec = Decoder::new(&blob[4..]);
    let mut out = Vec::with_capacity(n.min(1 << 20));
    for _ in 0..n {
        let mut byte: u32 = 0;
        for _ in 0..8 {
            let p = pr.predict();
            let bit = dec.decode(p);
            pr.update(bit);
            byte = (byte << 1) | bit as u32;
        }
        out.push(byte as u8);
    }
    out
}

// ---------- BWT (Burrows-Wheeler) ----------
// text -> (bwt_bytes, primary). divsufsort tabanli; cikti, eski sentinel'li
// prefix-doubling implementasyonuyla bit-bit ayni: min sentinel sona eklenmis
// metnin SA'si = [n] ++ divsufsort_SA (sentinel her bayttan kucuk oldugundan
// 0..n-1 soneklerinin sirasi degismez).
pub fn bwt_encode(text: &[u8]) -> (Vec<u8>, u32) {
    let n = text.len();
    if n == 0 {
        return (Vec::new(), 0);
    }
    let (_, sa) = cdivsufsort::sort(text).into_parts();
    let mut bwt = Vec::with_capacity(n);
    let mut primary = 0u32;
    bwt.push(text[n - 1]); // rank 0 = sentinel soneki; onceki karakter son bayt
    for (i, &idx) in sa.iter().enumerate() {
        let idx = idx as usize;
        if idx == 0 {
            primary = (i + 1) as u32; // +1: sentinel soneki dizinin basinda
        } else {
            bwt.push(text[idx - 1]);
        }
    }
    (bwt, primary)
}

pub fn bwt_decode(bwt: &[u8], primary: u32) -> Vec<u8> {
    let n = bwt.len();
    let m = n + 1;
    let primary = primary as usize;
    assert!(primary <= n, "bozuk: BWT primary araligi disinda");
    // full L (sentinel 0 primary'ye yerlestirilir)
    let mut l = Vec::with_capacity(m);
    for i in 0..m {
        if i == primary {
            l.push(0i32);
        } else {
            let bi = if i < primary { i } else { i - 1 };
            l.push(bwt[bi] as i32 + 1);
        }
    }
    // LF mapping
    let mut counts = [0i64; 257];
    for &c in &l {
        counts[c as usize] += 1;
    }
    let mut cc = [0i64; 257];
    let mut sum = 0i64;
    for c in 0..257 {
        cc[c] = sum;
        sum += counts[c];
    }
    let mut occ = [0i64; 257];
    let mut t = vec![0usize; m];
    for i in 0..m {
        let c = l[i] as usize;
        t[i] = (cc[c] + occ[c]) as usize;
        occ[c] += 1;
    }
    // s'yi sondan basa kur
    let mut row = primary;
    let mut out = vec![0i32; m];
    for k in 0..m {
        out[m - 1 - k] = l[row];
        row = t[row];
    }
    // out = text(1..256) + sentinel(0); sentinel'i at
    out[0..n].iter().map(|&v| (v - 1) as u8).collect()
}

// ---------- MTF (move-to-front) ----------
pub fn mtf_encode(data: &[u8]) -> Vec<u8> {
    let mut table: Vec<u8> = (0..=255).collect();
    let mut out = Vec::with_capacity(data.len());
    for &b in data {
        let idx = table.iter().position(|&x| x == b).unwrap();
        out.push(idx as u8);
        table.remove(idx);
        table.insert(0, b);
    }
    out
}

pub fn mtf_decode(data: &[u8]) -> Vec<u8> {
    let mut table: Vec<u8> = (0..=255).collect();
    let mut out = Vec::with_capacity(data.len());
    for &idx in data {
        let b = table[idx as usize];
        out.push(b);
        table.remove(idx as usize);
        table.insert(0, b);
    }
    out
}

// ---------- bloklu dosya BWT (buyuk dosyalar icin) ----------
// Varsayilan: 16MB blok (divsufsort sonrasi buyuk blok ucuz; genis BWT
// kumelenmesi capraz-blok tekrari yakalar — agent metninde -%10 olctuk).
const BWT_BLK: usize = 16 << 20;

pub fn bwt_blk() -> usize {
    std::env::var("VSK_BWT_BLK")
        .ok()
        .and_then(|s| s.parse::<usize>().ok())
        .map(|mb| mb << 20)
        .unwrap_or(BWT_BLK)
}

// bwt blob formati v1: [0x01][coder:u8][t:u16 BE][nb:u32 BE][bloklar...]
// Eski (basliksiz) format ilk byte'i her zaman 0x00'dir (nb < 2^24), ayirt edilir.
pub fn file_bwt_compress(data: &[u8]) -> Vec<u8> {
    use rayon::prelude::*;
    // env anahtarlari deney icindir; decode her zaman basliktan okur.
    let coder: u32 = std::env::var("VSK_BWT")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(3);
    let t: u32 = std::env::var("VSK_BWT_T")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(96);
    let chunks: Vec<&[u8]> = data.chunks(bwt_blk()).collect();
    let parts: Vec<(u32, Vec<u8>)> = chunks
        .par_iter()
        .map(|ch| {
            let (bwt, primary) = bwt_encode(ch);
            let c = match coder {
                3 => bwt3_compress(&bwt, t),
                2 => bwt2_compress(&bwt, t),
                _ => bwt_compress(&bwt, t),
            };
            (primary, c)
        })
        .collect();
    let mut out = vec![0x01u8, coder as u8];
    out.extend_from_slice(&(t as u16).to_be_bytes());
    out.extend_from_slice(&(parts.len() as u32).to_be_bytes());
    for (primary, c) in parts {
        out.extend_from_slice(&primary.to_be_bytes());
        out.extend_from_slice(&(c.len() as u32).to_be_bytes());
        out.extend_from_slice(&c);
    }
    out
}

pub fn file_bwt_decompress(blob: &[u8]) -> Vec<u8> {
    use rayon::prelude::*;
    let (coder, t, mut pos) = if blob.first() == Some(&0x01) {
        let coder = blob[1] as u32;
        let t = u16::from_be_bytes(blob[2..4].try_into().unwrap()) as u32;
        (coder, t, 4usize)
    } else {
        (1u32, 96u32, 0usize) // eski format: bwt1, T=96, baslik yok
    };
    let nb = u32::from_be_bytes(blob[pos..pos + 4].try_into().unwrap()) as usize;
    pos += 4;
    // kaynak siniri: her blok >= 8B baslik (primary+clen); nb makul olmali.
    assert!(nb <= blob.len().saturating_sub(pos) / 8 + 1, "bozuk: blok sayisi siniri");
    let mut blocks: Vec<(u32, &[u8])> = Vec::with_capacity(nb.min(1 << 16));
    for _ in 0..nb {
        let primary = u32::from_be_bytes(blob[pos..pos + 4].try_into().unwrap());
        pos += 4;
        let clen = u32::from_be_bytes(blob[pos..pos + 4].try_into().unwrap()) as usize;
        pos += 4;
        assert!(pos + clen <= blob.len(), "bozuk: blok uzunlugu siniri");
        blocks.push((primary, &blob[pos..pos + clen]));
        pos += clen;
    }
    let parts: Vec<Vec<u8>> = blocks
        .par_iter()
        .map(|(primary, c)| {
            let b = match coder {
                3 => bwt3_decompress(c, t),
                2 => bwt2_decompress(c, t),
                _ => bwt_decompress(c, t),
            };
            bwt_decode(&b, *primary)
        })
        .collect();
    parts.concat()
}
