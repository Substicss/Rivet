//! Standalone test server for benchmarks:
//!   rivet-testserver [--port 8787] [--size 2G] [--seed 1] [--no-ranges] [--throttle 50M]
//! Serves deterministic generated content (or a given file) at /file.bin.

use rivet_testserver::{Config, Content, Resource, TestServer};

fn parse_size(s: &str) -> u64 {
    let s = s.trim();
    let (num, mul) = match s.chars().last() {
        Some('K' | 'k') => (&s[..s.len() - 1], 1u64 << 10),
        Some('M' | 'm') => (&s[..s.len() - 1], 1 << 20),
        Some('G' | 'g') => (&s[..s.len() - 1], 1 << 30),
        _ => (s, 1),
    };
    (num.parse::<f64>().expect("size") * mul as f64) as u64
}

fn main() {
    let mut port = 8787u16;
    let mut size = 1u64 << 30;
    let mut seed = 1u64;
    let mut ranges = true;
    let mut throttle = None;
    let mut file: Option<String> = None;
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--port" => port = args.next().unwrap().parse().unwrap(),
            "--size" => size = parse_size(&args.next().unwrap()),
            "--seed" => seed = args.next().unwrap().parse().unwrap(),
            "--no-ranges" => ranges = false,
            "--file" => file = Some(args.next().unwrap()),
            "--throttle" => throttle = Some(parse_size(&args.next().unwrap())),
            _ => {
                eprintln!(
                    "usage: rivet-testserver [--port N] [--size 2G | --file PATH] [--seed N] [--no-ranges] [--throttle 50M]"
                );
                std::process::exit(2);
            }
        }
    }
    let content = match &file {
        Some(p) => Content::Bytes(std::sync::Arc::new(std::fs::read(p).expect("read --file"))),
        None => Content::Generated { len: size, seed },
    };
    let size = content.len();
    let mut res = Resource::new(content);
    res.ranges = ranges;
    let mut cfg = Config::default();
    cfg.resources.insert("/file.bin".into(), res);
    cfg.faults.throttle_bps = throttle;
    let s = TestServer::start_on(&format!("127.0.0.1:{port}"), cfg).expect("bind");
    println!("serving {size} bytes at {}", s.url("/file.bin"));
    s.wait();
}
