//! Who the credential is, asked of the wiki once and kept.
//!
//! XWiki serves a request whose basic auth it refuses as the guest, with
//! `200` wherever guests may read, so a wrong password would read as a
//! working one. Every call that reads or writes the wiki first holds whom
//! XWiki served ([`crate::api::Client::current_user`]) to the configured
//! login. The answer is kept in the source's memory between calls
//! (knobas 1.8.0), so a sync, a write and a refresh in a row ask once.
//!
//! knobas drops the memory when the source's config or credential changes,
//! so a new password is always asked about. What it cannot see is a
//! password changed in XWiki alone: a call the wiki then refuses
//! (`Unauthorized`) forgets the kept login, and the next call asks again.

use knobas_adapter_sdk::SourceError;

/// The name the verified login is kept under.
pub const KEPT: &str = "who-am-i";

/// Where the verified login is kept between calls.
pub trait Kept {
    /// The login kept, if any.
    fn get(&self) -> Option<String>;
    /// Keep `login`. A store that cannot keep it keeps nothing, and the
    /// next call asks again.
    fn set(&self, login: &str);
    /// Forget the kept login.
    fn forget(&self);
}

/// The source's memory, which the host keeps per built source.
pub struct Memory;

impl Kept for Memory {
    fn get(&self) -> Option<String> {
        knobas_adapter_sdk::memory::get_text(KEPT)
    }

    fn set(&self, login: &str) {
        // Refused past the store's bound, or for a source built again since
        // the call began: then the next call asks again, which is correct.
        let _ = knobas_adapter_sdk::memory::set_text(KEPT, login);
    }

    fn forget(&self) {
        knobas_adapter_sdk::memory::remove(KEPT);
    }
}

/// The configured login, once the wiki has served the credential as it:
/// from `kept` when an earlier call verified it, else by `ask`ing the wiki
/// whom it serves (`None` for the guest), which is then kept.
///
/// # Errors
///
/// [`SourceError::Unauthorized`] for no configured login, or a wiki that
/// serves the credential as someone else or as the guest; `ask`'s fault.
pub fn verified(
    kept: &dyn Kept,
    username: Option<&str>,
    ask: impl FnOnce() -> Result<Option<String>, SourceError>,
) -> Result<String, SourceError> {
    let username = configured(username)?;
    if kept.get().as_deref() == Some(username) {
        return Ok(username.to_owned());
    }
    asked(kept, username, ask)
}

/// [`verified`], asking the wiki whatever is kept: *Test connection*'s,
/// which says whom the wiki serves now.
///
/// # Errors
///
/// As [`verified`].
pub fn verified_now(
    kept: &dyn Kept,
    username: Option<&str>,
    ask: impl FnOnce() -> Result<Option<String>, SourceError>,
) -> Result<String, SourceError> {
    asked(kept, configured(username)?, ask)
}

/// `answer`, having forgotten the kept login when the wiki refused the
/// credential.
pub fn forgetting_on_refusal<T>(
    kept: &dyn Kept,
    answer: Result<T, SourceError>,
) -> Result<T, SourceError> {
    if matches!(answer, Err(SourceError::Unauthorized { .. })) {
        kept.forget();
    }
    answer
}

fn configured(username: Option<&str>) -> Result<&str, SourceError> {
    username
        .map(str::trim)
        .filter(|u| !u.is_empty())
        .ok_or_else(SourceError::unauthorized)
}

fn asked(
    kept: &dyn Kept,
    username: &str,
    ask: impl FnOnce() -> Result<Option<String>, SourceError>,
) -> Result<String, SourceError> {
    let current = ask()?;
    if current.as_deref().map(crate::page::account).as_deref() == Some(username) {
        kept.set(username);
        Ok(username.to_owned())
    } else {
        kept.forget();
        Err(SourceError::Unauthorized { status: Some(401) })
    }
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};

    use super::*;

    #[derive(Default)]
    struct Store(RefCell<Option<String>>);

    impl Kept for Store {
        fn get(&self) -> Option<String> {
            self.0.borrow().clone()
        }
        fn set(&self, login: &str) {
            *self.0.borrow_mut() = Some(login.to_owned());
        }
        fn forget(&self) {
            *self.0.borrow_mut() = None;
        }
    }

    /// The wiki, answering whom it serves and counting the asks.
    struct Wiki {
        serves: Option<&'static str>,
        asks: Cell<u32>,
    }

    impl Wiki {
        fn serving(serves: Option<&'static str>) -> Self {
            Self {
                serves,
                asks: Cell::new(0),
            }
        }
        fn ask(&self) -> Result<Option<String>, SourceError> {
            self.asks.set(self.asks.get() + 1);
            Ok(self.serves.map(str::to_owned))
        }
    }

    #[test]
    fn three_calls_in_a_row_ask_the_wiki_once() {
        let store = Store::default();
        let wiki = Wiki::serving(Some("xwiki:XWiki.MaraLindqvist"));
        for _ in 0..3 {
            assert_eq!(
                verified(&store, Some("MaraLindqvist"), || wiki.ask()).unwrap(),
                "MaraLindqvist"
            );
        }
        assert_eq!(wiki.asks.get(), 1);
    }

    #[test]
    fn the_guest_is_refused_and_nothing_is_kept() {
        let store = Store::default();
        let wiki = Wiki::serving(None);
        for _ in 0..2 {
            assert!(matches!(
                verified(&store, Some("MaraLindqvist"), || wiki.ask()),
                Err(SourceError::Unauthorized { status: Some(401) })
            ));
        }
        assert_eq!(wiki.asks.get(), 2, "a refusal is asked again, never kept");
        assert_eq!(store.get(), None);
    }

    #[test]
    fn a_login_kept_for_another_name_is_asked_about_again() {
        let store = Store::default();
        store.set("JonasBecker");
        let wiki = Wiki::serving(Some("XWiki.MaraLindqvist"));
        verified(&store, Some("MaraLindqvist"), || wiki.ask()).unwrap();
        assert_eq!(wiki.asks.get(), 1);
        assert_eq!(store.get().as_deref(), Some("MaraLindqvist"));
    }

    #[test]
    fn no_login_configured_is_refused_without_asking() {
        let store = Store::default();
        let wiki = Wiki::serving(Some("XWiki.MaraLindqvist"));
        assert!(matches!(
            verified(&store, Some("  "), || wiki.ask()),
            Err(SourceError::Unauthorized { status: None })
        ));
        assert_eq!(wiki.asks.get(), 0);
    }

    #[test]
    fn test_connection_asks_whatever_is_kept_and_keeps_the_answer() {
        let store = Store::default();
        store.set("MaraLindqvist");
        let wiki = Wiki::serving(None);
        assert!(verified_now(&store, Some("MaraLindqvist"), || wiki.ask()).is_err());
        assert_eq!(wiki.asks.get(), 1);
        assert_eq!(
            store.get(),
            None,
            "the guest's answer forgets the kept login"
        );
    }

    #[test]
    fn a_refused_call_forgets_the_kept_login_and_another_fault_does_not() {
        let store = Store::default();
        store.set("MaraLindqvist");
        let _ = forgetting_on_refusal::<()>(&store, Err(SourceError::Unreachable("down".into())));
        assert_eq!(store.get().as_deref(), Some("MaraLindqvist"));
        let _ = forgetting_on_refusal::<()>(
            &store,
            Err(SourceError::Unauthorized { status: Some(401) }),
        );
        assert_eq!(store.get(), None);
    }
}
