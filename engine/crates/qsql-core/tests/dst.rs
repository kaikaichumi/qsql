//! The deterministic power-loss simulation (`qsql_core::dst`) as a test: 60 rounds of 6
//! crashes, half of them under a memory budget.

#[test]
fn power_loss_at_random_points_keeps_every_acknowledged_commit() {
    let r = qsql_core::dst::simulate(0x5EED, 60, 6);
    assert!(r.violations.is_empty(), "{:#?}", r.violations);
    assert_eq!(r.crash_points, 360);
    assert!(r.acked_only > 0 && r.in_flight_kept > 0, "{r:?}");
    assert!(r.writes_dropped > 0 && r.writes_torn > 0, "the device never lost or tore a write: {r:?}");
    // files were compacted along the way, and the power went in the middle of that too
    assert!(r.vacuums > 20 && r.vacuumed_bytes > 0 && r.vacuum_crashes > 10, "{r:?}");
    // half of the rounds began as files of before 0.14.0 do: compactions wrote what such a
    // file holds in the layouts of now, and the power went in the middle of that as well
    assert!(r.brought_up > 5 && r.brought_up_crashes > 2, "{r:?}");
    // and files were compacted as they were opened after a power loss, before anything else
    assert!(r.vacuums_on_open >= 100, "{r:?}");
    // more than a megabyte was committed in a row now and then, so that the log went on in
    // one segment after another, and a compaction after that left the file with what it
    // holds: more than `LEFT_FREE` free pages after one in a hundred at most (blobs of
    // several pages that find no room in a row; while a compaction moved the log into
    // another segment of a megabyte it was one in twelve, with up to 147 pages left)
    assert!(r.log_bursts > 5 && r.vacuums_left_free * 100 <= r.vacuums, "{r:?}");
    // generations of a retrieval index were started, switched to and dropped along the way
    let moves: Vec<usize> = qsql_core::dst::GENERATION_MOVES.iter().map(|m| m.load(std::sync::atomic::Ordering::Relaxed)).collect();
    assert!(moves.iter().all(|&m| m > 0), "generation moves (started, switched, dropped): {moves:?}");
}

#[test]
fn clean_close_and_reopen_round_trip() {
    let v = qsql_core::dst::clean_reopen(77);
    assert!(v.is_empty(), "{v:#?}");
}
