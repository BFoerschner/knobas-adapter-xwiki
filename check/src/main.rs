//! The adapter author's local gate. knobas has no `knobas adapter check`
//! command, so this runs the same checks with knobas' own code: the WASM
//! host loads the component exactly as the app does, and the checks are the
//! ones the app and knobas' own adapters are held to.
//!
//! ```text
//! cargo run -p check -- static [dist/knobas-adapter.json]
//! cargo run -p check -- live   [dist/knobas-adapter.json]
//! cargo run -p check -- writes [dist/knobas-adapter.json]
//! CHECK_CURSOR='…' cargo run -p check -- sync
//! ```
//!
//! **static** is what install runs (ADR-0028, *The checks*): the manifest is
//! well formed, its interface version is hosted, the artifact's hash is the
//! manifest's, the component is a knobas adapter of that version, its
//! descriptor is well formed and agrees with the manifest, its role claims
//! are covered, and a wiki claim comes with the docs projection.
//!
//! **live** also runs, against a real instance:
//!
//! 1. `test_connection`, and a full sync, printed;
//! 2. the **data check** of every claimed role (what knobas runs on a
//!    source's first sync: the declared paths resolve on real records);
//! 3. the **docs contract** (`knobas_wasm_host::docs_contract`): every page
//!    is drawn, sections numbered, edits agree with the projection;
//! 4. the **contract battery** (`knobas_source::contract::battery`), every
//!    clause, with the two faults made real: a login the wiki does not have
//!    for *unauthorized*, a closed port for *unreachable*. Not a wrong
//!    password for the real login: XWiki locks an account behind a captcha
//!    after three failed logins, and basic auth cannot answer a captcha. The
//!    battery never performs a write the adapter declares, so it is safe on
//!    a live wiki;
//! 5. the **refused writes**: as a login that is no admin
//!    (`XWIKI_READER_USER`, default `MaraLindqvist`, password
//!    `XWIKI_READER_PASSWORD`, default `tidewater-dev`), an edit of the page
//!    whose rights deny it (`XWIKI_LOCKED_PAGE`, default the seeded
//!    `Tidewater.Engineering.PaymentsArchitectureOverview.WebHome`) is
//!    refused with the reason, and an edit of an open page and a comment
//!    on the locked one are not.
//!
//! **writes** runs through a relay that counts the requests asking whom
//! the wiki serves the credential as: a full sync, the writes and the
//! refreshes of one built source ask once (the answer is kept in the
//! source's memory). Then the relay drops the credential, as a password
//! changed in XWiki alone would: the next sync must fail as unauthorized,
//! hand over nothing as deleted, and forget the kept login.
//!
//! The instance comes from the environment: `XWIKI_URL` (default
//! `http://127.0.0.1:8099/xwiki`), `XWIKI_USER` (`knobas`), `XWIKI_PASSWORD`
//! (`knobas-dev`) and `XWIKI_SPACES` (comma-separated, default `Tidewater`).

use std::path::{Path, PathBuf};

use knobas_source::contract::{self, Fault, VecSink};
use knobas_source::grants::WriteAsk;
use knobas_source::instance::SourceInstance;
use knobas_source::view::Standing;
use knobas_source::{AuthMethod, Source};
use knobas_wasm_host::manifest::{self, Checked, Manifest};

mod relay;

fn usage() -> ! {
    eprintln!("usage: check <static|live> [path/to/knobas-adapter.json]");
    std::process::exit(2);
}

fn load(path: &Path) -> Checked {
    let text = std::fs::read_to_string(path)
        .unwrap_or_else(|e| fail(&format!("cannot read {}: {e}", path.display())));
    let manifest = Manifest::parse(&text).unwrap_or_else(|e| fail(&format!("refused: {e}")));
    let artifact_path = path
        .parent()
        .unwrap_or(Path::new("."))
        .join(&manifest.artifact.file);
    let artifact = std::fs::read(&artifact_path)
        .unwrap_or_else(|e| fail(&format!("cannot read {}: {e}", artifact_path.display())));
    manifest::check(manifest, artifact).unwrap_or_else(|e| fail(&format!("refused: {e}")))
}

fn fail(message: &str) -> ! {
    eprintln!("FAIL {message}");
    std::process::exit(1);
}

fn env(key: &str, default: &str) -> String {
    std::env::var(key).unwrap_or_else(|_| default.to_owned())
}

/// The instance the live checks run against, with `fault` made real.
fn instance(fault: Fault) -> SourceInstance {
    let spaces: Vec<String> = env("XWIKI_SPACES", "Tidewater")
        .split(',')
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .collect();
    let base_url = match fault {
        // Nothing listens on the discard port.
        Fault::Unreachable => "http://127.0.0.1:9".to_owned(),
        _ => wiki_url(),
    };
    let secret = env("XWIKI_PASSWORD", "knobas-dev");
    let username = match fault {
        Fault::Unauthorized => "knobas-check-no-such-user".to_owned(),
        _ => env("XWIKI_USER", "knobas"),
    };
    SourceInstance {
        id: "tidewiki".to_owned(),
        kind: "xwiki".to_owned(),
        display_name: "Tidewater wiki".to_owned(),
        base_url,
        auth: Some(AuthMethod::UserPassword),
        secret: Some(secret),
        account: None,
        config: serde_json::json!({
            "username": username,
            "spaces": spaces,
        }),
    }
}

fn wiki_url() -> String {
    env("XWIKI_URL", "http://127.0.0.1:8099/xwiki")
}

/// The instance as a login that is no admin: an admin may edit every page.
fn reader() -> SourceInstance {
    let mut instance = instance(Fault::None);
    instance.config["username"] = env("XWIKI_READER_USER", "MaraLindqvist").into();
    instance.secret = Some(env("XWIKI_READER_PASSWORD", "tidewater-dev"));
    instance
}

#[tokio::main]
async fn main() {
    let mut args = std::env::args().skip(1);
    let mode = args.next().unwrap_or_else(|| usage());
    let path = args
        .next()
        .map_or_else(|| PathBuf::from("dist/knobas-adapter.json"), PathBuf::from);

    let checked = load(&path);
    let template = checked.adapter.template();
    println!(
        "ok   static checks: {} {} on knobas:adapter@{}, kinds {:?}, roles {:?}, writes {:?}",
        template.adapter_kind,
        template.adapter_version,
        checked.manifest.interface_version,
        template
            .entity_kinds
            .iter()
            .map(|k| &k.id)
            .collect::<Vec<_>>(),
        template.roles.iter().map(|r| &r.role).collect::<Vec<_>>(),
        template.write_ops,
    );
    match mode.as_str() {
        "static" => {}
        "live" => live(checked).await,
        "writes" => writes(checked).await,
        "sync" => sync_from(checked, std::env::var("CHECK_CURSOR").ok()).await,
        _ => usage(),
    }
}

/// One sync from `CHECK_CURSOR` (a full sync when it is unset), printing
/// every item it hands over and the cursor it answers: for watching what an
/// incremental run sees after a change made by hand in the wiki.
async fn sync_from(checked: Checked, cursor: Option<String>) {
    let source = checked
        .adapter
        .build(instance(Fault::None))
        .unwrap_or_else(|e| fail(&format!("the source does not build: {e}")));
    let mut sink = VecSink(Vec::new());
    let answer = source
        .sync(cursor, &mut sink)
        .await
        .unwrap_or_else(|e| fail(&format!("sync: {e}")));
    for item in &sink.0 {
        let what = if item.deleted { "deleted" } else { "item" };
        println!("{what:7} {}", item.entity);
    }
    println!("cursor  {answer}");
}

/// The writes, end to end on the live wiki: what the battery leaves to the
/// adapter's own suite, since it never performs a declared write. Makes a
/// page under `XWIKI_PARENT` (default the showcase) titled with the time,
/// so each run leaves one page behind.
async fn writes(checked: Checked) {
    use knobas_source::{RefreshAnswer, SourceError, WriteOp};
    let adapter = checked.adapter;
    // The path the adapter asks whom the wiki serves at: the wiki's REST
    // resource.
    let base = wiki_url();
    let path = base
        .strip_prefix("http://")
        .and_then(|rest| rest.find('/').map(|at| &rest[at..]))
        .unwrap_or("");
    let relay = relay::Relay::start(&base, format!("{path}/rest/wikis/xwiki")).await;
    let mut on_relay = instance(Fault::None);
    on_relay.base_url.clone_from(&relay.base_url);
    let source = adapter
        .build(on_relay)
        .unwrap_or_else(|e| fail(&format!("the source does not build: {e}")));

    let mut sink = VecSink(Vec::new());
    let cursor = source
        .sync(None, &mut sink)
        .await
        .unwrap_or_else(|e| fail(&format!("full sync: {e}")));
    println!("ok   full sync: {} items", sink.0.len());

    let parent = format!(
        "tidewiki:{}",
        env("XWIKI_PARENT", "Tidewater.Showcase.WebHome")
    );
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let title = format!("Check page {stamp}");
    let body = adapter
        .body_from_text("## First\nOne.\n\n## Second\n- a\n- b")
        .unwrap_or_else(|| fail("body_from_text trapped"));
    let receipt = source
        .write(WriteOp::CreatePage {
            parent,
            space: "Tidewater".into(),
            title: title.clone(),
            body,
        })
        .await
        .unwrap_or_else(|e| fail(&format!("create_page: {e}")));
    let key = receipt
        .remote_id
        .unwrap_or_else(|| fail("create_page answered no page id"));
    let entity = format!("tidewiki:{key}");
    println!("ok   create_page: {entity}");

    let read = |entity: String| {
        let source = &source;
        async move {
            match source.refresh(&entity).await {
                Ok(RefreshAnswer::Item(item)) => item,
                other => fail(&format!("refresh of {entity}: {other:?}")),
            }
        }
    };
    let item = read(entity.clone()).await;
    let content = adapter
        .project("page", &item.payload)
        .unwrap_or_else(|| fail("the new page is drawn as no page"));
    let editable: Vec<_> = content.sections.iter().map(|s| s.text.clone()).collect();
    if editable != [Some("One.".to_owned()), Some("- a\n- b".to_owned())] {
        fail(&format!("the new page's sections are {editable:?}"));
    }
    println!(
        "ok   refresh: {} sections, both editable",
        content.sections.len()
    );

    let edit = adapter
        .edit_section("page", &item.payload, 1, "One, edited in knobas.")
        .unwrap_or_else(|| fail("edit_section trapped"))
        .unwrap_or_else(|e| fail(&format!("edit_section refused: {e:?}")));
    source
        .write(WriteOp::UpdatePage {
            entity: entity.clone(),
            base_version: edit.base_version,
            body: edit.body.clone(),
        })
        .await
        .unwrap_or_else(|e| fail(&format!("update_page: {e}")));
    println!("ok   update_page against version {}", edit.base_version);

    match source
        .write(WriteOp::UpdatePage {
            entity: entity.clone(),
            base_version: edit.base_version,
            body: edit.body,
        })
        .await
    {
        Err(SourceError::Moved { base, .. }) => {
            println!("ok   a stale update_page is refused as moved (the wiki holds {base})");
        }
        other => fail(&format!("a stale update_page answered {other:?}")),
    }

    let comment = source
        .write(WriteOp::Comment {
            entity: entity.clone(),
            body: "Checked from knobas: **stars** stay stars.".into(),
        })
        .await
        .unwrap_or_else(|e| fail(&format!("comment: {e}")));
    println!("ok   comment: id {:?}", comment.remote_id);

    let item = read(entity.clone()).await;
    let content = adapter
        .project("page", &item.payload)
        .unwrap_or_else(|| fail("the edited page is drawn as no page"));
    if content.sections[0].text.as_deref() != Some("One, edited in knobas.") {
        fail(&format!("section 1 reads {:?}", content.sections[0].text));
    }
    let said = format!("{:?}", content.comments);
    if content.comments.len() != 1 || !said.contains("**stars** stay stars") {
        fail(&format!("the comments read {said}"));
    }
    println!("ok   read back: the edit and the comment are on the page ({title})");

    match relay.asks() {
        1 => {
            println!("ok   who the login is: asked once for a sync, four writes and two refreshes")
        }
        n => fail(&format!(
            "the wiki was asked who the login is {n} times for one source's calls"
        )),
    }

    // The password changed in XWiki alone: the wiki serves the source as
    // the guest, and the source kept its login. A sync must fail as the
    // credential's fault, never hand over what a guest cannot see as
    // deleted, and forget the kept login, so the next call asks again.
    relay.drop_credentials();
    let mut sink = VecSink(Vec::new());
    match source.sync(Some(cursor), &mut sink).await {
        Err(SourceError::Unauthorized { .. }) => {}
        other => fail(&format!(
            "a sync served as the guest answered {other:?}, handing over {} deleted",
            sink.0.iter().filter(|item| item.deleted).count()
        )),
    }
    if let Some(item) = sink.0.iter().find(|item| item.deleted) {
        fail(&format!(
            "a sync served as the guest handed over {} as deleted",
            item.entity
        ));
    }
    let mut sink = VecSink(Vec::new());
    if !matches!(
        source.sync(None, &mut sink).await,
        Err(SourceError::Unauthorized { .. })
    ) || relay.asks() != 2
    {
        fail(&format!(
            "after a refused sync the kept login was not asked about again ({} asks)",
            relay.asks()
        ));
    }
    println!(
        "ok   served as the guest with the login kept: the sync is unauthorized, deletes nothing, and the next call asks again"
    );
}

/// The refused writes, as a login that is no admin: the locked page's
/// edit refused with the reason, an open page's edit and a comment not,
/// and the answer said to move.
async fn refusals(adapter: &knobas_wasm_host::WasmAdapter) {
    let source = adapter
        .build(reader())
        .unwrap_or_else(|e| fail(&format!("the source does not build: {e}")));
    let locked = format!(
        "tidewiki:{}",
        env(
            "XWIKI_LOCKED_PAGE",
            "Tidewater.Engineering.PaymentsArchitectureOverview.WebHome"
        )
    );
    let open = "tidewiki:Tidewater.Engineering.WebHome";
    let asks = [
        WriteAsk::new(&locked, "update_page"),
        WriteAsk::new(&locked, "comment"),
        WriteAsk::new(open, "update_page"),
    ];
    let answer = source
        .refused_writes_with_standing(&asks)
        .await
        .unwrap_or_else(|e| fail(&format!("refused_writes: {e}")));
    let refused = &answer.answer;
    if refused.len() != 1 || !refused[0].refuses(&asks[0]) {
        fail(&format!(
            "refused_writes answered {refused:?}; the locked page's edit alone should be refused"
        ));
    }
    if answer.standing != Some(Standing::Moving) {
        fail(&format!(
            "refused_writes stood at {:?}, not moving",
            answer.standing
        ));
    }
    println!(
        "ok   refused writes: {} {} refused ({:?}), its comment and {open}'s edit not; moving",
        locked, refused[0].op, refused[0].reason
    );
}

/// The declared mentions: the seeded page whose comment mentions Mara
/// (`XWIKI_MENTIONED_PAGE`) lists her login where the descriptor's
/// `mentions` path points, which is all the Inbox reads; and every page
/// carries the list.
fn mentioned(adapter: &knobas_wasm_host::WasmAdapter, items: &[knobas_source::SyncItem]) {
    let page = format!(
        "tidewiki:{}",
        env(
            "XWIKI_MENTIONED_PAGE",
            "Tidewater.Engineering.SEPAPayoutRetryDesign.WebHome"
        )
    );
    let login = env("XWIKI_READER_USER", "MaraLindqvist");
    let template = adapter.template();
    let Some(path) = template
        .payload_paths
        .iter()
        .find(|p| p.kind == "page")
        .and_then(|p| p.mentions.first())
    else {
        fail("the page kind declares no mentions");
    };
    let list = |item: &knobas_source::SyncItem| {
        path.at
            .0
            .iter()
            .try_fold(&item.payload, |v, seg| v.get(seg))
            .and_then(serde_json::Value::as_array)
            .cloned()
    };
    if let Some(item) = items.iter().find(|item| list(item).is_none()) {
        fail(&format!("{} carries no mentions list", item.entity));
    }
    let Some(item) = items.iter().find(|item| item.entity.to_string() == page) else {
        fail(&format!("the sync handed over no {page}"));
    };
    let names: Vec<String> = list(item)
        .unwrap_or_default()
        .iter()
        .filter_map(|n| n.as_str().map(str::to_owned))
        .collect();
    if !names.contains(&login) {
        fail(&format!("{page} lists mentions {names:?}, not {login}"));
    }
    println!("ok   mentions: {page} lists {names:?}; every page carries the list");
}

async fn live(checked: Checked) {
    let adapter = checked.adapter;
    let source = adapter
        .build(instance(Fault::None))
        .unwrap_or_else(|e| fail(&format!("the source does not build: {e}")));

    let info = source
        .test_connection()
        .await
        .unwrap_or_else(|e| fail(&format!("test_connection: {e}")));
    println!(
        "ok   test_connection: account {:?}, server {:?}",
        info.account, info.server_version
    );

    let mut sink = VecSink(Vec::new());
    let cursor = source
        .sync(None, &mut sink)
        .await
        .unwrap_or_else(|e| fail(&format!("full sync: {e}")));
    let items = sink.0;
    println!("ok   full sync: {} items, cursor {cursor}", items.len());
    mentioned(&adapter, &items);
    for item in &items {
        println!("       {} {:?}", item.entity, item.title);
        if std::env::var_os("CHECK_PATHS").is_some() {
            let d = adapter.template();
            for paths in &d.payload_paths {
                for list in &paths.labels {
                    let mut at = &item.payload;
                    let mut found = true;
                    for seg in &list.at.0 {
                        match at.get(seg) {
                            Some(v) => at = v,
                            None => {
                                found = false;
                                break;
                            }
                        }
                    }
                    println!(
                        "         labels at {:?} entry {:?}: found={found} value={}",
                        list.at.0, list.entry.0, at
                    );
                }
            }
        }
        if std::env::var_os("CHECK_DUMP").is_some() {
            println!(
                "{}",
                serde_json::to_string_pretty(&item.payload).unwrap_or_default()
            );
        }
    }

    let descriptor = source.descriptor();
    let mut data = knobas_source::role::data::DataCheck::new(&descriptor);
    for item in &items {
        data.observe(&item.kind, &item.payload);
    }
    for verdict in data.finish() {
        if let Some(miss) = verdict.miss {
            fail(&format!(
                "role {} is not filled: no {} record resolves {} at {}",
                miss.role, miss.kind, miss.field, miss.path
            ));
        }
        println!(
            "ok   role data check: {} (seen {:?})",
            verdict.role, verdict.seen
        );
    }

    knobas_wasm_host::docs_contract::check(&adapter, &descriptor, &items)
        .unwrap_or_else(|breach| fail(&breach.to_string()));
    println!("ok   docs contract");

    // The battery panics on the first clause that fails; its message names
    // the clause.
    contract::battery(|fault| -> Box<dyn Source> {
        adapter
            .build(instance(fault))
            .unwrap_or_else(|e| fail(&format!("the source does not build: {e}")))
    })
    .await;
    println!("ok   contract battery");

    refusals(&adapter).await;
}
