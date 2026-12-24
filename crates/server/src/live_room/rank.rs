//! A person's rank in a live session: the participant number that person first held in it.
//!
//! Editors settle races for the same thing by rank (the PdfCraft design, D501 and D502): the
//! person who opened the file first in the session wins, and keeps that place for as long as
//! the session lasts, however often they close and reopen it. The server stamps the rank on
//! every change, so editors never trust a number a client claims for itself.

use collab_core::ids::UserId;

/// The lowest participant number `user` holds or held among `places` (number and person of
/// every place in one session), or `None` when the person has no place in it.
pub(crate) fn rank_of(
    places: impl IntoIterator<Item = (u32, UserId)>,
    user: UserId,
) -> Option<u32> {
    places
        .into_iter()
        .filter(|(_, person)| *person == user)
        .map(|(number, _)| number)
        .min()
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    fn person(n: u128) -> UserId {
        UserId(Uuid::from_u128(n))
    }

    #[test]
    fn rank_is_first_number_of_same_person() {
        let (a, b) = (person(1), person(2));
        let places = [(1, a), (2, b), (3, a), (4, a)];
        assert_eq!(rank_of(places, a), Some(1));
        assert_eq!(rank_of(places, b), Some(2));
    }

    #[test]
    fn rank_is_per_session() {
        // A later session's places start above every earlier number: its own first wins.
        let (a, b) = (person(1), person(2));
        let later_session = [(7, b), (8, a), (9, b)];
        assert_eq!(rank_of(later_session, a), Some(8));
        assert_eq!(rank_of(later_session, b), Some(7));
        assert_eq!(rank_of(later_session, person(3)), None);
    }
}
