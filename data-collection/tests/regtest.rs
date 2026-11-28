mod harness;

use harness::{Regtest, scanner};

#[test]
fn scanner_reads_a_stopped_node() {
    let mut node = Regtest::start();
    let db = node.db("scan.duckdb");
    let data_dir = node.stop();

    let out = scanner(&[
        "start",
        data_dir.to_str().unwrap(),
        db.to_str().unwrap(),
        "--depth",
        "1",
    ]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(db.exists());
}
