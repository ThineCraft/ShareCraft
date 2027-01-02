//! The live room's presence relay and room notices (G5 Task 4), kept apart from the room's
//! ordering and checkpoint code: presence notes and the `Returning` and `Saved` notices.

use std::collections::BTreeSet;

use collab_core::ids::{ClientId, Seq};
use protocol::live::{LiveBuild, LiveServerMsg, ParticipantNo};
use tokio::time::Instant;

use super::{LiveRoom, encode};
use crate::live_store::LiveStore;
use crate::room::{ConnId, Outbound};

/// Rooms whose format starts with one of these take a desktop build only when it names its
/// engine.
///
/// A desktop build that names none could compute with another maths library from the browser
/// builds, and the room's copies would drift apart. One that names an engine is held to the
/// room's engine.
const ENGINE_REQUIRED_FORMAT_PREFIXES: &[&str] = &["gridcraft/", "wordcraft/", "pdfcraft/"];

/// Whether a join may not enter a room of `format`; the connection answers it `BuildRefused`
/// and closes before it reaches the room, so no place is given.
pub(crate) fn build_refused(format: &str, build: LiveBuild, engine: Option<&str>) -> bool {
    build == LiveBuild::Desktop
        && engine.is_none()
        && ENGINE_REQUIRED_FORMAT_PREFIXES
            .iter()
            .any(|prefix| format.starts_with(prefix))
}

impl<S: LiveStore> LiveRoom<S> {
    /// A presence note from the connection `conn`: kept as its place's latest and relayed to
    /// every other connected member. Dropped when the connection holds no place, or when the
    /// note is too large or comes too fast.
    pub(super) fn relay_presence(&mut self, conn: ConnId, client: ClientId, payload: String) {
        let Some(participant) = self.current_participant(conn, client) else {
            return;
        };
        if let Some(message) = self.presence.note(participant, payload, Instant::now()) {
            self.send_to_others(client, &message);
        }
    }

    /// After a join's catch-up: the joiner gets everyone else's current note. A returning
    /// client is announced to the others later, at its return barrier
    /// ([`Self::announce_returning`]).
    pub(super) fn after_join(&mut self, client: ClientId, participant: ParticipantNo) {
        let notes = self
            .presence
            .current(participant)
            .iter()
            .map(encode)
            .collect::<Vec<_>>();
        if !notes.is_empty()
            && self
                .members
                .send(Some(client), &Outbound::Many(notes))
                .any()
        {
            self.broadcast_people();
        }
    }

    /// Tells everyone but the returning client that it is back with saved work of its own:
    /// sent once, when the version before its batch is stored and it is told `ReturnReady`.
    pub(super) fn announce_returning(&mut self, client: ClientId, participant: ParticipantNo) {
        self.send_to_others(client, &LiveServerMsg::Returning { participant });
    }

    /// Clears the note of every place that is no longer held or no longer connected, telling
    /// everyone. Called whenever the people list is sent, which every connect, disconnect,
    /// leave, expiry and removal does. Returns whether a member was dropped meanwhile (its
    /// queue was full), so the caller sends the people list again.
    pub(super) fn drop_absent_presence(&mut self) -> bool {
        let present = self
            .session
            .as_ref()
            .into_iter()
            .flat_map(|session| &session.places)
            .filter(|(_, place)| {
                place.held
                    && self
                        .members
                        .iter()
                        .any(|member| member.client == place.client)
            })
            .map(|(participant, _)| *participant)
            .collect::<BTreeSet<_>>();
        let mut dropped = false;
        for cleared in self
            .presence
            .keep_only(|participant| present.contains(&participant))
        {
            dropped |= self
                .members
                .send(None, &Outbound::One(encode(&cleared)))
                .any();
        }
        dropped
    }

    /// Tells everyone a checkpoint was stored (`verified` false) or verified; `major` when it
    /// is kept as a major version, `mismatch` when two editors' checkpoints disagreed and both
    /// were kept.
    pub(super) fn notify_saved(
        &mut self,
        revision: String,
        through: Seq,
        verified: bool,
        major: bool,
        mismatch: bool,
    ) {
        let frame = encode(&LiveServerMsg::Saved {
            revision,
            through,
            verified,
            major,
            mismatch,
        });
        if self.members.send(None, &Outbound::One(frame)).any() {
            self.broadcast_people();
        }
    }

    /// Sends `message` to every connected member but `except`. A member dropped because its
    /// queue was full is shown as gone at once.
    fn send_to_others(&mut self, except: ClientId, message: &LiveServerMsg) {
        let frame = Outbound::One(encode(message));
        let others = self
            .members
            .iter()
            .map(|member| member.client)
            .filter(|client| *client != except)
            .collect::<Vec<_>>();
        let mut dropped = false;
        for client in others {
            dropped |= self.members.send(Some(client), &frame).any();
        }
        if dropped {
            self.broadcast_people();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_unnamed_desktop_builds_of_co_authoring_rooms_are_refused() {
        assert!(build_refused("gridcraft/1", LiveBuild::Desktop, None));
        assert!(!build_refused("gridcraft/1", LiveBuild::Desktop, Some("a")));
        assert!(!build_refused("gridcraft/1", LiveBuild::Browser, None));
        assert!(!build_refused("stand-in/1", LiveBuild::Desktop, None));
        assert!(!build_refused("gridcraftish/1", LiveBuild::Desktop, None));
        assert!(build_refused("wordcraft/1", LiveBuild::Desktop, None));
        assert!(build_refused("pdfcraft/1", LiveBuild::Desktop, None));
    }

    #[test]
    fn desktop_wordcraft_without_engine_is_refused() {
        assert!(build_refused("wordcraft/1", LiveBuild::Desktop, None));
        assert!(!build_refused("wordcraft/1", LiveBuild::Desktop, Some("a")));
        assert!(!build_refused("wordcraft/1", LiveBuild::Browser, None));
        assert!(!build_refused("wordcraftish/1", LiveBuild::Desktop, None));
    }

    #[test]
    fn desktop_pdfcraft_without_engine_is_refused() {
        assert!(build_refused("pdfcraft/1", LiveBuild::Desktop, None));
        assert!(!build_refused(
            "pdfcraft/1",
            LiveBuild::Desktop,
            Some("abc")
        ));
        assert!(!build_refused("pdfcraft/1", LiveBuild::Browser, None));
        assert!(!build_refused("pdfcraftish/1", LiveBuild::Desktop, None));
    }
}
