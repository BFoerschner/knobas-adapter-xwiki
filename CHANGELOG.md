# Changelog

## 0.3.0

On `knobas:adapter@1.22.0` (knobas `v3.4.0-rc26`, SDK 1.22.0). Needs a knobas
that hosts `1.22.0`.

- **Tagged `knobas:adapter@1.22.0` release**: moved workspace dependencies from
  the pre-release commit to `tag = "v3.4.0-rc26"`, updated the manifest's
  `interface_version` to `1.22.0`, and raised `limits.kept_kib` to `4096`.
- **Per-page sync fault tolerance**: authentication and guest-downgrade faults
  (`401`, `XWiki-User` mismatch, `/bin/login/` redirect) remain fatal
  immediately, while non-auth per-page failures (`403` restricted page, `5xx`
  broken macro rendering, isolated timeout/parse error) degrade optional
  sub-calls cleanly (falling back to source markup or empty comments/tags) or
  skip the unreadable page without tombstoning it. Skipped pages are reported
  via `Sink::left_out`, `Sink::walked_whole` is withheld when pages are
  skipped, and consecutive transport errors still abort if the server is down.
- **Newly-appeared / moved-in pages with old timestamps**: incremental sync now
  compares the configured spaces' listing against `Position::pages` in both
  directions, picking up moved-in or restored pages with old modification
  timestamps at zero extra listing cost.
- **Watermark overlap cushion + bounded `seen` map (`v=5` cursor)**: incremental
  sync queries a 2-minute overlap cushion (`since - 120_000`) and deduplicates
  unchanged pages in the overlap window with a bounded `seen` map (up to 2,000
  entries), preventing lost edits from clock skew or same-millisecond updates
  without re-fetching unchanged pages. Existing `v=4` cursors transition cleanly
  to `v=5`.
- **Sync budget & checkpointing**: each sync run fetches at most 150 pages and
  checkpoints remaining pages in `Position::pending`, so large wikis make
  steady progress across runs without restarting from scratch. Deletion
  tombstones and `walked_whole` run only once `pending` is empty and no pages
  were skipped.
- **Fast single-page `refresh()` + `kept_memory` caching**: page titles and
  user display names are cached in `kept_memory` (strictly size-bounded).
  Single-page `refresh()` and `refresh_with_payload()` never list the wiki, and
  incremental syncs reuse cached author display names across runs.

## 0.2.3

On `knobas:adapter@1.9.0` (knobas `spec-2719` at `5340ac54`, SDK 1.9.0),
after the last change to 1.9.0. Needs a knobas that hosts 1.9.0. A knobas
at that commit still installs 0.2.2.

- Built on SDK 1.9.0. The adapter's code is unchanged: it brings no page
  of its own, so 1.9.0's pages family is left to the SDK's defaults.

## 0.2.2

On knobas `spec-2638` at `5fc861c0`, after the last change to
`knobas:adapter@1.8.0`. Needs a knobas at or after that commit: knobas
refuses 0.2.0 and 0.2.1 from it on, since 1.8.0's `bytes` interface gained
functions they do not export.

- A page lists the logins its body and comments mention (`{{mention}}`),
  and the page kind declares where (`mentions`). knobas' Inbox reads only
  declared mentions, so without it an XWiki mention reached no Inbox. The
  first sync after the update is a full one, which writes every page with
  its list.

## 0.2.1

- A sync no longer reads a password changed in XWiki alone as every page
  deleted. With the login kept from an earlier call, XWiki served the
  sync's listings as the guest, and the sync handed over every page a
  guest may not see as deleted. Every listing's answer is now held to the
  login XWiki says it served (`XWiki-User`), so the sync fails as
  *unauthorized*, forgets the kept login, and the next call asks again.
  It costs no request.

## 0.2.0

On `knobas:adapter@1.8.0` (knobas `spec-2638` at `4c296a8d`, SDK 1.8.0).
Needs a knobas that hosts 1.8.0.

- A page your login may not edit draws its edit disabled in knobas, with
  XWiki's reason, read from XWiki's live table results.
- The page kind declares where its editor's name is, so knobas reads it
  without calling the adapter. The first sync after the update is a full
  one, which writes every page with its editor.
- The adapter asks XWiki who the login is once and keeps the answer: a
  sync, a write and a refresh in a row ask once.
- The default rate, 5 requests a second with a burst of 10, is declared,
  and the source's page offers it.
- `in:xw` names XWiki sources in a search.
- Requests go through the SDK's HTTP client: a read follows redirects, a
  GET hung up on twice is a protocol error, and error messages carry the
  status's reason phrase.

## 0.1.0

The first release, on `knobas:adapter@1.5.0` (knobas `v3.2.9-ux7`).

- Pages of the configured top-level spaces, with their parent chain, tags,
  comments, authors and the first and latest version.
- The Docs view draws XWiki's rendering of each page: panels, code, tables,
  includes, mentions, embeds, links and images; a live widget or a failed
  macro is a named placeholder.
- Full and incremental syncs; an incremental sync finds deleted pages by
  listing the synced spaces; a refresh of one page after a write.
- Writes: comments, section edits checked against the version read, and new
  child pages.
- Test connection names the XWiki user the credential is served as, so a
  wrong password is refused instead of syncing as the guest.
