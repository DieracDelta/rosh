//! Print the update between two screens: `diffdump BEFORE AFTER`.
use rosh::network::transport::SyncState;
use rosh::terminal::Complete;

fn main() {
    let a: Vec<String> = std::env::args().skip(1).collect();
    let mut t = Complete::new(160, 50);
    t.act_host(&std::fs::read(&a[0]).expect("read"));
    let before = t.clone();
    t.act_host(&std::fs::read(&a[1]).expect("read"));
    let d = t.diff_from(&before);
    println!("{:?}", String::from_utf8_lossy(&d));
}
