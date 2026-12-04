//! Integration tests for intra-group WAL frame coalescing across `Log` and `GroupLog`
//! (`owner::write::Owner::take_batch` + `record_of` per-group row folding).
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::disallowed_macros,
    clippy::cognitive_complexity,
    clippy::cast_possible_truncation
)]

use hyper_block::buf::Alignment;
use hyper_block::sim::{Crash, Fault, SimFile};
use hyper_log::{Config, Entries, Entry, HardState, Log, LogError, Proposal, Start, Update, Waits};

const ID: u128 = 0x636f_616c_6573_6332;
const BLOCK: usize = 4096;

fn config(max_groups: usize, waits: Waits) -> Config {
    Config {
        segment_bytes: 16 * BLOCK as u64,
        max_segments: 8,
        max_groups,
        group_entries: 1 << 10,
        group_bytes: 1 << 20,
        group_cache: 1 << 16,
        queue_submissions: 64,
        waits,
    }
}

fn sim(seed: u64) -> SimFile {
    SimFile::new(
        Alignment::new(BLOCK).unwrap(),
        Alignment::new(512).unwrap(),
        seed,
    )
    .unwrap()
    .with_barriers(true)
    .unwrap()
}

fn entry(index: u64, term: u64, byte: u8) -> Update {
    Update {
        entries: Some(Entries {
            first: index,
            entries: vec![Entry {
                term,
                bytes: vec![byte; 128],
            }],
        }),
        ..Update::default()
    }
}

#[test]
fn log_and_group_handles_coalesce_updates_in_one_frame_and_keep_mirror_order() {
    let log = Log::create(sim(17), config(4, Waits::Told), ID).unwrap();

    // Two queued updates on `Log::submit` for group 1 coalesce into ONE frame & ONE flush.
    let before = log.stats(None).unwrap();
    let dev_before = log.with_file(|f| f.stats().unwrap()).unwrap();
    let p1 = log.submit(1, entry(1, 1, 11)).unwrap();
    let p2 = log
        .submit(
            1,
            Update {
                entries: Some(Entries {
                    first: 2,
                    entries: vec![Entry {
                        term: 2,
                        bytes: vec![22; 128],
                    }],
                }),
                hard_state: Some(HardState {
                    term: 2,
                    vote: 1,
                    commit: 2,
                    held: None,
                }),
                ..Update::default()
            },
        )
        .unwrap();
    log.cut().unwrap().wait().unwrap();
    p1.wait().unwrap();
    p2.wait().unwrap();

    let after = log.stats(None).unwrap();
    let dev_after = log.with_file(|f| f.stats().unwrap()).unwrap();
    assert_eq!(after.frames - before.frames, 1);
    assert_eq!(after.updates - before.updates, 2);
    assert_eq!(dev_after.syncs - dev_before.syncs, 1);

    // GroupLog handles retain FIFO Mirror answers across coalesced frame updates.
    let mut handle = log.group(2).unwrap();
    let f_before = log.stats(None).unwrap().frames;
    let d_before = log.with_file(|f| f.stats().unwrap()).unwrap().syncs;
    handle.submit(entry(1, 1, 31)).unwrap();
    handle
        .submit(Update {
            entries: Some(Entries {
                first: 2,
                entries: vec![Entry {
                    term: 1,
                    bytes: vec![32; 128],
                }],
            }),
            proposals: vec![Proposal {
                index: 3,
                term: 1,
                bytes: vec![0x77; 64],
            }],
            ..Update::default()
        })
        .unwrap();
    log.cut().unwrap().wait().unwrap();
    handle.wait().unwrap().unwrap();
    handle.wait().unwrap().unwrap();
    assert_eq!(log.stats(None).unwrap().frames - f_before, 1);
    assert_eq!(
        log.with_file(|f| f.stats().unwrap()).unwrap().syncs - d_before,
        1
    );
    let view = handle.view().unwrap().unwrap();
    assert_eq!(view.last, 2);
    assert_eq!(view.proposals.len(), 1);
    assert_eq!(handle.entries(1, 3, u64::MAX).unwrap().len(), 2);
    drop(handle);

    let file = log.close().unwrap();
    file.crash(Crash::LoseAll).unwrap();
    let (reopened, rec) = Log::open(file, config(4, Waits::Never), ID).unwrap();
    assert!(rec.damaged.is_empty());
    assert!(rec.restored.is_empty());
    assert_eq!(reopened.view(1).unwrap().unwrap().last, 2);
    assert_eq!(reopened.view(2).unwrap().unwrap().last, 2);
    assert_eq!(reopened.view(2).unwrap().unwrap().proposals.len(), 1);
    drop(reopened.close().unwrap());
}

#[test]
fn group_log_behind_and_refusal_barriers_hold_fifo_order() {
    let log = Log::create(sim(23), config(4, Waits::Told), ID).unwrap();
    let mut h = log.group(1).unwrap();
    // Submit an invalid gap at index 5 followed in the same batch by valid index 1:
    // the second write in the same handle epoch MUST be refused `Behind`, never overtake index 5.
    h.submit(entry(5, 1, 55)).unwrap();
    h.submit(entry(1, 1, 11)).unwrap();
    log.cut().unwrap().wait().unwrap();
    assert!(matches!(h.wait(), Some(Err(LogError::Invalid { .. }))));
    assert!(matches!(h.wait(), Some(Err(LogError::Behind(1)))));
    assert!(h.view().unwrap().is_none());
    drop(h);

    // Compacting over frame entries breaks cleanly to a second frame without corrupting state.
    let p1 = log.submit(3, entry(1, 1, 1)).unwrap();
    let p2 = log
        .submit(
            3,
            Update {
                start: Some(Start { index: 1, term: 1 }),
                ..Update::default()
            },
        )
        .unwrap();
    log.cut().unwrap().wait().unwrap();
    p1.wait().unwrap();
    p2.wait().unwrap();
    assert_eq!(log.view(3).unwrap().unwrap().start.index, 1);

    // Crash sweep after coalesced multi-group frame recovers clean durable state.
    let before = log.with_file(|f| f.stats().unwrap()).unwrap().syncs;
    let p3 = log.submit(3, entry(2, 2, 2)).unwrap();
    let p4 = log.submit(3, entry(3, 2, 3)).unwrap();
    let cut = log.cut().unwrap().wait();
    assert!(cut.is_ok());
    p3.wait().unwrap();
    p4.wait().unwrap();
    assert_eq!(
        log.with_file(|f| f.stats().unwrap()).unwrap().syncs - before,
        1
    );

    let file = log.close().unwrap();
    file.inject(Fault::BitFlip {
        offset: 16 * BLOCK as u64 + 4 * BLOCK as u64 + 8,
        bit: 0,
        stored: true,
    })
    .unwrap();
    file.crash(Crash::LoseAll).unwrap();
    let (reopened, rec) = Log::open(file, config(4, Waits::Never), ID).unwrap();
    assert!(rec.damaged.is_empty());
    assert_eq!(rec.restored, vec![3]);
    let view = reopened.view(3).unwrap().unwrap();
    assert_eq!(view.last, 1);
    assert_eq!(view.uncertain, Some(Start { index: 3, term: 2 }));
    drop(reopened.close().unwrap());
}
