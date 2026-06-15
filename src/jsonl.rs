// jsonl.rs — JSONL satiri ayristirici + kanonik geri-serilestirici.
// Iki kanonik bicim taninir:
//   M_COMPACT: JSON.stringify stili ("," ":", tamsayi-degerli float noktasiz)
//   M_PY:      python json.dumps stili (", " ": ", float repr stili)
// Encode tarafi her satiri yeniden uretip orijinalle birebir karsilastirir;
// uymayan satir istisna olarak ham saklanir => dosya HER ZAMAN byte-exact doner.

#[derive(Clone, Debug)]
pub enum Val {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    Str(String),
    Arr(Vec<Val>),
    Obj(Vec<(String, Val)>),
}

pub const M_COMPACT: u8 = 0;
pub const M_PY: u8 = 1;

// ---------- ayristirici ----------
struct P<'a> {
    b: &'a [u8],
    i: usize,
}

impl<'a> P<'a> {
    fn ws(&mut self) {
        while self.i < self.b.len() && matches!(self.b[self.i], b' ' | b'\t' | b'\r' | b'\n') {
            self.i += 1;
        }
    }

    fn kw(&mut self, s: &[u8]) -> Option<()> {
        if self.b.len() - self.i >= s.len() && &self.b[self.i..self.i + s.len()] == s {
            self.i += s.len();
            Some(())
        } else {
            None
        }
    }

    fn hex4(&mut self) -> Option<u32> {
        if self.i + 4 > self.b.len() {
            return None;
        }
        let s = std::str::from_utf8(&self.b[self.i..self.i + 4]).ok()?;
        let v = u32::from_str_radix(s, 16).ok()?;
        self.i += 4;
        Some(v)
    }

    fn string(&mut self) -> Option<String> {
        if self.b.get(self.i) != Some(&b'"') {
            return None;
        }
        self.i += 1;
        let mut out: Vec<u8> = Vec::new();
        loop {
            let c = *self.b.get(self.i)?;
            self.i += 1;
            match c {
                b'"' => return String::from_utf8(out).ok(),
                b'\\' => {
                    let e = *self.b.get(self.i)?;
                    self.i += 1;
                    match e {
                        b'"' => out.push(b'"'),
                        b'\\' => out.push(b'\\'),
                        b'/' => out.push(b'/'),
                        b'b' => out.push(8),
                        b'f' => out.push(12),
                        b'n' => out.push(b'\n'),
                        b'r' => out.push(b'\r'),
                        b't' => out.push(b'\t'),
                        b'u' => {
                            let cp = self.hex4()?;
                            let ch = if (0xD800..0xDC00).contains(&cp) {
                                if self.b.get(self.i) != Some(&b'\\')
                                    || self.b.get(self.i + 1) != Some(&b'u')
                                {
                                    return None;
                                }
                                self.i += 2;
                                let lo = self.hex4()?;
                                if !(0xDC00..0xE000).contains(&lo) {
                                    return None;
                                }
                                char::from_u32(0x10000 + ((cp - 0xD800) << 10) + (lo - 0xDC00))?
                            } else {
                                char::from_u32(cp)?
                            };
                            let mut t = [0u8; 4];
                            out.extend_from_slice(ch.encode_utf8(&mut t).as_bytes());
                        }
                        _ => return None,
                    }
                }
                0x00..=0x1F => return None, // kacissiz kontrol karakteri gecersiz
                _ => out.push(c),
            }
        }
    }

    fn number(&mut self) -> Option<Val> {
        let st = self.i;
        if self.b.get(self.i) == Some(&b'-') {
            self.i += 1;
        }
        let mut is_f = false;
        while let Some(&c) = self.b.get(self.i) {
            match c {
                b'0'..=b'9' => self.i += 1,
                b'.' | b'e' | b'E' => {
                    is_f = true;
                    self.i += 1;
                }
                b'+' | b'-' => self.i += 1, // us isareti; gecerlilik parse'ta
                _ => break,
            }
        }
        if self.i == st {
            return None;
        }
        let s = std::str::from_utf8(&self.b[st..self.i]).ok()?;
        if is_f {
            let v: f64 = s.parse().ok()?;
            if !v.is_finite() {
                return None;
            }
            Some(Val::Float(v))
        } else {
            // i64'e sigmayan tamsayi -> istisna satiri (Python bigint olabilir)
            Some(Val::Int(s.parse().ok()?))
        }
    }

    fn value(&mut self) -> Option<Val> {
        self.ws();
        let c = *self.b.get(self.i)?;
        match c {
            b'{' => {
                self.i += 1;
                let mut f = Vec::new();
                self.ws();
                if self.b.get(self.i) == Some(&b'}') {
                    self.i += 1;
                    return Some(Val::Obj(f));
                }
                loop {
                    self.ws();
                    let k = self.string()?;
                    self.ws();
                    if self.b.get(self.i) != Some(&b':') {
                        return None;
                    }
                    self.i += 1;
                    let v = self.value()?;
                    f.push((k, v));
                    self.ws();
                    match *self.b.get(self.i)? {
                        b',' => self.i += 1,
                        b'}' => {
                            self.i += 1;
                            return Some(Val::Obj(f));
                        }
                        _ => return None,
                    }
                }
            }
            b'[' => {
                self.i += 1;
                let mut a = Vec::new();
                self.ws();
                if self.b.get(self.i) == Some(&b']') {
                    self.i += 1;
                    return Some(Val::Arr(a));
                }
                loop {
                    a.push(self.value()?);
                    self.ws();
                    match *self.b.get(self.i)? {
                        b',' => self.i += 1,
                        b']' => {
                            self.i += 1;
                            return Some(Val::Arr(a));
                        }
                        _ => return None,
                    }
                }
            }
            b'"' => Some(Val::Str(self.string()?)),
            b't' => {
                self.kw(b"true")?;
                Some(Val::Bool(true))
            }
            b'f' => {
                self.kw(b"false")?;
                Some(Val::Bool(false))
            }
            b'n' => {
                self.kw(b"null")?;
                Some(Val::Null)
            }
            _ => self.number(),
        }
    }
}

/// Tek JSONL satirini tepe-seviye nesne olarak ayristir.
/// Tekrarli tepe anahtar / nesne-olmayan tepe deger -> None (istisna satiri).
pub fn parse_obj_line(b: &[u8]) -> Option<Vec<(String, Val)>> {
    let mut p = P { b, i: 0 };
    let v = p.value()?;
    p.ws();
    if p.i != b.len() {
        return None;
    }
    match v {
        Val::Obj(fields) => {
            for i in 0..fields.len() {
                for j in i + 1..fields.len() {
                    if fields[i].0 == fields[j].0 {
                        return None;
                    }
                }
            }
            Some(fields)
        }
        _ => None,
    }
}

// ---------- serilestirici ----------
pub fn ser_str(s: &str, out: &mut Vec<u8>) {
    out.push(b'"');
    for ch in s.chars() {
        match ch {
            '"' => out.extend_from_slice(b"\\\""),
            '\\' => out.extend_from_slice(b"\\\\"),
            '\n' => out.extend_from_slice(b"\\n"),
            '\r' => out.extend_from_slice(b"\\r"),
            '\t' => out.extend_from_slice(b"\\t"),
            '\u{8}' => out.extend_from_slice(b"\\b"),
            '\u{c}' => out.extend_from_slice(b"\\f"),
            c if (c as u32) < 0x20 => {
                out.extend_from_slice(format!("\\u{:04x}", c as u32).as_bytes())
            }
            c => {
                let mut t = [0u8; 4];
                out.extend_from_slice(c.encode_utf8(&mut t).as_bytes());
            }
        }
    }
    out.push(b'"');
}

/// spaced: "," / ":" sonrasi bosluk (python stili). pyf: float'lar python repr stili.
pub fn ser_val(v: &Val, spaced: bool, pyf: bool, out: &mut Vec<u8>) {
    match v {
        Val::Null => out.extend_from_slice(b"null"),
        Val::Bool(true) => out.extend_from_slice(b"true"),
        Val::Bool(false) => out.extend_from_slice(b"false"),
        Val::Int(n) => out.extend_from_slice(n.to_string().as_bytes()),
        Val::Float(x) => out.extend_from_slice(fmt_f64(*x, pyf).as_bytes()),
        Val::Str(s) => ser_str(s, out),
        Val::Arr(a) => {
            out.push(b'[');
            for (i, e) in a.iter().enumerate() {
                if i > 0 {
                    out.push(b',');
                    if spaced {
                        out.push(b' ');
                    }
                }
                ser_val(e, spaced, pyf, out);
            }
            out.push(b']');
        }
        Val::Obj(f) => {
            out.push(b'{');
            for (i, (k, e)) in f.iter().enumerate() {
                if i > 0 {
                    out.push(b',');
                    if spaced {
                        out.push(b' ');
                    }
                }
                ser_str(k, out);
                out.push(b':');
                if spaced {
                    out.push(b' ');
                }
                ser_val(e, spaced, pyf, out);
            }
            out.push(b'}');
        }
    }
}

/// f64 -> metin. py=true: Python repr kurallari (us esikleri -4/16, "e+05" dolgulu,
/// tamsayi-degerde ".0"). py=false: JS Number#toString kurallari (esikler -7/21,
/// "e+21"/"e-7" dolgusuz, tamsayi-degerde nokta yok).
pub fn fmt_f64(v: f64, py: bool) -> String {
    if v == 0.0 {
        return if v.is_sign_negative() {
            if py { "-0.0" } else { "0" }
        } else if py {
            "0.0"
        } else {
            "0"
        }
        .to_string();
    }
    let neg = v < 0.0;
    let a = v.abs();
    let s = format!("{:e}", a); // en-kisa roundtrip: "d[.ddd]e[-]X"
    let (mant, exps) = s.split_once('e').unwrap();
    let exp: i32 = exps.parse().unwrap();
    let digits: String = mant.chars().filter(|c| *c != '.').collect();
    let nd = digits.len() as i32;
    let mut t = String::new();
    if neg {
        t.push('-');
    }
    let (lo, hi) = if py { (-4, 16) } else { (-6, 21) };
    if exp >= lo && exp < hi {
        if exp >= nd - 1 {
            t.push_str(&digits);
            for _ in 0..(exp - (nd - 1)) {
                t.push('0');
            }
            if py {
                t.push_str(".0");
            }
        } else if exp >= 0 {
            t.push_str(&digits[..(exp + 1) as usize]);
            t.push('.');
            t.push_str(&digits[(exp + 1) as usize..]);
        } else {
            t.push_str("0.");
            for _ in 0..(-exp - 1) {
                t.push('0');
            }
            t.push_str(&digits);
        }
    } else {
        t.push(digits.as_bytes()[0] as char);
        if digits.len() > 1 {
            t.push('.');
            t.push_str(&digits[1..]);
        }
        t.push('e');
        t.push(if exp < 0 { '-' } else { '+' });
        if py {
            t.push_str(&format!("{:02}", exp.abs()));
        } else {
            t.push_str(&exp.abs().to_string());
        }
    }
    t
}

/// Kompakt JSON metnini python ayraclarina cevir: string disindaki "," ve ":"
/// sonrasina bosluk ekle. (T_JSON hucreleri kompakt saklanir; python-modlu
/// satir geri uretilirken bu donusum uygulanir.)
pub fn respace(b: &[u8], out: &mut Vec<u8>) {
    let mut in_str = false;
    let mut esc = false;
    for &c in b {
        out.push(c);
        if in_str {
            if esc {
                esc = false;
            } else if c == b'\\' {
                esc = true;
            } else if c == b'"' {
                in_str = false;
            }
        } else if c == b'"' {
            in_str = true;
        } else if c == b',' || c == b':' {
            out.push(b' ');
        }
    }
}
