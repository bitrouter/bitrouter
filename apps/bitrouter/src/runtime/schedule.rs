//! The order in which the calls of one reply start.

/// What the order depends on, for one call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Slot {
    /// The call may overlap its neighbours.
    pub(super) concurrent: bool,
    /// The call only waits, so it does not count against the limit.
    pub(super) waits: bool,
    pub(super) progress: Progress,
}

/// How far a call is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Progress {
    NotStarted,
    Started,
    Finished,
}

/// The indices of the calls that can start now, given all unanswered calls of
/// a reply in the model's order.
///
/// Neighbouring concurrent calls form a group, and any other call is a group
/// of its own. A group starts when every group before it has finished, so a
/// call with an effect sees the effects of everything the model wrote before
/// it and nothing of what it wrote after. Within a group at most `limit` calls
/// run at once, and the next one starts as soon as one finishes.
pub(super) fn startable(slots: &[Slot], limit: usize) -> Vec<usize> {
    let mut rest = slots.iter().enumerate().peekable();
    while let Some((index, first)) = rest.next() {
        let mut group = vec![(index, first)];
        while let Some(next) = rest.next_if(|(_, slot)| first.concurrent && slot.concurrent) {
            group.push(next);
        }
        if group
            .iter()
            .all(|(_, slot)| slot.progress == Progress::Finished)
        {
            continue;
        }
        let running = group
            .iter()
            .filter(|(_, slot)| slot.progress == Progress::Started && !slot.waits)
            .count();
        let mut free = limit.saturating_sub(running);
        return group
            .into_iter()
            .filter(|(_, slot)| {
                if slot.progress != Progress::NotStarted {
                    return false;
                }
                if slot.waits {
                    return true;
                }
                let fits = free > 0;
                free = free.saturating_sub(1);
                fits
            })
            .map(|(index, _)| index)
            .collect();
    }
    Vec::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    const READER: Slot = Slot {
        concurrent: true,
        waits: false,
        progress: Progress::NotStarted,
    };
    const EFFECT: Slot = Slot {
        concurrent: false,
        ..READER
    };
    const WAITING: Slot = Slot {
        waits: true,
        ..READER
    };

    fn started(slot: Slot) -> Slot {
        Slot {
            progress: Progress::Started,
            ..slot
        }
    }

    fn finished(slot: Slot) -> Slot {
        Slot {
            progress: Progress::Finished,
            ..slot
        }
    }

    #[test]
    fn neighbouring_readers_start_together_and_an_effect_runs_alone() {
        let mut slots = [READER, READER, EFFECT, EFFECT, READER];
        assert_eq!(startable(&slots, 16), [0, 1]);

        slots[0] = finished(READER);
        slots[1] = started(READER);
        assert_eq!(startable(&slots, 16), [0usize; 0]);

        slots[1] = finished(READER);
        assert_eq!(startable(&slots, 16), [2]);
        slots[2] = started(EFFECT);
        assert_eq!(startable(&slots, 16), [0usize; 0]);

        slots[2] = finished(EFFECT);
        slots[3] = finished(EFFECT);
        assert_eq!(startable(&slots, 16), [4]);
        slots[4] = finished(READER);
        assert_eq!(startable(&slots, 16), [0usize; 0]);
    }

    #[test]
    fn the_limit_is_a_window_that_slides_in_the_order_of_the_calls() {
        let mut slots = [READER; 20];
        assert_eq!(startable(&slots, 16), (0..16).collect::<Vec<_>>());

        for slot in slots.iter_mut().take(16) {
            *slot = started(READER);
        }
        assert_eq!(startable(&slots, 16), [0usize; 0]);
        slots[7] = finished(READER);
        assert_eq!(startable(&slots, 16), [16]);
        slots[3] = finished(READER);
        slots[4] = finished(READER);
        assert_eq!(startable(&slots, 16), [16, 17, 18]);
    }

    #[test]
    fn waiting_calls_start_at_once_and_take_no_place() {
        let mut slots = [WAITING, READER, WAITING, READER, WAITING, EFFECT];
        assert_eq!(startable(&slots, 1), [0, 1, 2, 4]);

        for index in [0, 1, 2, 4] {
            slots[index] = started(slots[index]);
        }
        assert_eq!(startable(&slots, 1), [0usize; 0]);
        slots[1] = finished(READER);
        assert_eq!(startable(&slots, 1), [3]);
        // The effect starts after the last of them, whatever it waits for.
        slots[3] = finished(READER);
        slots[0] = finished(WAITING);
        slots[2] = finished(WAITING);
        assert_eq!(startable(&slots, 1), [0usize; 0]);
        slots[4] = finished(WAITING);
        assert_eq!(startable(&slots, 1), [5]);
    }

    #[test]
    fn nothing_starts_without_calls() {
        assert_eq!(startable(&[], 16), [0usize; 0]);
    }
}
