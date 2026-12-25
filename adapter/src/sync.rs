//! The sync: pages of the configured spaces into the mirror.
//!
//! **A full sync** (no cursor, or a legacy v1–v3 / unknown cursor) lists every
//! page of the configured top-level spaces, reads up to [`MAX_PAGES_PER_RUN`]
//! pages per run and checkpoints any remaining pages in `Position::pending`.
//! Once a full walk completes in a single run with no skipped pages it reports
//! `Sink::walked_whole("page")`.
//!
//! **An incremental sync** reads XWiki's modification list from a 2-minute
//! overlap cushion (`since - 120_000`) and deduplicates unchanged pages in the
//! overlap window with a bounded `seen` map (`full_name -> modified`), so clock
//! skew and same-millisecond edits never lose changes while idle polls stay
//! quiet. It also compares the configured spaces' listing against
//! `Position::pages` to detect both deletions (tombstoned once `pending` is
//! empty and no page failed) and newly-appeared / moved-in pages with older
//! timestamps at zero extra listing cost.
//!
//! **Fault tolerance**: authentication and guest-downgrade errors (`401`,
//! `XWiki-User` mismatch, `/bin/login/` redirect) abort immediately so an
//! expired credential can never mirror a partial wiki or drop pages. Non-auth
//! per-page failures (`403` restricted page, `5xx` broken macro render,
//! isolated timeout/parse error) degrade optional sub-calls cleanly (`render`
//! falls back to source markup, missing comments/tags/profiles continue) or
//! skip the unreadable page without tombstoning it, reporting skipped pages
//! via `Sink::left_out`. Consecutive transport failures abort once
//! [`MAX_CONSECUTIVE_TRANSPORT_ERRORS`] is reached.
//!
//! **Kept-memory caching**: page titles and user display names are persisted in
//! `kept_memory` ([`crate::cache`]) so incremental syncs reuse author profiles
//! and single-page [`Run::refresh`] never lists the wiki.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};

use knobas_adapter_sdk::html::{self, Node};
use knobas_adapter_sdk::spi::EntityRef;
use knobas_adapter_sdk::spi::docs::PAGE_KIND;
use knobas_adapter_sdk::{Cursor, Sink, SourceError, SyncItem};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::api::{Client, Modification, Summary};
use crate::cache;
use crate::page::{self, Ancestor, Extra, Space, Target};

/// Overlap cushion subtracted from the watermark before querying XWiki's
/// `/modifications` feed, guarding against clock skew and same-millisecond
/// edits (2 minutes).
pub const OVERLAP_MS: i64 = 120_000;

/// Maximum number of entries retained in the cursor's `seen` map.
pub const MAX_SEEN: usize = 2_000;

/// Maximum number of pages fetched in a single sync run before checkpointing
/// remaining work in [`Position::pending`].
pub const MAX_PAGES_PER_RUN: usize = 150;

/// Consecutive transport (`SourceError::Unreachable`) failures on page reads
/// before assuming the wiki is down and aborting the run.
pub const MAX_CONSECUTIVE_TRANSPORT_ERRORS: usize = 5;

/// The XWiki backend operations used by sync and refresh.
pub trait Wiki {
    fn origin(&self) -> String;
    fn pages(&self, space: Option<&str>) -> Result<Vec<Summary>, SourceError>;
    fn modifications(&self, since: i64) -> Result<Vec<Modification>, SourceError>;
    fn newest_modification(&self) -> Result<Option<i64>, SourceError>;
    fn page(&self, full_name: &str) -> Result<Option<Value>, SourceError>;
    fn comments(&self, full_name: &str) -> Result<Vec<page::Comment>, SourceError>;
    fn tags(&self, full_name: &str) -> Result<Vec<String>, SourceError>;
    fn render(&self, full_name: &str) -> Result<Option<String>, SourceError>;
    fn user_name(&self, reference: &str) -> Result<Option<String>, SourceError>;
}

impl Wiki for Client {
    fn origin(&self) -> String {
        Client::origin(self)
    }

    fn pages(&self, space: Option<&str>) -> Result<Vec<Summary>, SourceError> {
        Client::pages(self, space)
    }

    fn modifications(&self, since: i64) -> Result<Vec<Modification>, SourceError> {
        Client::modifications(self, since)
    }

    fn newest_modification(&self) -> Result<Option<i64>, SourceError> {
        Client::newest_modification(self)
    }

    fn page(&self, full_name: &str) -> Result<Option<Value>, SourceError> {
        Client::page(self, full_name)
    }

    fn comments(&self, full_name: &str) -> Result<Vec<page::Comment>, SourceError> {
        Client::comments(self, full_name)
    }

    fn tags(&self, full_name: &str) -> Result<Vec<String>, SourceError> {
        Client::tags(self, full_name)
    }

    fn render(&self, full_name: &str) -> Result<Option<String>, SourceError> {
        Client::render(self, full_name)
    }

    fn user_name(&self, reference: &str) -> Result<Option<String>, SourceError> {
        Client::user_name(self, reference)
    }
}

/// Sink operations used by [`Run::sync`].
pub trait Output {
    fn item(&mut self, item: SyncItem) -> Result<(), SourceError>;
    fn walked(&mut self, done: u64, of: Option<u64>, unit: &str);
    fn walked_whole(&mut self, kind: &str);
    fn left_out(&mut self, why: &str);
}

impl Output for Sink {
    fn item(&mut self, item: SyncItem) -> Result<(), SourceError> {
        Sink::item(self, item)
    }

    fn walked(&mut self, done: u64, of: Option<u64>, unit: &str) {
        Sink::walked(self, done, of, unit);
    }

    fn walked_whole(&mut self, kind: &str) {
        Sink::walked_whole(self, kind);
    }

    fn left_out(&mut self, why: &str) {
        Sink::left_out(self, why);
    }
}

fn is_false(value: &bool) -> bool {
    !*value
}

/// The cursor's content (`v = 5`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Position {
    pub v: u32,
    /// The newest instant of the modification list read past (epoch ms).
    pub since: i64,
    /// Pages already synced at/above the overlap boundary (`full_name -> modified`
    /// in epoch ms), capped at [`MAX_SEEN`] entries so unchanged pages in the
    /// overlap window are not re-fetched on every run.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub seen: BTreeMap<String, i64>,
    /// Every page the source holds, by full name: compared against the wiki's
    /// listing to find deletions and newly-appeared pages with old timestamps.
    pub pages: BTreeSet<String>,
    /// Remaining pages checkpointed for subsequent runs when a large sync hit
    /// the per-run budget.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pending: Vec<String>,
    /// Pages listed by `/pages` whose record has `hidden: true`, remembered so
    /// incremental sync does not repeatedly re-fetch hidden pages as "new".
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub hidden: BTreeSet<String>,
    /// True while a full walk is still draining across runs via `pending`.
    #[serde(default, skip_serializing_if = "is_false")]
    pub full_walk: bool,
    /// True if any page was skipped during an in-progress full walk.
    #[serde(default, skip_serializing_if = "is_false")]
    pub skipped_in_walk: bool,
}

/// Legacy v4 cursor written by 0.2.2–0.2.3, transitioned cleanly to v5.
#[derive(Deserialize)]
struct PositionV4 {
    v: u32,
    since: i64,
    pages: BTreeSet<String>,
}

/// How an incoming cursor is interpreted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CursorState {
    /// A current v5 cursor.
    Current(Position),
    /// A v4 cursor upgraded cleanly to v5 without forcing a full re-sync.
    UpgradedV4(Position),
    /// No cursor, a legacy v1–v3 cursor, or an unreadable cursor: walk from the top.
    FullSync,
}

impl Position {
    /// 2 since the page set, 3 since a page's payload names its editor
    /// (0.2.0), 4 since it lists whom it mentions (0.2.2), 5 since overlap
    /// `seen` deduplication, `pending` checkpointing and `hidden` tracking
    /// (0.3.0). v4 cursors transition cleanly; older cursors trigger a full
    /// sync so every page gains the fields added in 0.2.x.
    pub const VERSION: u32 = 5;

    /// Read a v5 cursor; older or foreign cursors return `None`.
    #[must_use]
    pub fn read(cursor: &str) -> Option<Self> {
        serde_json::from_str::<Self>(cursor)
            .ok()
            .filter(|p| p.v == Self::VERSION)
    }

    /// Read a v5 cursor or cleanly upgrade a v4 cursor; anything older or
    /// foreign starts a full sync.
    #[must_use]
    pub fn parse(cursor: Option<&str>) -> CursorState {
        let Some(raw) = cursor else {
            return CursorState::FullSync;
        };
        if let Some(pos) = Self::read(raw) {
            return CursorState::Current(pos);
        }
        if let Ok(v4) = serde_json::from_str::<PositionV4>(raw)
            && v4.v == 4
        {
            return CursorState::UpgradedV4(Self {
                v: Self::VERSION,
                since: v4.since,
                seen: BTreeMap::new(),
                pages: v4.pages,
                pending: Vec::new(),
                hidden: BTreeSet::new(),
                full_walk: false,
                skipped_in_walk: false,
            });
        }
        CursorState::FullSync
    }

    /// Serialize this cursor.
    #[must_use]
    pub fn encode(&self) -> Cursor {
        serde_json::to_string(self).expect("a position serializes")
    }
}

/// What one run knows about the synced pages: every page's title, by full
/// name, and the display names it has looked up (seeded from `kept_memory`).
pub struct Index {
    pub titles: BTreeMap<String, String>,
    names: RefCell<BTreeMap<String, Option<String>>>,
    names_dirty: Cell<bool>,
}

impl Index {
    /// Build an index solely from `kept_memory`, making zero HTTP requests.
    #[must_use]
    pub fn from_cache(store: &dyn cache::Store) -> Self {
        Self {
            titles: cache::load_titles(store),
            names: RefCell::new(cache::load_users(store)),
            names_dirty: Cell::new(false),
        }
    }

    /// Fill missing titles and user display names from a previously mirrored
    /// page payload (used by `refresh_with_payload` if `kept_memory` is cold).
    pub fn seed_from_payload(&mut self, payload: &Value) {
        let extra = page::extra(payload);
        if !extra.space.key.is_empty() && !extra.space.name.is_empty() {
            let home = format!("{}.WebHome", escape(&extra.space.key));
            self.titles.entry(home).or_insert(extra.space.name);
        }
        for ancestor in extra.ancestors {
            self.titles
                .entry(ancestor.full_name)
                .or_insert(ancestor.title);
        }
        for (full_name, target) in extra.pages {
            self.titles.entry(full_name).or_insert(target.title);
        }
        let mut names = self.names.borrow_mut();
        for (user, display) in extra.people {
            names.entry(user).or_insert(Some(display));
        }
    }

    /// Persist updated caches back to `kept_memory`.
    pub fn persist(&self, store: &dyn cache::Store, save_titles: bool) {
        if save_titles {
            cache::save_titles(store, &self.titles);
        }
        if self.names_dirty.get() {
            cache::save_users(store, &self.names.borrow());
            self.names_dirty.set(false);
        }
    }
}

/// Outcome of reading a single page during sync or refresh.
enum PageRead {
    Item {
        item: SyncItem,
        modified: Option<i64>,
    },
    Hidden {
        modified: Option<i64>,
    },
    Missing,
    Skipped(SourceError),
    TransportError(SourceError),
}

struct WalkState {
    pages: BTreeSet<String>,
    hidden: BTreeSet<String>,
    seen: BTreeMap<String, i64>,
    since: i64,
    skipped: Vec<(String, String)>,
    changed_state: bool,
}

#[derive(Clone, Copy)]
enum WalkMode<'a> {
    Full {
        pre_walk_mods: &'a BTreeMap<String, i64>,
    },
    Resume {
        full_walk: bool,
    },
    Incremental {
        mod_by_page: &'a BTreeMap<String, i64>,
    },
}

/// One source's sync or refresh, over its wiki client, configured spaces and
/// kept-memory cache.
pub struct Run<'a, W: Wiki + ?Sized = Client> {
    pub client: &'a W,
    pub source_id: &'a str,
    /// Top-level spaces; empty is every space.
    pub spaces: &'a [String],
    /// Kept-memory store for page titles and user display names.
    pub cache: &'a dyn cache::Store,
    /// Maximum number of pages fetched in one run before checkpointing.
    pub max_pages_per_run: usize,
}

impl<W: Wiki + ?Sized> Run<'_, W> {
    /// Whether this source syncs the page `full_name`.
    #[must_use]
    pub fn in_scope(&self, full_name: &str) -> bool {
        self.spaces.is_empty() || self.spaces.contains(&page::top_space(full_name))
    }

    /// Every synced page's title, seeded with cached user display names and
    /// persisted back to `kept_memory`.
    ///
    /// # Errors
    ///
    /// A listing's fault.
    pub fn index(&self) -> Result<Index, SourceError> {
        let mut titles = BTreeMap::new();
        let listings: Vec<Option<&str>> = if self.spaces.is_empty() {
            vec![None]
        } else {
            self.spaces.iter().map(|s| Some(s.as_str())).collect()
        };
        for space in listings {
            for summary in self.client.pages(space)? {
                // `?space=Tide` also lists `Tidewater`: XWiki matches a prefix.
                if self.in_scope(&summary.full_name) {
                    let title = summary
                        .title
                        .filter(|t| !t.trim().is_empty())
                        .unwrap_or_else(|| fallback_title(&summary.full_name));
                    titles.insert(summary.full_name, title);
                }
            }
        }
        cache::save_titles(self.cache, &titles);
        Ok(Index {
            titles,
            names: RefCell::new(cache::load_users(self.cache)),
            names_dirty: Cell::new(false),
        })
    }

    /// A user's display name, reused from `kept_memory` and looked up at most
    /// once across runs. Non-auth lookup failures fall back to `None` without
    /// caching the transient failure.
    fn name(&self, index: &Index, reference: &str) -> Result<Option<String>, SourceError> {
        let key = page::local(reference).to_owned();
        if let Some(known) = index.names.borrow().get(&key) {
            return Ok(known.clone());
        }
        match self.client.user_name(&key) {
            Ok(found) => {
                index.names.borrow_mut().insert(key, found.clone());
                index.names_dirty.set(true);
                Ok(found)
            }
            Err(err) if is_auth_error(&err) => Err(err),
            Err(err) => {
                log_warn(&format!("xwiki: user lookup failed for {key}: {err}"));
                Ok(None)
            }
        }
    }

    /// Read one page with per-page fault tolerance: auth errors fail
    /// immediately; non-auth failures on `page()` return `Skipped` /
    /// `TransportError`; non-auth failures on optional sub-calls (`comments`,
    /// `tags`, `render`, `user_name`) degrade cleanly.
    fn read_page(&self, index: &Index, full_name: &str) -> Result<PageRead, SourceError> {
        if !self.in_scope(full_name) {
            return Ok(PageRead::Missing);
        }
        let mut record = match self.client.page(full_name) {
            Ok(Some(record)) => record,
            Ok(None) => return Ok(PageRead::Missing),
            Err(err) if is_auth_error(&err) => return Err(err),
            Err(err @ SourceError::Unreachable(_)) => return Ok(PageRead::TransportError(err)),
            Err(err) => return Ok(PageRead::Skipped(err)),
        };
        if record.get("hidden").and_then(Value::as_bool) == Some(true) {
            return Ok(PageRead::Hidden {
                modified: record.get("modified").and_then(Value::as_i64),
            });
        }

        let comments = match self.client.comments(full_name) {
            Ok(comments) => comments,
            Err(err) if is_auth_error(&err) => return Err(err),
            Err(err) => {
                log_warn(&format!("xwiki: skipping comments for {full_name}: {err}"));
                Vec::new()
            }
        };
        let tags = match self.client.tags(full_name) {
            Ok(tags) => tags,
            Err(err) if is_auth_error(&err) => return Err(err),
            Err(err) => {
                log_warn(&format!("xwiki: skipping tags for {full_name}: {err}"));
                Vec::new()
            }
        };
        let rendered = match self.client.render(full_name) {
            Ok(html) => html,
            Err(err) if is_auth_error(&err) => return Err(err),
            Err(err) => {
                log_warn(&format!(
                    "xwiki: falling back to source markup for {full_name}: {err}"
                ));
                None
            }
        };

        let str_of = |key: &str| record.get(key).and_then(Value::as_str).map(str::to_owned);
        let title = str_of("title")
            .filter(|t| !t.trim().is_empty())
            .unwrap_or_else(|| fallback_title(full_name));
        let modifier = str_of("modifier");
        let modified = record.get("modified").and_then(Value::as_i64);
        let web_url = str_of("xwikiAbsoluteUrl");
        let creator = str_of("creator");

        let mut users: BTreeSet<String> = BTreeSet::new();
        users.extend(modifier.iter().cloned());
        users.extend(creator);
        users.extend(comments.iter().filter_map(|c| c.author.clone()));
        // Whom the page mentions, as user references: its body as XWiki
        // rendered it (includes too), else its source, then its comments.
        let mut mentioned: Vec<String> = Vec::new();
        if rendered.is_none() {
            mentioned.extend(mentions_in_source(&str_of("content").unwrap_or_default()));
        }
        let mut pages = BTreeMap::new();
        if let Some(rendered) = &rendered {
            let nodes = html::parse(&crate::annotated::elements(rendered));
            references(&nodes, &mut |candidate| {
                if let Some(title) = index.titles.get(candidate) {
                    pages.insert(
                        candidate.to_owned(),
                        Target {
                            title: title.clone(),
                            space: page::top_space(candidate),
                        },
                    );
                }
            });
            mentions(&nodes, &mut mentioned);
        }
        for comment in &comments {
            mentioned.extend(mentions_in_source(&comment.text));
        }
        users.extend(mentioned.iter().cloned());
        let mentions = logins(&mentioned);
        let mut people = BTreeMap::new();
        for user in users {
            if let Some(name) = self.name(index, &user)? {
                people.insert(page::local(&user).to_owned(), name);
            }
        }

        let (spaces, name) = page::split(full_name);
        let home = |depth: usize| format!("{}.WebHome", join(&spaces[..depth]));
        // The pages above: the home page of every enclosing space, outermost
        // first, but the page itself when it is one of them.
        let own_depth = if name == "WebHome" {
            spaces.len()
        } else {
            spaces.len() + 1
        };
        let ancestors = (1..own_depth)
            .map(|depth| {
                let full = home(depth.min(spaces.len()));
                let title = index
                    .titles
                    .get(&full)
                    .cloned()
                    .unwrap_or_else(|| spaces[depth - 1].clone());
                Ancestor {
                    full_name: full,
                    title,
                }
            })
            .collect();
        let top = spaces.first().cloned().unwrap_or_else(|| name.clone());
        let space = Space {
            name: index
                .titles
                .get(&format!("{}.WebHome", escape(&top)))
                .cloned()
                .unwrap_or_else(|| top.clone()),
            key: top,
        };
        let editor = modifier
            .as_deref()
            .map(|reference| page::display_name(&people, reference));
        let extra = Extra {
            space,
            ancestors,
            tags,
            comments,
            people,
            editor,
            mentions,
            html: rendered,
            origin: self.client.origin(),
            pages,
        };

        if let Some(object) = record.as_object_mut() {
            object.remove("links");
            object.insert(
                page::EXTRA.to_owned(),
                serde_json::to_value(extra).expect("the payload's extra serializes"),
            );
        }
        Ok(PageRead::Item {
            item: SyncItem {
                entity: EntityRef::new(self.source_id, full_name),
                kind: PAGE_KIND.to_owned(),
                title,
                // knobas builds a page's search text from the projection and
                // ignores what an external adapter sends here (ADR-0040).
                body_text: String::new(),
                author: modifier.as_deref().map(page::account),
                updated_at: modified.and_then(chrono::DateTime::from_timestamp_millis),
                web_url,
                payload: record,
                deleted: false,
            },
            modified,
        })
    }

    /// Refresh a single page using cached titles and user display names from
    /// `kept_memory` (and optionally the previously mirrored `prior_payload`),
    /// without ever listing the wiki.
    ///
    /// # Errors
    ///
    /// A request's fault on the page record itself or an auth failure.
    pub fn refresh(
        &self,
        full_name: &str,
        prior_payload: Option<&Value>,
    ) -> Result<Option<SyncItem>, SourceError> {
        if !self.in_scope(full_name) {
            return Ok(None);
        }
        let mut index = Index::from_cache(self.cache);
        if let Some(payload) = prior_payload {
            index.seed_from_payload(payload);
        }
        match self.read_page(&index, full_name)? {
            PageRead::Item { item, .. } => {
                let title_changed =
                    index.titles.get(full_name).map(String::as_str) != Some(item.title.as_str());
                if title_changed {
                    index
                        .titles
                        .insert(full_name.to_owned(), item.title.clone());
                }
                index.persist(self.cache, title_changed);
                Ok(Some(item))
            }
            PageRead::Hidden { .. } | PageRead::Missing => Ok(None),
            PageRead::Skipped(err) | PageRead::TransportError(err) => Err(err),
        }
    }

    /// A page the wiki no longer has, as a tombstone.
    #[must_use]
    pub fn gone(&self, full_name: &str) -> SyncItem {
        SyncItem {
            entity: EntityRef::new(self.source_id, full_name),
            kind: PAGE_KIND.to_owned(),
            title: fallback_title(full_name),
            body_text: String::new(),
            author: None,
            updated_at: None,
            payload: Value::Null,
            web_url: None,
            deleted: true,
        }
    }

    /// The sync from `cursor`.
    ///
    /// # Errors
    ///
    /// An auth error, repeated consecutive transport failures, a listing's
    /// fault, or the sink's fault, as it came.
    pub fn sync<O: Output>(
        &self,
        cursor: Option<&str>,
        sink: &mut O,
    ) -> Result<Cursor, SourceError> {
        let budget = self.max_pages_per_run.max(1);

        let (position, upgraded_v4) = match Position::parse(cursor) {
            CursorState::FullSync => return self.full_sync(budget, sink),
            CursorState::Current(pos) => (pos, false),
            CursorState::UpgradedV4(pos) => (pos, true),
        };

        if !position.pending.is_empty() {
            return self.resume_pending(position, budget, sink);
        }

        self.incremental_sync(cursor, position, upgraded_v4, budget, sink)
    }

    /// Full walk from the top, checkpointing into `Position::pending` when the
    /// wiki has more pages than `budget`.
    fn full_sync<O: Output>(&self, budget: usize, sink: &mut O) -> Result<Cursor, SourceError> {
        // The position is taken before the walk, so an edit made while it runs
        // is picked up by the next sync rather than lost.
        let since = self.client.newest_modification()?.unwrap_or(0);
        let pre_walk_mods = if since > 0 {
            self.collect_modifications(overlap_floor(since), Some(since))?
        } else {
            BTreeMap::new()
        };

        let index = self.index()?;
        let all_names: Vec<String> = index.titles.keys().cloned().collect();
        let take = all_names.len().min(budget);
        let batch = &all_names[..take];
        let pending = all_names[take..].to_vec();

        let mut state = WalkState {
            pages: BTreeSet::new(),
            hidden: BTreeSet::new(),
            seen: BTreeMap::new(),
            since,
            skipped: Vec::new(),
            changed_state: false,
        };
        self.walk_batch(
            &index,
            batch,
            WalkMode::Full {
                pre_walk_mods: &pre_walk_mods,
            },
            &mut state,
            sink,
        )?;
        index.persist(self.cache, false);

        if !state.skipped.is_empty() {
            sink.left_out(&format_left_out(&state.skipped));
        }

        let completed_cleanly = pending.is_empty() && state.skipped.is_empty();
        if completed_cleanly {
            sink.walked_whole(PAGE_KIND);
        }

        let full_walk = !pending.is_empty();
        let skipped_in_walk = full_walk && !state.skipped.is_empty();
        Ok(Position {
            v: Position::VERSION,
            since: state.since,
            seen: prune_seen(state.seen, state.since),
            pages: state.pages,
            pending,
            hidden: state.hidden,
            full_walk,
            skipped_in_walk,
        }
        .encode())
    }

    /// Continue draining `position.pending` from a checkpointed run.
    fn resume_pending<O: Output>(
        &self,
        position: Position,
        budget: usize,
        sink: &mut O,
    ) -> Result<Cursor, SourceError> {
        let mut index = Index::from_cache(self.cache);
        if index.titles.is_empty() {
            index = self.index()?;
        }

        let take = position.pending.len().min(budget);
        let batch = &position.pending[..take];
        let remaining = position.pending[take..].to_vec();

        let mut state = WalkState {
            pages: position.pages,
            hidden: position.hidden,
            seen: position.seen,
            since: position.since,
            skipped: Vec::new(),
            changed_state: false,
        };
        self.walk_batch(
            &index,
            batch,
            WalkMode::Resume {
                full_walk: position.full_walk,
            },
            &mut state,
            sink,
        )?;
        index.persist(self.cache, false);

        if !state.skipped.is_empty() {
            sink.left_out(&format_left_out(&state.skipped));
        }

        // Do not call `walked_whole` here: earlier batches were emitted in
        // prior runs, so a host sweep would tombstone those earlier pages.
        // Deletions are reconciled explicitly on the next incremental run once
        // `pending` is empty.
        let still_full_walk = position.full_walk && !remaining.is_empty();
        let skipped_in_walk =
            still_full_walk && (position.skipped_in_walk || !state.skipped.is_empty());
        Ok(Position {
            v: Position::VERSION,
            since: state.since,
            seen: prune_seen(state.seen, state.since),
            pages: state.pages,
            pending: remaining,
            hidden: state.hidden,
            full_walk: still_full_walk,
            skipped_in_walk,
        }
        .encode())
    }

    /// Steady-state incremental sync with overlap cushion, `seen`
    /// deduplication, newly-appeared page detection, deletion reconciliation
    /// and per-run budgeting.
    fn incremental_sync<O: Output>(
        &self,
        raw_cursor: Option<&str>,
        position: Position,
        upgraded_v4: bool,
        budget: usize,
        sink: &mut O,
    ) -> Result<Cursor, SourceError> {
        let window_start = overlap_floor(position.since);
        let mod_by_page = self.collect_modifications(window_start, None)?;

        let mut changed: Vec<String> = Vec::new();
        let mut changed_set: BTreeSet<String> = BTreeSet::new();
        for (full, &ts) in &mod_by_page {
            let already_seen = position
                .seen
                .get(full)
                .copied()
                .is_some_and(|prev| ts <= prev);
            if !already_seen && changed_set.insert(full.clone()) {
                changed.push(full.clone());
            }
        }

        // XWiki lists no deletions, so we list the configured spaces. Reuse
        // that same listing to also catch newly-appeared / moved-in pages
        // whose `modified` timestamp predates `window_start`.
        let index = self.index()?;
        for full in index.titles.keys() {
            if !position.pages.contains(full)
                && !position.hidden.contains(full)
                && changed_set.insert(full.clone())
            {
                changed.push(full.clone());
            }
        }

        let deleted: Vec<String> = position
            .pages
            .iter()
            .filter(|name| !index.titles.contains_key(*name) && !changed_set.contains(*name))
            .cloned()
            .collect();

        if changed.is_empty() && deleted.is_empty() {
            sink.walked(0, Some(0), "pages");
            if upgraded_v4 {
                let mut upgraded = position;
                upgraded.seen = prune_seen(upgraded.seen, upgraded.since);
                return Ok(upgraded.encode());
            }
            return Ok(raw_cursor.unwrap_or_default().to_owned());
        }

        let take = changed.len().min(budget);
        let batch = &changed[..take];
        let pending = changed[take..].to_vec();

        let mut state = WalkState {
            pages: position.pages,
            hidden: position.hidden,
            seen: position.seen,
            since: position.since,
            skipped: Vec::new(),
            changed_state: false,
        };
        if !batch.is_empty() {
            self.walk_batch(
                &index,
                batch,
                WalkMode::Incremental {
                    mod_by_page: &mod_by_page,
                },
                &mut state,
                sink,
            )?;
        }
        index.persist(self.cache, false);

        // Only emit deletion tombstones once `pending` is empty and no page
        // failed to read in this run.
        if pending.is_empty() && state.skipped.is_empty() {
            for name in deleted {
                sink.item(self.gone(&name))?;
                state.pages.remove(&name);
                state.seen.remove(&name);
                state.changed_state = true;
            }
            state.hidden.retain(|name| index.titles.contains_key(name));
        }

        if !state.skipped.is_empty() {
            sink.left_out(&format_left_out(&state.skipped));
        }

        if !state.changed_state && pending.is_empty() && !upgraded_v4 {
            return Ok(raw_cursor.unwrap_or_default().to_owned());
        }

        Ok(Position {
            v: Position::VERSION,
            since: state.since,
            seen: prune_seen(state.seen, state.since),
            pages: state.pages,
            pending,
            hidden: state.hidden,
            full_walk: false,
            skipped_in_walk: false,
        }
        .encode())
    }

    /// Collect in-scope modifications since `window_start`, keeping the newest
    /// timestamp per page (and optionally ignoring timestamps past `ceiling`).
    fn collect_modifications(
        &self,
        window_start: i64,
        ceiling: Option<i64>,
    ) -> Result<BTreeMap<String, i64>, SourceError> {
        let mut by_page: BTreeMap<String, i64> = BTreeMap::new();
        for change in self.client.modifications(window_start)? {
            if ceiling.is_some_and(|cap| change.modified > cap) {
                continue;
            }
            let full = page::local(&change.page_id).to_owned();
            if self.in_scope(&full) {
                by_page
                    .entry(full)
                    .and_modify(|ts| *ts = (*ts).max(change.modified))
                    .or_insert(change.modified);
            }
        }
        Ok(by_page)
    }

    /// Walk one bounded batch of page names, reporting progress and handling
    /// per-page failures without aborting the entire sync.
    fn walk_batch<O: Output>(
        &self,
        index: &Index,
        batch: &[String],
        mode: WalkMode<'_>,
        state: &mut WalkState,
        sink: &mut O,
    ) -> Result<(), SourceError> {
        let total = batch.len() as u64;
        let mut consecutive_transport = 0usize;
        let tombstone_missing = match mode {
            WalkMode::Full { .. } => false,
            WalkMode::Resume { full_walk } => !full_walk,
            WalkMode::Incremental { .. } => true,
        };

        for (done, full_name) in batch.iter().enumerate() {
            sink.walked(done as u64, Some(total), "pages");
            match self.read_page(index, full_name)? {
                PageRead::Item { item, modified } => {
                    consecutive_transport = 0;
                    sink.item(item)?;
                    state.pages.insert(full_name.clone());
                    state.hidden.remove(full_name);
                    state.changed_state = true;
                    match mode {
                        WalkMode::Full { pre_walk_mods } => {
                            let floor = overlap_floor(state.since);
                            if let Some(&mod_ts) = pre_walk_mods.get(full_name) {
                                record_seen(&mut state.seen, full_name, mod_ts);
                            } else if let Some(m) = modified
                                && m >= floor
                                && m <= state.since
                            {
                                record_seen(&mut state.seen, full_name, m);
                            }
                        }
                        WalkMode::Resume { .. } => {
                            let floor = overlap_floor(state.since);
                            if let Some(m) = modified
                                && m >= floor
                                && m <= state.since
                            {
                                record_seen(&mut state.seen, full_name, m);
                            }
                        }
                        WalkMode::Incremental { mod_by_page } => {
                            if let Some(&mod_ts) = mod_by_page.get(full_name) {
                                state.since = state.since.max(mod_ts);
                                record_seen(&mut state.seen, full_name, mod_ts);
                            } else if let Some(m) = modified
                                && m >= overlap_floor(state.since)
                            {
                                record_seen(&mut state.seen, full_name, m);
                            }
                        }
                    }
                }
                PageRead::Hidden { modified } => {
                    consecutive_transport = 0;
                    if state.hidden.insert(full_name.clone()) {
                        state.changed_state = true;
                    }
                    if state.pages.remove(full_name) {
                        state.changed_state = true;
                        if tombstone_missing {
                            sink.item(self.gone(full_name))?;
                        }
                    }
                    match mode {
                        WalkMode::Full { pre_walk_mods } => {
                            let floor = overlap_floor(state.since);
                            if let Some(&mod_ts) = pre_walk_mods.get(full_name) {
                                record_seen(&mut state.seen, full_name, mod_ts);
                            } else if let Some(m) = modified
                                && m >= floor
                                && m <= state.since
                            {
                                record_seen(&mut state.seen, full_name, m);
                            }
                        }
                        WalkMode::Resume { .. } => {
                            let floor = overlap_floor(state.since);
                            if let Some(m) = modified
                                && m >= floor
                                && m <= state.since
                            {
                                record_seen(&mut state.seen, full_name, m);
                            }
                        }
                        WalkMode::Incremental { mod_by_page } => {
                            if let Some(&mod_ts) = mod_by_page.get(full_name) {
                                state.since = state.since.max(mod_ts);
                                record_seen(&mut state.seen, full_name, mod_ts);
                                state.changed_state = true;
                            }
                        }
                    }
                }
                PageRead::Missing => {
                    consecutive_transport = 0;
                    if state.hidden.remove(full_name) {
                        state.changed_state = true;
                    }
                    if state.seen.remove(full_name).is_some() {
                        state.changed_state = true;
                    }
                    if state.pages.remove(full_name) {
                        state.changed_state = true;
                        if tombstone_missing {
                            sink.item(self.gone(full_name))?;
                        }
                    }
                    if let WalkMode::Incremental { mod_by_page } = mode
                        && let Some(&mod_ts) = mod_by_page.get(full_name)
                    {
                        state.since = state.since.max(mod_ts);
                        state.changed_state = true;
                    }
                }
                PageRead::Skipped(err) => {
                    consecutive_transport = 0;
                    log_warn(&format!("xwiki: skipping {full_name}: {err}"));
                    state
                        .skipped
                        .push((full_name.clone(), flatten_reason(&err)));
                }
                PageRead::TransportError(err) => {
                    consecutive_transport += 1;
                    if consecutive_transport >= MAX_CONSECUTIVE_TRANSPORT_ERRORS {
                        return Err(err);
                    }
                    log_warn(&format!(
                        "xwiki: skipping {full_name} after transport error: {err}"
                    ));
                    state
                        .skipped
                        .push((full_name.clone(), flatten_reason(&err)));
                }
            }
        }
        sink.walked(total, Some(total), "pages");
        Ok(())
    }
}

/// Auth and guest-downgrade faults remain fatal immediately so an expired
/// credential never mirrors a partial wiki or drops pages. Per-page `403`
/// (`Unauthorized { status: Some(403) }`) is treated as a restricted page.
fn is_auth_error(err: &SourceError) -> bool {
    matches!(
        err,
        SourceError::Unauthorized {
            status: Some(401) | None
        }
    )
}

fn overlap_floor(since: i64) -> i64 {
    since.saturating_sub(OVERLAP_MS).max(0)
}

fn record_seen(seen: &mut BTreeMap<String, i64>, full_name: &str, modified: i64) {
    seen.entry(full_name.to_owned())
        .and_modify(|prev| *prev = (*prev).max(modified))
        .or_insert(modified);
}

fn prune_seen(seen: BTreeMap<String, i64>, since: i64) -> BTreeMap<String, i64> {
    let floor = overlap_floor(since);
    let mut entries: Vec<(String, i64)> = seen.into_iter().filter(|(_, ts)| *ts >= floor).collect();
    if entries.len() > MAX_SEEN {
        entries.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        entries.truncate(MAX_SEEN);
    }
    entries.into_iter().collect()
}

fn flatten_reason(err: &SourceError) -> String {
    let text = match err {
        SourceError::Unauthorized { status: Some(403) } => "HTTP 403 Forbidden".to_owned(),
        other => other.to_string(),
    };
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn format_left_out(skipped: &[(String, String)]) -> String {
    const NAMED: usize = 3;
    match skipped {
        [] => String::new(),
        [(page, reason)] => format!("skipped 1 page ({page}: {reason})"),
        many => {
            let mut line = format!(
                "skipped {} pages ({}",
                many.len(),
                many.iter()
                    .take(NAMED)
                    .map(|(page, _)| page.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            );
            if many.len() > NAMED {
                line.push_str(&format!("; and {} more", many.len() - NAMED));
            }
            line.push(')');
            line
        }
    }
}

#[cfg(target_arch = "wasm32")]
fn log_warn(message: &str) {
    knobas_adapter_sdk::log::log(knobas_adapter_sdk::log::Level::Warn, message);
}

#[cfg(not(target_arch = "wasm32"))]
fn log_warn(_message: &str) {}

/// A page's title when XWiki gives none: its name, or its space's for a
/// space home page.
#[must_use]
pub fn fallback_title(full_name: &str) -> String {
    let (spaces, name) = page::split(full_name);
    if name == "WebHome" {
        spaces.last().cloned().unwrap_or(name)
    } else {
        name
    }
}

/// One reference segment with `.` and `\` escaped.
fn escape(segment: &str) -> String {
    segment.replace('\\', "\\\\").replace('.', "\\.")
}

fn join(segments: &[String]) -> String {
    segments
        .iter()
        .map(|s| escape(s))
        .collect::<Vec<_>>()
        .join(".")
}

/// The page a rendered `/bin/view/…` address names, by full name.
#[must_use]
pub fn from_href(href: &str) -> Option<String> {
    let at = href.find("/bin/view/")?;
    let path = &href[at + "/bin/view/".len()..];
    let path = path.split(['?', '#']).next().unwrap_or_default();
    let mut segments: Vec<String> = path.split('/').map(decode).collect();
    let name = match segments.last().map(String::as_str) {
        Some("") => {
            segments.pop();
            "WebHome".to_owned()
        }
        _ => segments.pop()?,
    };
    if segments.is_empty() {
        return None;
    }
    Some(format!("{}.{}", join(&segments), escape(&name)))
}

/// Percent-decoding of one path segment.
fn decode(segment: &str) -> String {
    let bytes = segment.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && let Some(hex) = segment.get(i + 1..i + 3)
            && let Ok(byte) = u8::from_str_radix(hex, 16)
        {
            out.push(byte);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Every page reference a rendered page names, in the spellings the
/// projection looks them up by ([`candidates`]).
fn references(nodes: &[Node], found: &mut dyn FnMut(&str)) {
    for node in nodes {
        if matches!(node.name(), Some("xw:link" | "xw:macro")) {
            for candidate in candidates(node) {
                found(&candidate);
            }
        }
        references(node.children(), found);
    }
}

/// The full names a link or an include may name, most certain first: what
/// XWiki resolved it to (the rendered address, an include's source), then
/// the reference as written.
#[must_use]
pub fn candidates(node: &Node) -> Vec<String> {
    let attr = |n: &Node, key: &str| n.attr(key).map(html::decode_entities);
    let mut out = Vec::new();
    match node.name() {
        Some("xw:link") => {
            if let Some(href) = first(node.children(), "a").and_then(|a| attr(a, "href"))
                && let Some(full) = from_href(&href)
            {
                out.push(full);
            }
            if let Some(reference) = attr(node, "ref") {
                out.push(page::local(&reference).to_owned());
            }
        }
        Some("xw:macro") => {
            let name = attr(node, "name").unwrap_or_default();
            if name != "include" && name != "display" {
                return out;
            }
            if let Some(source) = with_attr(node.children(), "data-xwiki-source") {
                out.push(page::local(&source).to_owned());
            }
            let params = attr(node, "params").unwrap_or_default();
            if let Some(reference) = crate::annotated::param(&params, "reference")
                .or_else(|| crate::annotated::param(&params, "page"))
            {
                out.push(page::local(&reference).to_owned());
            }
        }
        _ => {}
    }
    let with_home: Vec<String> = out.iter().map(|r| format!("{r}.WebHome")).collect();
    out.extend(with_home);
    out
}

fn first<'a>(nodes: &'a [Node], name: &str) -> Option<&'a Node> {
    nodes.iter().find_map(|n| {
        if n.name() == Some(name) {
            Some(n)
        } else {
            first(n.children(), name)
        }
    })
}

fn with_attr(nodes: &[Node], key: &str) -> Option<String> {
    nodes.iter().find_map(|n| {
        n.attr(key)
            .map(html::decode_entities)
            .or_else(|| with_attr(n.children(), key))
    })
}

/// The users the rendered page mentions.
fn mentions(nodes: &[Node], users: &mut Vec<String>) {
    for node in nodes {
        if node.name() == Some("xw:macro")
            && node.attr("name") == Some("mention")
            && let Some(params) = node.attr("params").map(html::decode_entities)
            && let Some(reference) = crate::annotated::param(&params, "reference")
        {
            users.push(reference);
        }
        mentions(node.children(), users);
    }
}

/// The logins of the users `references` names, first mention first, each
/// once: how the payload spells a mention, as the configured username is
/// spelled (`XWiki.MaraLindqvist` → `MaraLindqvist`).
fn logins(references: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for login in references.iter().map(|r| page::account(r)) {
        if !login.is_empty() && !out.contains(&login) {
            out.push(login);
        }
    }
    out
}

/// The users an XWiki 2.1 source mentions.
fn mentions_in_source(source: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = source;
    while let Some(at) = rest.find("{{mention") {
        let tail = &rest[at + "{{mention".len()..];
        let end = tail.find("}}").unwrap_or(tail.len());
        if let Some(reference) =
            crate::annotated::param(tail[..end].trim_end_matches('/'), "reference")
        {
            out.push(reference);
        }
        rest = &tail[end..];
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct MemCache(RefCell<BTreeMap<String, String>>);

    impl cache::Store for MemCache {
        fn get_text(&self, key: &str) -> Option<String> {
            self.0.borrow().get(key).cloned()
        }

        fn set_text(&self, key: &str, value: &str) -> Result<(), String> {
            self.0.borrow_mut().insert(key.to_owned(), value.to_owned());
            Ok(())
        }

        fn remove(&self, key: &str) {
            self.0.borrow_mut().remove(key);
        }
    }

    #[derive(Default)]
    struct TestSink {
        items: Vec<SyncItem>,
        walked_whole: Vec<String>,
        left_out: Vec<String>,
        walked: Vec<(u64, Option<u64>, String)>,
    }

    impl Output for TestSink {
        fn item(&mut self, item: SyncItem) -> Result<(), SourceError> {
            self.items.push(item);
            Ok(())
        }

        fn walked(&mut self, done: u64, of: Option<u64>, unit: &str) {
            self.walked.push((done, of, unit.to_owned()));
        }

        fn walked_whole(&mut self, kind: &str) {
            self.walked_whole.push(kind.to_owned());
        }

        fn left_out(&mut self, why: &str) {
            self.left_out.push(why.to_owned());
        }
    }

    #[derive(Clone)]
    enum FaultSpec {
        None,
        Status403,
        Status401,
        Status500,
        Unreachable,
    }

    impl FaultSpec {
        fn err(&self) -> Option<SourceError> {
            match self {
                Self::None => None,
                Self::Status403 => Some(SourceError::Unauthorized { status: Some(403) }),
                Self::Status401 => Some(SourceError::Unauthorized { status: Some(401) }),
                Self::Status500 => Some(SourceError::Protocol {
                    status: Some(500),
                    message: "HTTP 500 Internal Server Error".into(),
                }),
                Self::Unreachable => Some(SourceError::Unreachable("timeout".into())),
            }
        }
    }

    #[derive(Clone)]
    struct FakePage {
        title: String,
        content: String,
        modified: i64,
        modifier: String,
        hidden: bool,
        rendered: Option<String>,
        comments: Vec<page::Comment>,
        tags: Vec<String>,
        page_fault: FaultSpec,
        render_fault: FaultSpec,
        comments_fault: FaultSpec,
        tags_fault: FaultSpec,
    }

    impl FakePage {
        fn simple(title: &str, modified: i64) -> Self {
            Self {
                title: title.to_owned(),
                content: format!("= {title} =\nBody."),
                modified,
                modifier: "xwiki:XWiki.MaraLindqvist".to_owned(),
                hidden: false,
                rendered: Some(format!("<p>{title}</p>")),
                comments: Vec::new(),
                tags: vec!["docs".to_owned()],
                page_fault: FaultSpec::None,
                render_fault: FaultSpec::None,
                comments_fault: FaultSpec::None,
                tags_fault: FaultSpec::None,
            }
        }
    }

    #[derive(Default)]
    struct FakeWiki {
        pages: BTreeMap<String, FakePage>,
        modifications: Vec<Modification>,
        users: BTreeMap<String, Option<String>>,
        user_faults: BTreeMap<String, FaultSpec>,
        pages_calls: Cell<usize>,
        page_calls: RefCell<Vec<String>>,
        user_calls: RefCell<Vec<String>>,
    }

    impl FakeWiki {
        fn add_page(&mut self, full_name: &str, page: FakePage) {
            self.modifications.push(Modification {
                page_id: format!("xwiki:{full_name}"),
                modified: page.modified,
            });
            self.pages.insert(full_name.to_owned(), page);
        }

        fn add_page_without_mod(&mut self, full_name: &str, page: FakePage) {
            self.pages.insert(full_name.to_owned(), page);
        }
    }

    impl Wiki for FakeWiki {
        fn origin(&self) -> String {
            "http://wiki.example".to_owned()
        }

        fn pages(&self, space: Option<&str>) -> Result<Vec<Summary>, SourceError> {
            self.pages_calls.set(self.pages_calls.get() + 1);
            Ok(self
                .pages
                .iter()
                .filter(|(name, _)| space.is_none_or(|s| name.starts_with(s)))
                .map(|(name, page)| Summary {
                    full_name: name.clone(),
                    title: Some(page.title.clone()),
                })
                .collect())
        }

        fn modifications(&self, since: i64) -> Result<Vec<Modification>, SourceError> {
            let mut out: Vec<Modification> = self
                .modifications
                .iter()
                .filter(|m| m.modified >= since)
                .cloned()
                .collect();
            out.sort_by_key(|a| std::cmp::Reverse(a.modified));
            Ok(out)
        }

        fn newest_modification(&self) -> Result<Option<i64>, SourceError> {
            Ok(self.modifications.iter().map(|m| m.modified).max())
        }

        fn page(&self, full_name: &str) -> Result<Option<Value>, SourceError> {
            self.page_calls.borrow_mut().push(full_name.to_owned());
            let Some(p) = self.pages.get(full_name) else {
                return Ok(None);
            };
            if let Some(err) = p.page_fault.err() {
                return Err(err);
            }
            Ok(Some(serde_json::json!({
                "fullName": full_name,
                "title": p.title,
                "content": p.content,
                "majorVersion": 1,
                "modified": p.modified,
                "modifier": p.modifier,
                "creator": p.modifier,
                "hidden": p.hidden,
                "xwikiAbsoluteUrl": format!("http://wiki.example/xwiki/bin/view/{full_name}"),
            })))
        }

        fn comments(&self, full_name: &str) -> Result<Vec<page::Comment>, SourceError> {
            let Some(p) = self.pages.get(full_name) else {
                return Ok(Vec::new());
            };
            if let Some(err) = p.comments_fault.err() {
                return Err(err);
            }
            Ok(p.comments.clone())
        }

        fn tags(&self, full_name: &str) -> Result<Vec<String>, SourceError> {
            let Some(p) = self.pages.get(full_name) else {
                return Ok(Vec::new());
            };
            if let Some(err) = p.tags_fault.err() {
                return Err(err);
            }
            Ok(p.tags.clone())
        }

        fn render(&self, full_name: &str) -> Result<Option<String>, SourceError> {
            let Some(p) = self.pages.get(full_name) else {
                return Ok(None);
            };
            if let Some(err) = p.render_fault.err() {
                return Err(err);
            }
            Ok(p.rendered.clone())
        }

        fn user_name(&self, reference: &str) -> Result<Option<String>, SourceError> {
            let local = page::local(reference).to_owned();
            self.user_calls.borrow_mut().push(local.clone());
            if let Some(err) = self.user_faults.get(&local).and_then(FaultSpec::err) {
                return Err(err);
            }
            Ok(self.users.get(&local).cloned().flatten())
        }
    }

    fn make_budget_run<'a>(
        wiki: &'a FakeWiki,
        spaces: &'a [String],
        cache: &'a MemCache,
        max_pages_per_run: usize,
    ) -> Run<'a, FakeWiki> {
        Run {
            client: wiki,
            source_id: "tidewiki",
            spaces,
            cache,
            max_pages_per_run,
        }
    }

    fn make_run<'a>(
        wiki: &'a FakeWiki,
        spaces: &'a [String],
        cache: &'a MemCache,
    ) -> Run<'a, FakeWiki> {
        make_budget_run(wiki, spaces, cache, MAX_PAGES_PER_RUN)
    }

    #[test]
    fn a_mention_is_spelled_as_the_login_once_in_the_order_written() {
        let refs = [
            "xwiki:XWiki.MaraLindqvist".to_owned(),
            "XWiki.JonasBecker".to_owned(),
            "XWiki.MaraLindqvist".to_owned(),
        ];
        assert_eq!(logins(&refs), ["MaraLindqvist", "JonasBecker"]);
        let source = r#"Ping {{mention reference="XWiki.MaraLindqvist" style="FULL_NAME" anchor="a"/}} now."#;
        assert_eq!(logins(&mentions_in_source(source)), ["MaraLindqvist"]);
    }

    #[test]
    fn a_rendered_address_names_its_page() {
        assert_eq!(
            from_href("/xwiki/bin/view/Tidewater/Engineering/OnCallHandbook/").as_deref(),
            Some("Tidewater.Engineering.OnCallHandbook.WebHome")
        );
        assert_eq!(
            from_href("http://w/xwiki/bin/view/Tidewater/Showcase/Tables/#HRow").as_deref(),
            Some("Tidewater.Showcase.Tables.WebHome")
        );
        assert_eq!(
            from_href(
                "/xwiki/bin/view/Tidewater/Engineering/StandupProtocols/DailyProtocol20260821"
            )
            .as_deref(),
            Some("Tidewater.Engineering.StandupProtocols.DailyProtocol20260821")
        );
        assert_eq!(
            from_href("/xwiki/bin/view/A%2EB/").as_deref(),
            Some(r"A\.B.WebHome")
        );
        assert_eq!(from_href("/xwiki/bin/download/A/B/x.png"), None);
    }

    #[test]
    fn the_showcase_names_the_pages_it_links_and_includes() {
        let html = include_str!("../testdata/showcase.html");
        let nodes = html::parse(&crate::annotated::elements(html));
        let mut found = Vec::new();
        references(&nodes, &mut |c| found.push(c.to_owned()));
        assert!(found.contains(&"Tidewater.Engineering.SEPAPayoutRetryDesign.WebHome".to_owned()));
        assert!(found.contains(&"Outside.WebHome".to_owned()));
        let macros = include_str!("../testdata/macros.html");
        let nodes = html::parse(&crate::annotated::elements(macros));
        let mut found = Vec::new();
        references(&nodes, &mut |c| found.push(c.to_owned()));
        assert!(found.contains(&"Tidewater.Showcase.IncludedSnippet.WebHome".to_owned()));
        let mut users = Vec::new();
        mentions(&nodes, &mut users);
        assert_eq!(users, ["XWiki.MaraLindqvist"]);
        assert_eq!(logins(&users), ["MaraLindqvist"]);
    }

    #[test]
    fn a_cursor_round_trips_upgrades_v4_and_foreign_ones_are_full_sync() {
        let pos = Position {
            v: Position::VERSION,
            since: 1_787_400_300_000,
            seen: BTreeMap::from([("A.WebHome".to_owned(), 1_787_400_300_000)]),
            pages: BTreeSet::from(["A.WebHome".to_owned()]),
            pending: Vec::new(),
            hidden: BTreeSet::new(),
            full_walk: false,
            skipped_in_walk: false,
        };
        let encoded = pos.encode();
        assert_eq!(Position::read(&encoded), Some(pos.clone()));
        assert_eq!(Position::parse(Some(&encoded)), CursorState::Current(pos));

        let v4 = r#"{"v":4,"since":1787400300000,"pages":["A.WebHome"]}"#;
        assert!(matches!(
            Position::parse(Some(v4)),
            CursorState::UpgradedV4(ref p) if p.v == 5 && p.since == 1_787_400_300_000 && p.pages.contains("A.WebHome")
        ));

        for legacy in [
            "5",
            r#"{"v":1,"since":1}"#,
            r#"{"v":2,"since":1,"pages":["A.WebHome"]}"#,
            r#"{"v":3,"since":1,"pages":["A.WebHome"]}"#,
        ] {
            assert_eq!(Position::parse(Some(legacy)), CursorState::FullSync);
        }
    }

    #[test]
    fn a_comment_names_its_mentions() {
        assert_eq!(
            mentions_in_source(
                "{{mention reference=\"XWiki.MaraLindqvist\" style=\"FULL_NAME\"/}} hi"
            ),
            ["XWiki.MaraLindqvist"]
        );
    }

    #[test]
    fn per_page_403_and_subcall_500_degrade_cleanly_while_401_is_fatal() {
        let mut wiki = FakeWiki::default();
        wiki.users.insert(
            "XWiki.MaraLindqvist".to_owned(),
            Some("Mara Lindqvist".to_owned()),
        );
        // Good page whose render, comments & user lookup fail with 500 -> degrades cleanly.
        let mut degraded = FakePage::simple("Degraded", 1_000_000);
        degraded.modifier = "xwiki:XWiki.FlakyUser".to_owned();
        degraded.render_fault = FaultSpec::Status500;
        degraded.comments_fault = FaultSpec::Status500;
        wiki.user_faults
            .insert("XWiki.FlakyUser".to_owned(), FaultSpec::Status500);
        wiki.add_page("Tidewater.Degraded.WebHome", degraded);

        // Restricted page returning 403 on page() -> skipped, never blocks sync, withholds walked_whole.
        let mut restricted = FakePage::simple("Restricted", 1_000_000);
        restricted.page_fault = FaultSpec::Status403;
        wiki.add_page("Tidewater.Restricted.WebHome", restricted);

        // Normal page.
        wiki.add_page(
            "Tidewater.Good.WebHome",
            FakePage::simple("Good", 1_000_000),
        );

        let spaces = vec!["Tidewater".to_owned()];
        let cache = MemCache::default();
        let mut sink = TestSink::default();
        let cursor = make_run(&wiki, &spaces, &cache)
            .sync(None, &mut sink)
            .expect("sync should complete despite 403 page and 500 sub-calls");

        let keys: Vec<&str> = sink.items.iter().map(|i| i.entity.key.as_str()).collect();
        assert_eq!(
            keys,
            vec!["Tidewater.Degraded.WebHome", "Tidewater.Good.WebHome"]
        );
        let degraded_extra = page::extra(&sink.items[0].payload);
        assert_eq!(degraded_extra.html, None, "500 render falls back to source");
        assert!(
            degraded_extra.comments.is_empty(),
            "500 comments degrades to empty"
        );
        assert_eq!(
            degraded_extra.editor.as_deref(),
            Some("FlakyUser"),
            "500 user lookup falls back to login without failing page"
        );
        assert!(
            !cache::load_users(&cache).contains_key("XWiki.FlakyUser"),
            "transient user lookup error must not be cached"
        );
        assert!(
            !sink.walked.is_empty(),
            "walked progress readings should be emitted"
        );
        assert!(
            sink.walked_whole.is_empty(),
            "walked_whole must be withheld when a page was skipped"
        );
        assert_eq!(sink.left_out.len(), 1);
        assert!(sink.left_out[0].contains("Tidewater.Restricted.WebHome"));

        // Incremental sync where a previously-synced page now returns 403: must NOT tombstone it.
        wiki.pages
            .get_mut("Tidewater.Good.WebHome")
            .unwrap()
            .page_fault = FaultSpec::Status403;
        wiki.modifications.push(Modification {
            page_id: "xwiki:Tidewater.Good.WebHome".to_owned(),
            modified: 2_000_000,
        });
        let mut inc_sink = TestSink::default();
        let next_cursor = make_run(&wiki, &spaces, &cache)
            .sync(Some(&cursor), &mut inc_sink)
            .expect("incremental sync tolerates 403 on modified page");
        assert!(
            inc_sink.items.iter().all(|i| !i.deleted),
            "skipped page must never be tombstoned"
        );
        let pos = Position::read(&next_cursor).expect("v5 cursor");
        assert!(
            pos.pages.contains("Tidewater.Good.WebHome"),
            "skipped page remains tracked in position.pages"
        );

        // 401 on any page remains fatal immediately.
        wiki.pages
            .get_mut("Tidewater.Good.WebHome")
            .unwrap()
            .page_fault = FaultSpec::Status401;
        let err = make_run(&wiki, &spaces, &cache)
            .sync(Some(&next_cursor), &mut TestSink::default())
            .expect_err("401 must abort sync immediately");
        assert!(matches!(
            err,
            SourceError::Unauthorized { status: Some(401) }
        ));
    }

    #[test]
    fn consecutive_transport_errors_abort_sync() {
        let mut wiki = FakeWiki::default();
        for i in 0..MAX_CONSECUTIVE_TRANSPORT_ERRORS {
            let mut p = FakePage::simple(&format!("P{i}"), 1_000_000);
            p.page_fault = FaultSpec::Unreachable;
            wiki.add_page(&format!("Tidewater.P{i}.WebHome"), p);
        }
        let spaces = vec!["Tidewater".to_owned()];
        let cache = MemCache::default();
        let err = make_run(&wiki, &spaces, &cache)
            .sync(None, &mut TestSink::default())
            .expect_err("consecutive transport failures must abort");
        assert!(matches!(err, SourceError::Unreachable(_)));
    }

    #[test]
    fn newly_appeared_page_with_old_timestamp_is_picked_up_on_incremental_sync() {
        let mut wiki = FakeWiki::default();
        wiki.add_page(
            "Tidewater.WebHome",
            FakePage::simple("Tidewater", 1_000_000),
        );
        let spaces = vec!["Tidewater".to_owned()];
        let cache = MemCache::default();

        let mut sink = TestSink::default();
        let cursor = make_run(&wiki, &spaces, &cache)
            .sync(None, &mut sink)
            .unwrap();
        assert_eq!(sink.walked_whole, vec![PAGE_KIND]);

        // Page moved/imported into Tidewater with an old timestamp (not in /modifications window).
        wiki.add_page_without_mod(
            "Tidewater.MovedIn.WebHome",
            FakePage::simple("Moved In", 500_000),
        );

        let mut inc_sink = TestSink::default();
        let cursor2 = make_run(&wiki, &spaces, &cache)
            .sync(Some(&cursor), &mut inc_sink)
            .unwrap();
        let keys: Vec<&str> = inc_sink
            .items
            .iter()
            .map(|i| i.entity.key.as_str())
            .collect();
        assert_eq!(keys, vec!["Tidewater.MovedIn.WebHome"]);

        // Subsequent idle sync emits nothing and returns the cursor unchanged.
        let mut idle_sink = TestSink::default();
        let cursor3 = make_run(&wiki, &spaces, &cache)
            .sync(Some(&cursor2), &mut idle_sink)
            .unwrap();
        assert!(idle_sink.items.is_empty());
        assert_eq!(cursor3, cursor2);
    }

    #[test]
    fn watermark_overlap_catches_same_ms_and_skewed_edits_without_refetching_seen_pages() {
        let mut wiki = FakeWiki::default();
        wiki.add_page("Tidewater.A.WebHome", FakePage::simple("A", 1_000_000));
        wiki.add_page("Tidewater.B.WebHome", FakePage::simple("B", 900_000));
        let spaces = vec!["Tidewater".to_owned()];
        let cache = MemCache::default();

        let cursor = make_run(&wiki, &spaces, &cache)
            .sync(None, &mut TestSink::default())
            .unwrap();

        // Idle sync immediately after full sync: A is in the overlap window,
        // already recorded in `seen`, so ZERO pages are re-fetched.
        wiki.page_calls.borrow_mut().clear();
        let mut idle_sink = TestSink::default();
        let idle_cursor = make_run(&wiki, &spaces, &cache)
            .sync(Some(&cursor), &mut idle_sink)
            .unwrap();
        assert!(idle_sink.items.is_empty());
        assert!(wiki.page_calls.borrow().is_empty());
        assert_eq!(idle_cursor, cursor);

        // Same-millisecond edit on B (at 1_000_000) + clock-skewed edit on C (at 950_000).
        wiki.pages.get_mut("Tidewater.B.WebHome").unwrap().modified = 1_000_000;
        wiki.modifications.push(Modification {
            page_id: "xwiki:Tidewater.B.WebHome".to_owned(),
            modified: 1_000_000,
        });
        wiki.add_page("Tidewater.C.WebHome", FakePage::simple("C", 950_000));

        wiki.page_calls.borrow_mut().clear();
        let mut inc_sink = TestSink::default();
        let cursor2 = make_run(&wiki, &spaces, &cache)
            .sync(Some(&cursor), &mut inc_sink)
            .unwrap();
        let fetched = wiki.page_calls.borrow().clone();
        assert!(fetched.contains(&"Tidewater.B.WebHome".to_owned()));
        assert!(fetched.contains(&"Tidewater.C.WebHome".to_owned()));
        assert!(
            !fetched.contains(&"Tidewater.A.WebHome".to_owned()),
            "unchanged page A in overlap window must not be re-fetched"
        );
        assert_eq!(inc_sink.items.len(), 2);

        // Next idle sync fetches nothing and keeps cursor stable.
        wiki.page_calls.borrow_mut().clear();
        let mut idle2 = TestSink::default();
        let cursor3 = make_run(&wiki, &spaces, &cache)
            .sync(Some(&cursor2), &mut idle2)
            .unwrap();
        assert!(idle2.items.is_empty());
        assert!(wiki.page_calls.borrow().is_empty());
        assert_eq!(cursor3, cursor2);
    }

    #[test]
    fn large_full_sync_checkpoints_across_runs_until_pending_drains() {
        let mut wiki = FakeWiki::default();
        for i in 1..=5 {
            wiki.add_page(
                &format!("Tidewater.P{i}.WebHome"),
                FakePage::simple(&format!("Page {i}"), 1_000_000),
            );
        }
        let spaces = vec!["Tidewater".to_owned()];
        let cache = MemCache::default();

        // Run 1: fetches P1, P2; checkpoints P3, P4, P5.
        let mut s1 = TestSink::default();
        let c1 = make_budget_run(&wiki, &spaces, &cache, 2)
            .sync(None, &mut s1)
            .unwrap();
        assert_eq!(s1.items.len(), 2);
        assert!(s1.walked_whole.is_empty());
        let p1 = Position::read(&c1).unwrap();
        assert_eq!(p1.pending.len(), 3);
        assert!(p1.full_walk);

        // Run 2: fetches P3, P4; checkpoints P5 (reuses cached titles, zero extra listings).
        let listings_before_r2 = wiki.pages_calls.get();
        let mut s2 = TestSink::default();
        let c2 = make_budget_run(&wiki, &spaces, &cache, 2)
            .sync(Some(&c1), &mut s2)
            .unwrap();
        assert_eq!(s2.items.len(), 2);
        assert_eq!(wiki.pages_calls.get(), listings_before_r2);
        assert!(s2.walked_whole.is_empty());
        let p2 = Position::read(&c2).unwrap();
        assert_eq!(p2.pending.len(), 1);

        // Run 3: fetches P5; pending drains cleanly.
        let mut s3 = TestSink::default();
        let c3 = make_budget_run(&wiki, &spaces, &cache, 2)
            .sync(Some(&c2), &mut s3)
            .unwrap();
        assert_eq!(s3.items.len(), 1);
        assert!(s3.walked_whole.is_empty());
        let p3 = Position::read(&c3).unwrap();
        assert!(p3.pending.is_empty());
        assert!(!p3.full_walk);
        assert_eq!(p3.pages.len(), 5);

        // Run 4: steady-state incremental sync emits nothing and handles deletions now.
        wiki.pages.remove("Tidewater.P1.WebHome");
        let mut s4 = TestSink::default();
        let c4 = make_budget_run(&wiki, &spaces, &cache, 2)
            .sync(Some(&c3), &mut s4)
            .unwrap();
        assert_eq!(s4.items.len(), 1);
        assert!(s4.items[0].deleted);
        assert_eq!(s4.items[0].entity.key, "Tidewater.P1.WebHome");
        assert_eq!(Position::read(&c4).unwrap().pages.len(), 4);
    }

    #[test]
    fn single_page_refresh_makes_zero_wiki_listings_and_reuses_kept_memory() {
        let mut wiki = FakeWiki::default();
        wiki.users.insert(
            "XWiki.MaraLindqvist".to_owned(),
            Some("Mara Lindqvist".to_owned()),
        );
        wiki.add_page(
            "Tidewater.WebHome",
            FakePage::simple("Tidewater HQ", 1_000_000),
        );
        wiki.add_page(
            "Tidewater.Engineering.WebHome",
            FakePage::simple("Engineering Dept", 1_000_000),
        );
        wiki.add_page(
            "Tidewater.Engineering.Runbook.WebHome",
            FakePage::simple("On-Call Runbook", 1_000_000),
        );

        let spaces = vec!["Tidewater".to_owned()];
        let cache = MemCache::default();

        // Full sync warms titles & users in kept_memory.
        let cursor = make_run(&wiki, &spaces, &cache)
            .sync(None, &mut TestSink::default())
            .unwrap();
        assert_eq!(wiki.user_calls.borrow().len(), 1);

        // Reset counters and refresh ONE page: ZERO listing calls, ZERO user calls!
        wiki.pages_calls.set(0);
        wiki.user_calls.borrow_mut().clear();
        let refreshed = make_run(&wiki, &spaces, &cache)
            .refresh("Tidewater.Engineering.Runbook.WebHome", None)
            .unwrap()
            .expect("page exists");
        assert_eq!(
            wiki.pages_calls.get(),
            0,
            "refresh must never call wiki.pages()"
        );
        assert!(
            wiki.user_calls.borrow().is_empty(),
            "refresh must reuse cached user display name"
        );
        let extra = page::extra(&refreshed.payload);
        assert_eq!(extra.space.name, "Tidewater HQ");
        assert_eq!(
            extra
                .ancestors
                .iter()
                .map(|a| a.title.as_str())
                .collect::<Vec<_>>(),
            vec!["Tidewater HQ", "Engineering Dept"]
        );
        assert_eq!(extra.editor.as_deref(), Some("Mara Lindqvist"));

        // An incremental sync after an edit also reuses the cached user name.
        wiki.pages
            .get_mut("Tidewater.Engineering.Runbook.WebHome")
            .unwrap()
            .modified = 2_000_000;
        wiki.modifications.push(Modification {
            page_id: "xwiki:Tidewater.Engineering.Runbook.WebHome".to_owned(),
            modified: 2_000_000,
        });
        wiki.user_calls.borrow_mut().clear();
        let mut inc_sink = TestSink::default();
        make_run(&wiki, &spaces, &cache)
            .sync(Some(&cursor), &mut inc_sink)
            .unwrap();
        assert_eq!(inc_sink.items.len(), 1);
        assert!(
            wiki.user_calls.borrow().is_empty(),
            "incremental sync must reuse cached user display name"
        );

        // Even with a cold cache, refresh_with_payload preserves space & ancestor titles
        // and still makes ZERO wiki listing calls.
        let cold_cache = MemCache::default();
        wiki.pages_calls.set(0);
        let from_payload = make_run(&wiki, &spaces, &cold_cache)
            .refresh(
                "Tidewater.Engineering.Runbook.WebHome",
                Some(&refreshed.payload),
            )
            .unwrap()
            .expect("page exists");
        assert_eq!(wiki.pages_calls.get(), 0);
        let cold_extra = page::extra(&from_payload.payload);
        assert_eq!(cold_extra.space.name, "Tidewater HQ");
        assert_eq!(
            cold_extra
                .ancestors
                .iter()
                .map(|a| a.title.as_str())
                .collect::<Vec<_>>(),
            vec!["Tidewater HQ", "Engineering Dept"]
        );
    }

    #[test]
    fn hidden_pages_stay_quiet_on_idle_sync_and_v4_cursor_upgrades_cleanly() {
        let mut wiki = FakeWiki::default();
        wiki.add_page(
            "Tidewater.WebHome",
            FakePage::simple("Tidewater", 1_000_000),
        );
        let mut prefs = FakePage::simple("Prefs", 1_000_000);
        prefs.hidden = true;
        wiki.add_page("Tidewater.WebPreferences", prefs);

        let spaces = vec!["Tidewater".to_owned()];
        let cache = MemCache::default();

        let mut sink = TestSink::default();
        let cursor = make_run(&wiki, &spaces, &cache)
            .sync(None, &mut sink)
            .unwrap();
        assert_eq!(sink.items.len(), 1);
        assert_eq!(sink.items[0].entity.key, "Tidewater.WebHome");

        // Idle sync must not re-fetch the hidden page or emit a tombstone.
        wiki.page_calls.borrow_mut().clear();
        let mut idle = TestSink::default();
        let cursor2 = make_run(&wiki, &spaces, &cache)
            .sync(Some(&cursor), &mut idle)
            .unwrap();
        assert!(idle.items.is_empty());
        assert!(wiki.page_calls.borrow().is_empty());
        assert_eq!(cursor2, cursor);

        // Legacy v4 cursor upgrades cleanly to v5 without re-syncing unchanged pages.
        let v4 = r#"{"v":4,"since":1000000,"pages":["Tidewater.WebHome"]}"#;
        let mut upgrade_sink = TestSink::default();
        let upgraded = make_run(&wiki, &spaces, &cache)
            .sync(Some(v4), &mut upgrade_sink)
            .unwrap();
        assert_eq!(Position::read(&upgraded).map(|p| p.v), Some(5));
    }

    #[test]
    fn seen_map_prunes_old_entries_and_respects_max_seen_cap() {
        let mut seen = BTreeMap::new();
        // Older than overlap boundary -> pruned.
        seen.insert("Old.WebHome".to_owned(), 100_000);
        // More than MAX_SEEN entries inside the overlap window -> newest MAX_SEEN survive.
        for i in 0..(MAX_SEEN + 25) {
            seen.insert(format!("P{i:05}.WebHome"), 1_000_000 - i as i64);
        }
        let pruned = prune_seen(seen, 1_000_000);
        assert_eq!(pruned.len(), MAX_SEEN);
        assert!(!pruned.contains_key("Old.WebHome"));
        assert!(pruned.contains_key("P00000.WebHome"));
        assert!(!pruned.contains_key(&format!("P{:05}.WebHome", MAX_SEEN + 24)));
    }
}
