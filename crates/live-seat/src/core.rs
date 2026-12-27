//! The seat and its queue, shared by the browser's message handler and the app.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use crate::messages::{LiveEditorMsg, LivePageMsg};
use crate::queue::PageQueue;
use crate::seat::{LiveSeat, SeatAdapter};

/// The seat and its queue: what the browser's message handler and the app share. Messages are
/// handled as they arrive; while the app holds the seat they wait for [`Self::drain`]. The live
/// flag follows the seat as each message is handled, so Save sees a start or a stop at once.
pub struct LiveCore<A: SeatAdapter> {
    seat: RefCell<LiveSeat<A>>,
    queue: RefCell<PageQueue>,
    active: Rc<Cell<bool>>,
    /// The shared session is lent to the screen for the current frame: messages wait.
    lent: Cell<bool>,
}

impl<A: SeatAdapter> LiveCore<A> {
    pub fn new(seat: LiveSeat<A>) -> Self {
        Self::with_flag(seat, Rc::default())
    }

    /// With the live flag the host reads at Save.
    pub fn with_flag(seat: LiveSeat<A>, active: Rc<Cell<bool>>) -> Self {
        Self {
            seat: RefCell::new(seat),
            queue: RefCell::default(),
            active,
            lent: Cell::new(false),
        }
    }

    pub fn seat(&self) -> &RefCell<LiveSeat<A>> {
        &self.seat
    }

    /// The live flag: on while a session runs.
    pub fn active(&self) -> Rc<Cell<bool>> {
        Rc::clone(&self.active)
    }

    /// One message from the page: queued, then handled at once if the seat is free.
    pub fn hear(&self, message: LivePageMsg, now_ms: u64) -> Vec<LiveEditorMsg> {
        let mut out = Vec::new();
        if self.queue.borrow_mut().push(message).is_err() {
            log::warn!("live: too many page messages waiting; resetting the connection");
            out.push(LiveEditorMsg::Reset { kind: "overloaded" });
        }
        out.extend(self.drain(now_ms));
        out
    }

    /// Handles the waiting messages in order, unless the app holds the seat.
    pub fn drain(&self, now_ms: u64) -> Vec<LiveEditorMsg> {
        if self.lent.get() {
            return Vec::new();
        }
        let Ok(mut seat) = self.seat.try_borrow_mut() else {
            return Vec::new();
        };
        let mut out = Vec::new();
        loop {
            let next = self.queue.borrow_mut().pop();
            let Some(message) = next else { break };
            out.extend(seat.handle(message, now_ms));
            self.active.set(seat.is_active());
        }
        out
    }

    /// Lends the shared session to the screen for one frame: `session` (the app's) and the
    /// seat's change places. A stopped session's unshared session replaces the app's first.
    /// Until [`Self::give_back`], page messages wait.
    pub fn lend(&self, session: &mut A::Session) {
        if self.lent.get() {
            return;
        }
        let Ok(mut seat) = self.seat.try_borrow_mut() else {
            return;
        };
        if let Some(finished) = seat.take_finished() {
            *session = finished;
        }
        if seat.swap_session(session) {
            self.lent.set(true);
        }
    }

    /// Takes the shared session back at the end of the frame.
    pub fn give_back(&self, session: &mut A::Session) {
        if !self.lent.get() {
            return;
        }
        let Ok(mut seat) = self.seat.try_borrow_mut() else {
            return;
        };
        seat.swap_session(session);
        self.lent.set(false);
    }

    /// Lends the shared session for one call into the app and takes it back, whatever the call:
    /// a hidden tab may skip drawing, so no lend may outlive the call it was made for, or the
    /// seat would stop applying frames and answering ticks. Returns what was handled before and
    /// after the call, with the call's own result.
    pub fn during<T>(
        &self,
        session: &mut A::Session,
        now_ms: u64,
        call: impl FnOnce(&mut A::Session) -> T,
    ) -> (Vec<LiveEditorMsg>, T) {
        let mut out = self.drain(now_ms);
        self.lend(session);
        let result = call(session);
        self.give_back(session);
        out.extend(self.drain(now_ms));
        (out, result)
    }

    /// Whether the shared session is lent to the screen now.
    pub fn is_lent(&self) -> bool {
        self.lent.get()
    }
}
