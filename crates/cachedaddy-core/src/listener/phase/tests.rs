//! Watching a listener's phase.

use std::time::Duration;

use super::{Phase, Phases};

#[tokio::test]
async fn a_wait_ends_when_the_phase_is_reached() {
    let phases = Phases::new();
    let watch = phases.watch();
    let waiting = tokio::spawn(async move { watch.reached(Phase::Draining).await });
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert!(!waiting.is_finished());
    phases.set(Phase::Draining);
    tokio::time::timeout(Duration::from_secs(5), waiting)
        .await
        .expect("woken")
        .unwrap();
}

#[tokio::test]
async fn a_wait_for_a_later_phase_outlasts_an_earlier_one() {
    let phases = Phases::new();
    let watch = phases.watch();
    let waiting = tokio::spawn(async move { watch.reached(Phase::Abort).await });
    tokio::time::sleep(Duration::from_millis(20)).await;
    phases.set(Phase::Draining);
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert!(!waiting.is_finished());
    phases.set(Phase::Abort);
    tokio::time::timeout(Duration::from_secs(5), waiting)
        .await
        .expect("woken")
        .unwrap();
}

#[test]
fn the_phase_only_moves_forward() {
    let phases = Phases::new();
    let watch = phases.watch();
    phases.set(Phase::Abort);
    phases.set(Phase::Draining);
    assert_eq!(watch.now(), Phase::Abort);
}

#[test]
fn dropped_watchers_leave_their_slots_to_the_next() {
    let phases = Phases::new();
    for _ in 0..3 {
        let watches: Vec<_> = (0..4).map(|_| phases.watch()).collect();
        let clones = watches.clone();
        drop((watches, clones));
    }
    let watchers = super::lock(&phases.shared.watchers);
    assert_eq!(watchers.slots.len(), 4);
    assert!(watchers.slots.iter().all(|slot| slot.upgrade().is_none()));
}
