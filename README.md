# knobas-adapter-xwiki

An external [knobas](https://github.com/BFoerschner/knobas) adapter for
[XWiki](https://www.xwiki.org). It syncs the pages of the spaces you pick
into knobas' Docs view, with their comments, tags, authors and page tree,
and writes comments, section edits and new pages back. It is a WASM
component, built with knobas' Rust SDK against `knobas:adapter@1.22.0`, and
it runs in knobas' sandbox: no disk, no keychain, and HTTP only to the wiki
you configure.

It is also the worked example for the adapter guide in knobas,
[`docs/adapters/`](https://github.com/BFoerschner/knobas/tree/main/docs/adapters).
Read the guide for the rules; read this repository to see each rule in code.

Tested against XWiki 17.10.15 (LTS) with the XWiki Standard flavor.

## Install it into knobas

1. In knobas' *Add source* dialog, under *Install an adapter*, paste
   `https://github.com/BFoerschner/knobas-adapter-xwiki`, press *Install…*.
   knobas reads the latest release's `knobas-adapter.json`, checks the
   component and shows what it may reach (the wiki you configure, nothing
   else) before you confirm.
2. Add a source of kind *XWiki*:
   - **Base URL**: the XWiki web app, e.g. `https://wiki.example.com/xwiki`.
     A pasted page address is cut back to it.
   - **Authentication**: user and password. The password goes to the OS
     keychain. knobas attaches it as HTTP basic auth to requests for this
     wiki only; the component never sees it.
   - **Username**: your XWiki login (`MaraLindqvist`, not the display name).
   - **Spaces**: the top-level spaces to sync, e.g. `Tidewater`. Empty syncs
     every space whose pages are not hidden.
   - **Requests per second** and **Request burst**: how fast knobas sends
     this wiki's requests, 5 a second with a burst of 10 unless you change
     them.
3. *Test connection* says whom XWiki served the credential as. A wrong
   password fails here as *unauthorized* rather than syncing what a guest
   may read.

XWiki locks an account behind a captcha after three failed logins in five
minutes (`XWiki.Authentication.Configuration`), and basic auth cannot answer
a captcha. If *Test connection* keeps failing after a password fix, log in
once in a browser to clear it.

## What it maps

| XWiki | knobas |
|---|---|
| a page (`Space.Sub.WebHome` or a terminal page) | a `page` entity, id `<source>:<full name>` |
| the top-level space | the page's project |
| the enclosing pages | the parent chain (Docs tree, `under:`) |
| tags | labels (`label:`) |
| comments | the page's comments, mentions included |
| `{{info}}`, `{{warning}}`, `{{error}}`, `{{success}}`, `{{box}}` | panels |
| `{{code}}` | code blocks, or code text inline |
| `{{include}}`, `{{display}}` | includes, filled by knobas from the mirror |
| `{{html}}` | an HTML embed, run in knobas' sandboxed frame |
| `{{mention}}` | a mention |
| links to synced pages | page links; other links stay links |
| `{{children}}` and other live widgets, a macro that failed | a placeholder naming the macro |
| other macros (`{{velocity}}`, …) | what they rendered to |

The body is XWiki's own rendering of the page in annotated HTML, read by
knobas' shared HTML reader with this adapter's hook for XWiki's macro and
link markers ([`adapter/src/docs.rs`](adapter/src/docs.rs)). Sections and
edits work on the page's XWiki 2.1 source
([`adapter/src/markup.rs`](adapter/src/markup.rs)). A section with a table,
code, a macro or any formatting is edited in XWiki; knobas says why.

Writes: `comment`, `update_page` (one section, against the version you
read; a page someone changed since is held as *moved*) and `create_page`
(a child page under the one you are on). A page your login may not edit
draws its edit disabled, with the reason: the adapter asks XWiki's live
table results (`XWiki.LiveTableResults`, `doc_hasedit`) and knobas keeps
the answer, asking again behind it.

Search: `in:xw` (or `in:xwiki`) narrows a search to XWiki sources. `in:wiki`
is knobas' own alias for its built-in wikis and does not reach this adapter.

Inbox: a page or comment that mentions your login (`{{mention}}`) reaches
your Inbox. The adapter lists each page's mentioned logins, and the page
kind declares where.

Limits worth knowing:

- XWiki keeps no record of deletions, so every incremental sync lists the
  synced spaces' pages (one request per 50), hands over as deleted each page
  the cursor holds that the listing no longer names, and picks up newly
  moved-in or restored pages whose modification timestamps predate the
  watermark. The cursor (`v=5`) holds every synced page's name, a bounded
  overlap `seen` map (2-minute cushion, up to 2,000 entries) and any
  checkpointed `pending` pages when a large sync spans runs (up to 150 pages
  per run).
- Page titles and user display names are cached in `kept_memory` (`4096` KiB
  limit, strictly size-bounded), so single-page `refresh()` never lists the
  wiki and incremental syncs reuse author profiles across runs.
- Non-auth per-page failures (`403` restricted page, `5xx` broken macro render,
  isolated timeout) degrade cleanly or skip the affected page without
  tombstoning it, reporting skipped pages via `left_out`. Auth and
  guest-downgrade failures (`401`, `XWiki-User` mismatch, login redirect)
  remain fatal immediately.
- The version knobas shows is XWiki's major version. A minor edit made in
  XWiki ("minor edit" ticked) does not move it, so an edit against it is not
  caught as moved.
- Velocity output is rendered as the configured user, as XWiki renders it
  for them.
- The adapter asks XWiki who the login is once per source and keeps the
  answer (knobas drops it when you change the source's config or
  password). A password changed in XWiki alone shows at the next sync or
  refresh: every listing's answer names the user XWiki served it as, and
  one served as the guest fails as *unauthorized* rather than reading the
  pages a guest may not see as deleted.
- A comment needs XWiki's *comment* right and a new page the rights of the
  space it goes in. The live table says neither, so knobas draws those
  writes as offered, and XWiki's refusal comes when one is sent.

## Build

```sh
rustup show            # installs the toolchain and wasm32-wasip2 from rust-toolchain.toml
cargo test --workspace # the pure parts, on the host
scripts/build.sh       # dist/knobas_adapter_xwiki.wasm and dist/knobas-adapter.json
```

`scripts/build.sh` links the crate as a `cdylib` for `wasm32-wasip2` and
writes the manifest with the artifact's SHA-256. The SDK comes from the
knobas repository by git (`Cargo.toml`, tagged `v3.4.0-rc26`), and the SDK's
version decides the interface version (`1.22.0`). 0.3.0 needs a knobas that
hosts `1.22.0`.

## Testing

`check/` is the author's gate. It loads the built component with knobas' own
WASM host, the code the app installs it with, and runs:

```sh
cargo run -p check -- static   # what install checks: manifest, hash, interface, descriptor, roles
cargo run -p check -- live     # + test_connection, a full sync, the role data check,
                               #   the docs contract, the whole contract battery, the
                               #   declared mentions and the refused edit of a page a
                               #   login may not edit
cargo run -p check -- writes   # + a full sync, create a page, edit a section, a stale
                               #   edit, a comment: the wiki asked who the login is once;
                               #   then served as the guest: the sync deletes nothing
CHECK_CURSOR='…' cargo run -p check -- sync   # one run from a cursor: what it hands over
```

`live` and `writes` run against a real XWiki: `XWIKI_URL` (default
`http://127.0.0.1:8099/xwiki`), `XWIKI_USER` (`knobas`), `XWIKI_PASSWORD`
(`knobas-dev`), `XWIKI_SPACES` (`Tidewater`). The battery's *unauthorized*
case logs in as a user that does not exist, never with a wrong password for
yours, so it cannot trip the lockout. The refused edit is asked as a
login that is no admin, `XWIKI_READER_USER` (`MaraLindqvist`) with
`XWIKI_READER_PASSWORD` (`tidewater-dev`), about `XWIKI_LOCKED_PAGE`
(`Tidewater.Engineering.PaymentsArchitectureOverview.WebHome`, whose rights
the seed sets to deny her edit). `writes` runs through a local relay that
counts the requests asking whom the wiki serves, and leaves one page,
*Check page <time>*, under `XWIKI_PARENT` (default the showcase).

[`testenv/`](testenv/README.md) runs that XWiki in Docker with Postgres,
installs the Standard flavor unattended and seeds it with the Tidewater
fixture and a showcase of every construct the reader maps.
`testenv/samples/` holds real responses for reference, and
`adapter/testdata/` the rendered pages the unit tests read.

## Release

Bump `version` in `Cargo.toml`, add a `CHANGELOG.md` entry, tag `v<version>`
and push the tag. The release workflow builds the component, runs the static
checks and publishes `knobas-adapter.json` and the `.wasm` as the release's
assets. knobas never updates on its own: a reader sees that a newer release
exists and updates when they choose.

## Layout

| Path | What |
|---|---|
| `adapter/src/lib.rs` | the `Adapter` implementation: config, connection check, writes, export |
| `adapter/src/descriptor.rs` | the descriptor: kind, declared paths, wiki role, writes, config schema, search alias |
| `adapter/src/api.rs` | XWiki's REST API and renderer, over the SDK's HTTP client |
| `adapter/src/cache.rs` | bounded `kept_memory` caches for page titles and user display names |
| `adapter/src/login.rs` | who the credential is, asked once and kept in the source's memory |
| `adapter/src/refusals.rs` | the edits a login may not make, from XWiki's live table |
| `adapter/src/sync.rs` | full and incremental syncs, overlap cursor, checkpointing, resilience, a page's payload |
| `adapter/src/page.rs` | the payload's shape |
| `adapter/src/annotated.rs` | annotated HTML markers into elements for the reader's hook |
| `adapter/src/docs.rs` | the docs projection and the section edit |
| `adapter/src/markup.rs` | XWiki 2.1 sections, plain text and escaping |
| `check/` | the gate, on knobas' WASM host |
| `scripts/build.sh` | the component and its manifest |
| `testenv/` | the XWiki the gate runs against |
