//! A spool's tail in memory: relayed within its bound to every reader, or kept whole.

use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;

use super::{RELAY, STALL, Tail};
use crate::fetch::memory::Memory;

const MIB: usize = 1 << 20;

fn mib(byte: u8) -> Bytes {
    Bytes::from(vec![byte; MIB])
}

/// Whether `future` is still waiting after a moment.
async fn waits<F: Future>(future: F) -> bool {
    tokio::time::timeout(Duration::from_millis(20), future)
        .await
        .is_err()
}

#[tokio::test]
async fn a_relayed_tail_waits_for_its_slowest_reader_beyond_its_bound() {
    let tail = Arc::new(Tail::default());
    let fast = tail.join().unwrap();
    let slow = tail.join().unwrap();
    tail.begin(10, None, None);
    let chunks = usize::try_from(RELAY).unwrap() / MIB;
    for i in 0..chunks {
        let offset = 10 + (i * MIB) as u64;
        tail.push(offset, mib(1)).await.unwrap();
    }
    // One more than the bound, and nobody has read: the writer waits.
    let past = 10 + RELAY;
    let mut pushed = tokio::spawn({
        let tail = Arc::clone(&tail);
        async move { tail.push(past, mib(2)).await }
    });
    assert!(waits(&mut pushed).await, "held up by its readers");
    tail.at(fast, past).unwrap();
    assert!(waits(&mut pushed).await, "still by the slow one");
    // The slow reader passes the first chunk: it is dropped, and the writer goes on.
    tail.at(slow, 10 + MIB as u64).unwrap();
    pushed.await.unwrap().unwrap();
    assert!(tail.read(10, 1).is_err(), "dropped once passed");
    assert_eq!(tail.read(past, 3).unwrap(), Bytes::from_static(&[2, 2, 2]));
    // A reader joining now would need what was dropped.
    assert!(tail.join().is_none());
    // Bytes the tail holds already are skipped; a gap is refused.
    tail.push(past, mib(9)).await.unwrap();
    assert_eq!(tail.read(past, 1).unwrap(), Bytes::from_static(&[2]));
    assert!(tail.push(past + 2 * MIB as u64, mib(3)).await.is_err());
}

#[tokio::test(start_paused = true)]
async fn a_reader_that_reads_nothing_is_cut_off_not_waited_for_for_ever() {
    let tail = Tail::default();
    let stalled = tail.join().unwrap();
    let reading = tail.join().unwrap();
    tail.begin(0, None, None);
    let chunks = usize::try_from(RELAY).unwrap() / MIB;
    for i in 0..chunks {
        tail.push((i * MIB) as u64, mib(1)).await.unwrap();
    }
    tail.at(reading, RELAY).unwrap();
    let pushed = tokio::spawn(async move {
        tail.push(RELAY, mib(2)).await.unwrap();
        tail
    });
    tokio::time::sleep(STALL + Duration::from_secs(1)).await;
    let tail = pushed.await.unwrap();
    assert!(tail.at(stalled, MIB as u64).is_err(), "cut off");
    tail.at(reading, RELAY + 1).unwrap();
}

#[tokio::test]
async fn a_kept_tail_keeps_every_byte_from_the_memory_cap() {
    let memory = Memory::new(64 << 20, 0).unwrap();
    let tail = Tail::default();
    tail.begin(0, Some(memory), None);
    let chunks = 2 * usize::try_from(RELAY).unwrap() / MIB;
    for i in 0..chunks {
        tail.push((i * MIB) as u64, mib(u8::try_from(i).unwrap()))
            .await
            .unwrap();
    }
    assert_eq!(tail.read(0, 2).unwrap(), Bytes::from_static(&[0, 0]));
    let last = ((chunks - 1) * MIB) as u64;
    assert_eq!(
        tail.read(last, 1).unwrap(),
        Bytes::from(vec![u8::try_from(chunks - 1).unwrap()])
    );
    assert!(tail.join().is_some(), "nothing dropped");

    let small = Memory::new(MIB as u64 / 2, 0).unwrap();
    let tail = Tail::default();
    tail.begin(0, Some(small), None);
    assert!(
        tail.push(0, mib(1)).await.is_err(),
        "more than the memory cap"
    );
}
