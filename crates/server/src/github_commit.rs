//! The pure commit builder, the commit message, the pacer and the one mapping of GitHub's
//! answers (D174, D175, D179, D183). Owned by the GitHub track (Plan 2).

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex, PoisonError};
use std::time::Duration;

use records::AwayReason;
use time::OffsetDateTime;
use uuid::Uuid;

use crate::github::GithubError;

/// What a GitHub answer to a write comes to (D182): the library goes away, with GitHub's
/// retry time when it gave one; the commits are built again on the moved head; or only the
/// entry fails, with a sentence for the person.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum GithubDisposition {
    Away(AwayReason, Option<OffsetDateTime>),
    Rebuild,
    Fail(String),
}

/// The one mapping of GitHub's answers to what happens (as `disposition` does for Graph).
pub(crate) fn github_disposition(e: &GithubError) -> GithubDisposition {
    match e {
        GithubError::Network(_) | GithubError::Other(_) | GithubError::Truncated => {
            GithubDisposition::Away(AwayReason::Unreachable, None)
        }
        GithubError::RateLimited { retry_at } | GithubError::SecondaryLimit { retry_at } => {
            GithubDisposition::Away(AwayReason::Throttled, Some(*retry_at))
        }
        GithubError::Unauthorized => GithubDisposition::Away(AwayReason::SignIn, None),
        GithubError::Forbidden => GithubDisposition::Away(AwayReason::Forbidden, None),
        GithubError::Protected => GithubDisposition::Away(AwayReason::Protected, None),
        GithubError::NotFound | GithubError::Archived => {
            GithubDisposition::Away(AwayReason::Gone, None)
        }
        GithubError::NotFastForward => GithubDisposition::Rebuild,
        GithubError::Rejected(sentence) => GithubDisposition::Fail((*sentence).to_owned()),
        GithubError::TooLarge => GithubDisposition::Fail(TOO_LARGE.to_owned()),
    }
}

/// The sentence of an entry too large for GitHub.
pub(crate) const TOO_LARGE: &str =
    "This file is larger than GitHub takes from ShareCraft (50 MiB), so it cannot be sent.";

/// One token's pacer: when its next content-creating request may go, and its count this hour.
struct Pacer {
    next: tokio::time::Instant,
    hour_from: OffsetDateTime,
    count: u32,
}

/// Every token's pacer, by the token's key (D183). In a static, as `sharepoint_queue`'s gates
/// are, so `lib.rs` is not edited.
static PACERS: LazyLock<Mutex<HashMap<Uuid, Pacer>>> = LazyLock::new(|| Mutex::new(HashMap::new()));

/// Waits until a content-creating request (blob, tree, commit, branch move) with the token
/// `token_key` may go: at least `gap` after the one before, and at most `hourly` in an hour.
///
/// # Errors
/// When this hour's count is spent: the time the next hour starts.
pub(crate) async fn pace(token_key: Uuid, gap: Duration, hourly: u32) -> Result<(), OffsetDateTime> {
    let at = {
        let mut pacers = PACERS.lock().unwrap_or_else(PoisonError::into_inner);
        let now = OffsetDateTime::now_utc();
        let pacer = pacers.entry(token_key).or_insert_with(|| Pacer {
            next: tokio::time::Instant::now(),
            hour_from: now,
            count: 0,
        });
        if now - pacer.hour_from >= time::Duration::HOUR {
            pacer.hour_from = now;
            pacer.count = 0;
        }
        if pacer.count >= hourly {
            return Err(pacer.hour_from + time::Duration::HOUR);
        }
        pacer.count += 1;
        let at = pacer.next.max(tokio::time::Instant::now());
        pacer.next = at + gap;
        at
    };
    tokio::time::sleep_until(at).await;
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn disposition_table() {
        let at = OffsetDateTime::now_utc();
        use GithubDisposition::{Away, Fail, Rebuild};
        assert_eq!(
            github_disposition(&GithubError::Network("x".into())),
            Away(AwayReason::Unreachable, None)
        );
        assert_eq!(
            github_disposition(&GithubError::Other("GitHub answered 502".into())),
            Away(AwayReason::Unreachable, None)
        );
        assert_eq!(
            github_disposition(&GithubError::RateLimited { retry_at: at }),
            Away(AwayReason::Throttled, Some(at))
        );
        assert_eq!(
            github_disposition(&GithubError::SecondaryLimit { retry_at: at }),
            Away(AwayReason::Throttled, Some(at))
        );
        assert_eq!(
            github_disposition(&GithubError::Unauthorized),
            Away(AwayReason::SignIn, None)
        );
        assert_eq!(
            github_disposition(&GithubError::Forbidden),
            Away(AwayReason::Forbidden, None)
        );
        assert_eq!(
            github_disposition(&GithubError::Protected),
            Away(AwayReason::Protected, None)
        );
        assert_eq!(
            github_disposition(&GithubError::NotFound),
            Away(AwayReason::Gone, None)
        );
        assert_eq!(
            github_disposition(&GithubError::Archived),
            Away(AwayReason::Gone, None)
        );
        assert_eq!(github_disposition(&GithubError::NotFastForward), Rebuild);
        assert_eq!(
            github_disposition(&GithubError::Rejected(crate::github::REJECTED)),
            Fail(crate::github::REJECTED.to_owned())
        );
        assert_eq!(
            github_disposition(&GithubError::TooLarge),
            Fail(TOO_LARGE.to_owned())
        );
    }

    #[tokio::test]
    async fn pace_spaces_requests_by_the_gap() {
        let key = Uuid::new_v4();
        let started = std::time::Instant::now();
        for _ in 0..3 {
            pace(key, Duration::from_millis(50), 400).await.unwrap();
        }
        assert!(started.elapsed() >= Duration::from_millis(100));
    }

    #[tokio::test]
    async fn pace_refuses_past_the_hourly_count() {
        let key = Uuid::new_v4();
        pace(key, Duration::ZERO, 2).await.unwrap();
        pace(key, Duration::ZERO, 2).await.unwrap();
        let until = pace(key, Duration::ZERO, 2).await.unwrap_err();
        let now = OffsetDateTime::now_utc();
        assert!(until > now && until <= now + time::Duration::HOUR);
    }
}
