//! Randomized check of the central display invariant: for any two frames
//! A and B (B derived from A), feeding `new_frame(A -> B)` into an emulator
//! holding A yields B. mosh only checks this at runtime in verbose mode.

use rosh::terminal::Display;
use rosh::terminal::emulator::Parser;
use rosh::terminal::framebuffer::Framebuffer;

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
    fn pick<'a>(&mut self, xs: &[&'a str]) -> &'a str {
        xs[self.below(xs.len() as u64) as usize]
    }
}

fn random_chunk(rng: &mut Rng, w: usize, h: usize) -> String {
    let words = [
        "hello",
        "x",
        "  ",
        "中文",
        "e\u{301}",
        "\u{301}",
        "😀",
        "abc def",
        "\t",
        "\r\n",
        "\n",
        "\r",
        "\x08",
        "─│┌",
        "\u{a0}",
        "ﾊﾟ",
        // Grapheme clusters, whole and in pieces: flag letters, a skin
        // tone, joiners and VS16 that may land beside each other by cursor
        // motion.
        "\u{1F1FA}\u{1F1F8}",
        "\u{1F1FA}",
        "\u{1F1F8}",
        "\u{1F44D}\u{1F3FD}",
        "\u{1F3FD}",
        "\u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}",
        "\u{200D}",
        "\u{1F469}",
        "\u{2764}",
        "\u{FE0F}",
        "\u{2764}\u{FE0F}",
        "\u{915}\u{93E}",
        "\u{93E}",
    ];
    let seqs = [
        "\x1b[K",
        "\x1b[1K",
        "\x1b[2K",
        "\x1b[J",
        "\x1b[1J",
        "\x1b[2J",
        "\x1b[L",
        "\x1b[2M",
        "\x1b[3@",
        "\x1b[2P",
        "\x1b[4X",
        "\x1b[S",
        "\x1b[2T",
        "\x1b[0m",
        "\x1b[1;31m",
        "\x1b[44m",
        "\x1b[7m",
        "\x1b[38;5;123m",
        "\x1b[48;2;1;2;3m",
        "\x1b[4m",
        "\x1b[?25l",
        "\x1b[?25h",
        "\x1b[?7l",
        "\x1b[?7h",
        "\x1b[4h",
        "\x1b[4l",
        "\x1bM",
        "\x1bD",
        "\x1bE",
        "\x1b7",
        "\x1b8",
        "\x1b[?1049h",
        "\x1b[?1049l",
        "\x1b[?2004h",
        "\x1b[?1000h",
        "\x1b[?1006h",
        "\x1b[3 q",
        "\x1b]0;title\x07",
        "\x1b]8;;http://x\x1b\\link\x1b]8;;\x1b\\",
        "\x1b(0lqk\x1b(B",
        "\x1b[r",
        "\x07",
        "\x1b[5b",
    ];
    let mut s = String::new();
    for _ in 0..rng.below(12) + 1 {
        match rng.below(5) {
            0 | 1 => s.push_str(rng.pick(&words)),
            2 => s.push_str(rng.pick(&seqs)),
            3 => {
                let r = rng.below(h as u64 + 2) + 1;
                let c = rng.below(w as u64 + 2) + 1;
                s.push_str(&format!("\x1b[{r};{c}H"));
            }
            _ => {
                let t = rng.below(h as u64) + 1;
                let b = rng.below(h as u64) + 1;
                s.push_str(&format!("\x1b[{t};{b}r"));
                if rng.below(2) == 0 {
                    s.push_str(&format!("\x1b[{b};1H\n\n"));
                }
            }
        }
    }
    s
}

fn feed(fb: &mut Framebuffer, s: &[u8]) {
    let mut sink = Vec::new();
    Parser::default().feed(fb, &mut sink, s);
}

fn assert_same(got: &Framebuffer, want: &Framebuffer, ctx: &str) {
    assert_eq!(got.width(), want.width(), "{ctx}");
    assert_eq!(got.height(), want.height(), "{ctx}");
    for y in 0..want.height() {
        let wcells = &want.row(y).cells;
        let same = got
            .row(y)
            .cells
            .iter()
            .zip(wcells)
            .enumerate()
            .all(|(i, (a, b))| {
                if i > 0 && wcells[i - 1].wide {
                    return true; // placeholder behind a wide character
                }
                // An empty cell and a space look the same; a repaint may turn
                // one into the other.
                let spaceish = |c: &rosh::terminal::cell::Cell| c.is_empty() || c.text() == " ";
                a.renditions == b.renditions
                    && a.hyperlink() == b.hyperlink()
                    && a.wide == b.wide
                    && (a.text() == b.text() || (spaceish(a) && spaceish(b)))
            });
        if !same {
            let bad: Vec<_> = got
                .row(y)
                .cells
                .iter()
                .zip(&want.row(y).cells)
                .enumerate()
                .filter(|(_, (a, b))| a != b)
                .map(|(i, (a, b))| format!("col {i}: got {a:?} want {b:?}"))
                .collect();
            panic!(
                "row {y}: got {:?} want {:?}: {bad:#?} {ctx}",
                got.row(y).text(),
                want.row(y).text()
            );
        }
    }
    assert_eq!(
        got.ds.cursor_row(),
        want.ds.cursor_row(),
        "cursor row: {ctx}"
    );
    assert_eq!(
        got.ds.cursor_col(),
        want.ds.cursor_col(),
        "cursor col: {ctx}"
    );
    assert_eq!(got.ds, want.ds, "draw state: {ctx}");
}

#[test]
fn display_diff_roundtrip_fuzz() {
    let display = Display::for_wire();
    let local = Display::for_term("dumb");
    for seed in 1..1000u64 {
        let mut rng = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
        let w = rng.below(30) as usize + 2;
        let h = rng.below(10) as usize + 2;
        // The client's copy is maintained only from diffs, like in real use.
        let mut server = Framebuffer::new(w, h);
        let mut server_parser = Parser::default();
        let mut client = Framebuffer::new(w, h);
        let mut last_sent = server.clone();
        for step in 0..40 {
            let chunk = random_chunk(&mut rng, w, h);
            let mut sink = Vec::new();
            server_parser.feed(&mut server, &mut sink, chunk.as_bytes());
            if rng.below(8) == 0 {
                // Resize (reflows the primary screen); the client applies
                // the same resize before the update, as the protocol does.
                let (nw, nh) = (rng.below(30) as usize + 2, rng.below(10) as usize + 2);
                server.resize(nw, nh);
                let diff = display.new_frame(true, &last_sent, &server);
                client.resize(nw, nh);
                feed(&mut client, diff.as_bytes());
                assert_same(
                    &client,
                    &server,
                    &format!("resize seed {seed} step {step} to {nw}x{nh}"),
                );
                last_sent = server.clone();
                continue;
            }
            if rng.below(3) == 0 {
                continue; // skip intermediate states, as SSP does
            }
            let (w, h) = (server.width(), server.height());
            let _ = (w, h);
            for d in [display, local] {
                let diff = d.new_frame(true, &last_sent, &server);
                let mut replay = client.clone();
                feed(&mut replay, diff.as_bytes());
                assert_same(
                    &replay,
                    &server,
                    &format!(
                        "seed {seed} step {step} {w}x{h} chunk {chunk:?} diff {diff:?} server {:?} client {:?}",
                        server.text(),
                        client.text()
                    ),
                );
            }
            let diff = display.new_frame(true, &last_sent, &server);
            feed(&mut client, diff.as_bytes());
            last_sent = server.clone();

            // A full repaint from scratch must also reproduce the frame.
            let full = display.new_frame(false, &server, &server);
            let mut fresh = Framebuffer::new(server.width(), server.height());
            feed(&mut fresh, full.as_bytes());
            assert_same(
                &fresh,
                &server,
                &format!(
                    "full seed {seed} step {step} {w}x{h} full {full:?} wraps {:?}",
                    (0..h).map(|y| server.row(y).wrap).collect::<Vec<_>>()
                ),
            );
        }
    }
}
