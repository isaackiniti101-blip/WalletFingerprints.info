mod harness;

use harness::{Regtest, query};

#[test]
fn scanner_reads_a_stopped_node() {
    let mut node = Regtest::start();
    let conn = node.scan_all();
    assert_eq!(query(&conn, "SELECT count(*) FROM blocks"), 102);
}
