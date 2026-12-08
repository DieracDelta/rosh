//! The loop of mosh's one benchmark (`src/examples/benchmark.cc`), on
//! rosh's client: for every keystroke, predict its echo, lay the
//! predictions over the terminal's screen, and work out the least output
//! that turns what is displayed into that. mosh used it to compare
//! compiler flags; here it compares the two clients' work per keystroke.
//!
//! `cargo run --release --example predictbench [ITERATIONS [WIDTH HEIGHT]]`
use std::time::Instant;

use rosh::client::overlay::{NotificationEngine, PredictionEngine};
use rosh::terminal::{Complete, Display};

fn main() {
    let mut args = std::env::args().skip(1).map(|a| a.parse::<usize>());
    let mut arg = |default| args.next().and_then(Result::ok).unwrap_or(default);
    let (iterations, width, height) = (arg(100_000), arg(80), arg(24));

    let terminal = Complete::new(width, height);
    let display = Display::for_term(&std::env::var("TERM").unwrap_or_default());
    let mut predictions = PredictionEngine::default();
    let notifications = NotificationEngine::new(0);
    let mut shown = terminal.fb().clone();
    let mut bytes = 0;

    let start = Instant::now();
    for i in 0..iterations {
        // Type a character.
        #[allow(clippy::cast_possible_truncation)]
        predictions.new_user_byte((i as u8).wrapping_add(b'x'), &shown, i as u64);
        // The target: the terminal's screen under the overlays.
        let mut target = terminal.fb().clone();
        notifications.apply(&mut target, i as u64);
        predictions.cull(&target, i as u64);
        predictions.apply(&mut target);
        // The least that turns what is displayed into it.
        bytes += display.new_frame(false, &shown, &target).len();
        shown = target;
    }
    let took = start.elapsed();
    println!(
        "{iterations} keystrokes at {width}x{height}: {took:?} ({:.2} us each, {} bytes each)",
        took.as_secs_f64() * 1e6 / iterations as f64,
        bytes / iterations
    );
}
