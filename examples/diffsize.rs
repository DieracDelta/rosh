//! Wire size of screen updates: `cargo run --release --example diffsize -- FILE...`
//! feeds each file into a 160x50 terminal in turn and reports the size of
//! each update (raw diff and as sent).
use rosh::network::fragment::Instruction;
use rosh::network::transport::SyncState;
use rosh::terminal::Complete;

fn main() {
    let mut t = Complete::new(160, 50);
    let (mut raw_total, mut wire_total) = (0, 0);
    for path in std::env::args().skip(1) {
        let bytes = std::fs::read(&path).expect("read");
        let before = t.clone();
        t.act_host(&bytes);
        let diff = t.diff_from(&before);
        let inst = Instruction {
            old_num: 1000,
            new_num: 1001,
            throwaway_num: 999,
            diff: diff.clone(),
        };
        let wire = inst.encode().len();
        raw_total += diff.len();
        wire_total += wire;
        println!(
            "{path}: input {} diff {} wire {}",
            bytes.len(),
            diff.len(),
            wire
        );
    }
    println!("total diff {raw_total} wire {wire_total}");
}
