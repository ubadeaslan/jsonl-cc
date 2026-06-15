// vsk CLI — ince binary; tum codec mantigi kutuphanededir (src/lib.rs).
use std::env;
use std::fs;
use std::time::Instant;

use vsk::*;

#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

fn main() {
    let args: Vec<String> = env::args().collect();
    if args.len() < 3 {
        eprintln!("kullanim: vsk <cc|dc|bench|test|c|d|cbwt|dbwt> <dosya...> [cikti]");
        std::process::exit(1);
    }
    let mode = &args[1];
    if mode == "bench" {
        split::bench(&args[2..]);
        return;
    }
    let path = &args[2];
    let data = fs::read(path).expect("dosya okunamadi");

    match mode.as_str() {
        "test" => {
            let t0 = Instant::now();
            let c = compress(&data);
            let te = t0.elapsed();
            let t1 = Instant::now();
            let d = decompress(&c);
            let td = t1.elapsed();
            let ok = d == data;
            println!("dosya: {}  ham={} B", path, data.len());
            println!(
                "  vsk: {} B  {:.2}x  ({:.3} bit/byte)  roundtrip={}",
                c.len(),
                data.len() as f64 / c.len() as f64,
                c.len() as f64 * 8.0 / data.len() as f64,
                if ok { "OK" } else { "BOZUK!!!" }
            );
            println!(
                "  sure: encode {:.2}s  decode {:.2}s  ({:.1} MB/s enc)",
                te.as_secs_f64(),
                td.as_secs_f64(),
                data.len() as f64 / 1e6 / te.as_secs_f64()
            );
        }
        "bwtself" => {
            for sample in [
                &b"banana"[..],
                &b"the quick brown fox jumps"[..],
                &b"abracadabra abracadabra"[..],
                &b"aaaaaabbbbbbcccccc"[..],
            ] {
                let (bwt, p) = bwt_encode(sample);
                let back = bwt_decode(&bwt, p);
                println!(
                    "  BWT n={:3} primary={:3} roundtrip={}",
                    sample.len(),
                    p,
                    if back == sample { "OK" } else { "BOZUK!!!" }
                );
            }
        }
        "btest" => {
            // BWT roundtrip + BWT->CM vs ham->CM
            let t0 = Instant::now();
            let (bwt, primary) = bwt_encode(&data);
            let t_bwt = t0.elapsed();
            let bwt_ok = bwt_decode(&bwt, primary) == data;
            let raw_cm = compress(&data);
            let bwt_cm = compress(&bwt);
            let bwt_total = bwt_cm.len() + 4; // primary
            // tam pipeline roundtrip
            let dec_bwt = decompress(&bwt_cm);
            let full_ok = bwt_decode(&dec_bwt, primary) == data;
            println!("dosya: {}  ham={} B", path, data.len());
            println!("  BWT roundtrip={}  (suffix array {:.2}s)", if bwt_ok { "OK" } else { "BOZUK" }, t_bwt.as_secs_f64());
            println!("  ham -> CM        : {:>8} B  ({:.3} bpc)", raw_cm.len(), raw_cm.len() as f64 * 8.0 / data.len() as f64);
            println!("  BWT -> CM        : {:>8} B  ({:.3} bpc)  pipeline_rt={}", bwt_total, bwt_total as f64 * 8.0 / data.len() as f64, if full_ok { "OK" } else { "BOZUK" });
            // BWT + MTF -> CM
            let mtf = mtf_encode(&bwt);
            let mtf_cm = compress(&mtf);
            let mtf_total = mtf_cm.len() + 4;
            let dec_mtf = decompress(&mtf_cm);
            let mtf_ok = bwt_decode(&mtf_decode(&dec_mtf), primary) == data;
            println!("  BWT+MTF -> CM    : {:>8} B  ({:.3} bpc)  pipeline_rt={}", mtf_total, mtf_total as f64 * 8.0 / data.len() as f64, if mtf_ok { "OK" } else { "BOZUK" });
        }
        "bwtc" => {
            // BWT -> MTF -> YALIN CM (bz2'yi gecmeyi hedefler)
            let t0 = Instant::now();
            let (bwt, primary) = bwt_encode(&data);
            let mtf = mtf_encode(&bwt);
            let c = lean_compress(&mtf);
            let total = c.len() + 4;
            let dt = t0.elapsed();
            // roundtrip
            let back = bwt_decode(&mtf_decode(&lean_decompress(&c)), primary);
            let ok = back == data;
            println!("dosya: {}  ham={} B", path, data.len());
            println!(
                "  BWT+MTF -> YALIN CM : {:>8} B  ({:.3} bpc)  roundtrip={}  ({:.2}s)",
                total,
                total as f64 * 8.0 / data.len() as f64,
                if ok { "OK" } else { "BOZUK!!!" },
                dt.as_secs_f64()
            );
        }
        "bwtd" => {
            // Exp1: BWT (MTF YOK) -> order-0/1 + hizli decay. arg[3]=T
            let t: u32 = args.get(3).and_then(|s| s.parse().ok()).unwrap_or(384);
            let (bwt, primary) = bwt_encode(&data);
            let c = bwt_compress(&bwt, t);
            let total = c.len() + 4;
            let back = bwt_decode(&bwt_decompress(&c, t), primary);
            let ok = back == data;
            println!(
                "  T={:<5} BWT(MTFsiz)->CM : {:>8} B  ({:.4} bpc)  rt={}",
                t, total, total as f64 * 8.0 / data.len() as f64,
                if ok { "OK" } else { "BOZUK!!!" }
            );
        }
        "bwtr" => {
            // Exp2: BWT (MTFsiz) + kosu modeli + order-0/1 decay. arg[3]=T
            let t: u32 = args.get(3).and_then(|s| s.parse().ok()).unwrap_or(96);
            let (bwt, primary) = bwt_encode(&data);
            let c = bwt2_compress(&bwt, t);
            let total = c.len() + 4;
            let back = bwt_decode(&bwt2_decompress(&c, t), primary);
            let ok = back == data;
            println!(
                "  T={:<5} BWT+KOSU->CM : {:>8} B  ({:.4} bpc)  rt={}",
                t, total, total as f64 * 8.0 / data.len() as f64,
                if ok { "OK" } else { "BOZUK!!!" }
            );
        }
        "diag" => {
            split::diag(&data);
        }
        "dtest" => {
            // sozluk on-donusumu deneyi: tersinirlik + bwt kazanci
            let t0 = Instant::now();
            let tr = dict_transform(&data);
            assert!(dict_inverse(&tr) == data, "sozluk donusumu tersinmez!");
            let c = file_bwt_compress(&tr);
            println!(
                "ham={}  donusum={}  bwt(donusumlu)={} B  ({:.1}s)",
                data.len(),
                tr.len(),
                c.len(),
                t0.elapsed().as_secs_f64()
            );
        }
        "xdump" => {
            // teshis: struct/text akislarini ham olarak dok (args[3] = on-ek)
            let (s, x) = split::dump_streams(&data);
            fs::write(format!("{}.struct", args[3]), &s).expect("yazilamadi");
            fs::write(format!("{}.text", args[3]), &x).expect("yazilamadi");
            println!("struct={} B  text={} B", s.len(), x.len());
        }
        "cc" => {
            // ucta-uca codec: sutun-yonlendirme + tum backend adaylari, ic dogrulamali
            let out_path = args
                .get(3)
                .cloned()
                .unwrap_or_else(|| format!("{}.vsk", path));
            let t0 = Instant::now();
            let c = split::compress_file(&data);
            let dt = t0.elapsed();
            let t1 = Instant::now();
            let d = split::decompress_file(&c).expect("IC DOGRULAMA: decode hata verdi");
            let td = t1.elapsed();
            assert!(d == data, "IC DOGRULAMA BOZUK: roundtrip byte-exact degil!");
            fs::write(&out_path, &c).expect("yazilamadi");
            println!(
                "{} -> {}: {} -> {} B ({:.2}x)  yontem={}  enc {:.2}s  dec {:.2}s  dogrulama=OK",
                path,
                out_path,
                data.len(),
                c.len(),
                data.len() as f64 / c.len() as f64,
                split::method_of(&c),
                dt.as_secs_f64(),
                td.as_secs_f64()
            );
        }
        "dc" => {
            let out_path = args.get(3).cloned().unwrap_or_else(|| {
                path.strip_suffix(".vsk")
                    .map(|s| s.to_string())
                    .unwrap_or_else(|| format!("{}.out", path))
            });
            // Backstop ile yakalanan panikleri sustur: kullaniciya temiz mesaj ver.
            std::panic::set_hook(Box::new(|_| {}));
            match split::decompress_file(&data) {
                Ok(d) => {
                    let _ = std::panic::take_hook();
                    fs::write(&out_path, &d).expect("yazilamadi");
                    println!("{} -> {} ({} B)", path, out_path, d.len());
                }
                Err(e) => {
                    eprintln!("hata: {} cozulemedi -> {}", path, e);
                    std::process::exit(2);
                }
            }
        }
        "cbwt" => {
            // dosya: BWT+decay sikistir (bloklu)
            let c = file_bwt_compress(&data);
            fs::write(&args[3], &c).expect("yazilamadi");
        }
        "dbwt" => {
            let d = file_bwt_decompress(&data);
            fs::write(&args[3], &d).expect("yazilamadi");
        }
        "c" => {
            let c = compress(&data);
            fs::write(&args[3], &c).expect("yazilamadi");
            println!("{} -> {} ({} B)", path, args[3], c.len());
        }
        "d" => {
            let d = decompress(&data);
            fs::write(&args[3], &d).expect("yazilamadi");
            println!("{} -> {} ({} B)", path, args[3], d.len());
        }
        _ => eprintln!("bilinmeyen mod"),
    }
}
