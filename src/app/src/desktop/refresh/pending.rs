/// One background read per chat. Requests made while it runs collapse into a
/// single read after it, and a result from before a local change is dropped.
#[derive(Default)]
pub(in crate::desktop) struct Pending {
    running: bool,
    again: bool,
    generation: u64,
}

impl Pending {
    pub(super) fn running(&self) -> bool {
        self.running
    }

    /// The generation to read for, or `None` when a read is already running
    /// and another will follow it.
    pub(super) fn start(&mut self) -> Option<u64> {
        if self.running {
            self.again = true;
            return None;
        }
        self.running = true;
        Some(self.generation)
    }

    /// End the read for `generation`: whether its result still applies, and
    /// whether to read again.
    pub(super) fn finish(&mut self, generation: u64) -> (bool, bool) {
        self.running = false;
        (
            generation == self.generation,
            std::mem::take(&mut self.again),
        )
    }

    /// The chat changed here. Replace a running read with a fresh one.
    pub(in crate::desktop) fn invalidate(&mut self) {
        self.generation += 1;
        self.again = self.running;
    }

    /// The chat was unloaded. Drop a running read and any queued behind it.
    pub(super) fn discard(&mut self) {
        self.generation += 1;
        self.again = false;
    }
}

#[test]
fn reads_coalesce_and_results_from_before_a_change_are_dropped() {
    let mut pending = Pending::default();
    let first = pending.start().unwrap();
    assert_eq!(pending.start(), None);
    assert_eq!(pending.finish(first), (true, true));

    let stale = pending.start().unwrap();
    pending.invalidate();
    assert_eq!(pending.finish(stale), (false, true));

    let unloaded = pending.start().unwrap();
    assert_eq!(pending.start(), None);
    pending.discard();
    assert_eq!(pending.finish(unloaded), (false, false));

    // With nothing running there is nothing to repeat.
    pending.invalidate();
    let current = pending.start().unwrap();
    assert_eq!(pending.finish(current), (true, false));
}
