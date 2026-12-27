//! The page messages waiting while the app holds the seat.

use std::collections::VecDeque;

use crate::messages::{LivePageMsg, MAX_COLOUR_CHARS, MAX_INITIALS_CHARS, MAX_NAME_CHARS};

/// The most page messages held while the app has the seat.
pub const MAX_QUEUED: usize = 4096;
/// The most frame and people bytes held while the app has the seat; one base may wait besides.
pub const MAX_QUEUED_BYTES: usize = 16 << 20;
/// What a queued person costs against [`MAX_QUEUED_BYTES`]: the bound on their fields.
const PERSON_BYTES: usize = 4 * (MAX_NAME_CHARS + MAX_INITIALS_CHARS + MAX_COLOUR_CHARS) + 16;

/// The page messages waiting while the app holds the seat, bounded by count and by bytes. On
/// overflow it sheds what a reconnect sends again (frames, ticks, people, the base) and keeps
/// the lifecycle messages; the caller resets the connection loudly instead of dropping one.
#[derive(Default)]
pub struct PageQueue {
    items: VecDeque<LivePageMsg>,
    bytes: usize,
    has_base: bool,
    /// An overflow reset the connection: frames, ticks, people and bases are dropped quietly
    /// until the next lifecycle message, so one overflow gives one reset.
    overflowed: bool,
}

/// The queue overflowed; the connection must be reset.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Overloaded;

impl PageQueue {
    pub fn push(&mut self, message: LivePageMsg) -> Result<(), Overloaded> {
        if is_lifecycle(&message) {
            self.push_lifecycle(message);
            return Ok(());
        }
        if self.overflowed {
            return Ok(());
        }
        let base = matches!(message, LivePageMsg::Base(_));
        let cost = cost(&message);
        let fits = self.items.len() < MAX_QUEUED
            && if base {
                !self.has_base
            } else {
                self.bytes.saturating_add(cost) <= MAX_QUEUED_BYTES
            };
        if fits {
            self.has_base |= base;
            self.bytes = self.bytes.saturating_add(cost);
            self.items.push_back(message);
            return Ok(());
        }
        self.shed();
        self.overflowed = true;
        Err(Overloaded)
    }

    /// Lifecycle messages are kept, bounded: an `open` or `closed` right after another replaces
    /// it (only the socket's last state matters), and past [`MAX_QUEUED`] the oldest message is
    /// dropped with a warning. Any lifecycle message ends an overflow.
    fn push_lifecycle(&mut self, message: LivePageMsg) {
        let socket = matches!(message, LivePageMsg::Open | LivePageMsg::Closed);
        self.overflowed = false;
        if socket
            && matches!(
                self.items.back(),
                Some(LivePageMsg::Open | LivePageMsg::Closed)
            )
        {
            self.items.pop_back();
        }
        if self.items.len() >= MAX_QUEUED {
            log::warn!("live: too many page messages waiting; the oldest was dropped");
            if let Some(dropped) = self.items.pop_front() {
                self.bytes = self.bytes.saturating_sub(cost(&dropped));
                if matches!(dropped, LivePageMsg::Base(_)) {
                    self.has_base = false;
                }
            }
        }
        self.items.push_back(message);
    }

    pub fn pop(&mut self) -> Option<LivePageMsg> {
        let message = self.items.pop_front()?;
        self.bytes = self.bytes.saturating_sub(cost(&message));
        if matches!(message, LivePageMsg::Base(_)) {
            self.has_base = false;
        }
        Some(message)
    }

    /// How many messages wait.
    pub fn len(&self) -> usize {
        self.items.len()
    }

    /// Whether nothing waits.
    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    fn shed(&mut self) {
        self.items.retain(is_lifecycle);
        // Lifecycle messages cost nothing against the byte bound.
        self.bytes = 0;
        self.has_base = false;
    }
}

fn is_lifecycle(message: &LivePageMsg) -> bool {
    matches!(
        message,
        LivePageMsg::Start { .. } | LivePageMsg::Open | LivePageMsg::Closed | LivePageMsg::Stop
    )
}

/// What a waiting message costs against [`MAX_QUEUED_BYTES`]; a base is bounded on its own.
fn cost(message: &LivePageMsg) -> usize {
    match message {
        LivePageMsg::Frame(frame) => frame.len(),
        LivePageMsg::People(people) => people.len().saturating_mul(PERSON_BYTES),
        _ => 0,
    }
}
