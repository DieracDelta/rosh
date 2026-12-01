//! Throughput of the terminal emulator and display diff.
//! `cargo run --release --example emubench`
use std::time::Instant;

use rosh::network::transport::SyncState;
use rosh::terminal::Complete;

fn main() {
    sizes();
    let mut data = Vec::new();
    let n: u32 = std::env::var("BENCH_LINES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(2_000_000);
    for i in 1..=n {
        data.extend_from_slice(format!("{i}\r\n").as_bytes());
    }
    let modes: Vec<usize> = match std::env::var("BENCH_SCROLLBACK") {
        Ok(v) => vec![v.parse().unwrap_or(0)],
        Err(_) => vec![0, 500],
    };
    for scrollback in modes {
        let mut t = Complete::new(160, 50);
        t.set_scrollback(scrollback);
        let start = Instant::now();
        for chunk in data.chunks(65536) {
            t.act_host(chunk);
        }
        let el = start.elapsed();
        println!(
            "emulate {} MB (scrollback {scrollback}): {:?} = {:.0} MB/s",
            data.len() >> 20,
            el,
            data.len() as f64 / el.as_secs_f64() / 1e6
        );
    }

    if std::env::var("BENCH_SCROLLBACK").is_ok() {
        return;
    }
    // Diff cost: a full-screen change per frame.
    let mut t = Complete::new(160, 50);
    let mut prev = t.clone();
    let start = Instant::now();
    let mut bytes = 0;
    for i in 0..2000 {
        t.act_host(format!("\x1b[H\x1b[3{}m{}", i % 8, "x".repeat(160 * 50)).as_bytes());
        bytes += t.diff_from(&prev).len();
        prev = t.clone();
    }
    println!(
        "2000 full-screen diffs: {:?} ({} KB)",
        start.elapsed(),
        bytes >> 10
    );
}

#[allow(dead_code)]
fn sizes() {
    println!(
        "Cell = {} bytes, Renditions = {}",
        std::mem::size_of::<rosh::terminal::cell::Cell>(),
        std::mem::size_of::<rosh::terminal::cell::Renditions>()
    );
}
