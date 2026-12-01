# Changelog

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
