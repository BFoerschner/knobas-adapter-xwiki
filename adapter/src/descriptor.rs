//! What this adapter says about itself: the descriptor knobas generates the
//! Add-source form from, checks at install, and reads every item with.

use knobas_adapter_sdk::SourceDescriptor;

use crate::page;
use knobas_adapter_sdk::spi::docs::PAGE_KIND;
use knobas_adapter_sdk::spi::role::{RoleClaim, WIKI};
use knobas_adapter_sdk::spi::{
    AuthMethod, Capability, KindInfo, KindPaths, ParentPath, PayloadPath,
};

/// The adapter kind: the manifest's `adapter_kind`, and the namespace knobas
/// keeps this adapter's install under. Every source of it has an id of its
/// own, which is the namespace of the entities it emits.
pub const KIND: &str = "xwiki";

/// This adapter's version: the manifest's `adapter_version`, which install
/// holds the descriptor to.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// The descriptor of the instance `id` named `name`.
#[must_use]
pub fn descriptor(id: &str, name: &str) -> SourceDescriptor {
    SourceDescriptor {
        id: id.to_owned(),
        adapter_kind: KIND.to_owned(),
        // knobas reads the template (what the Add-source list shows) from
        // an instance whose id and display name are both the adapter kind.
        name: if name.is_empty() || name == KIND {
            "XWiki".to_owned()
        } else {
            name.to_owned()
        },
        // `Write` because `write_ops` is not empty (the two must agree);
        // `Refresh` because `refresh` reads a page by id after a write lands.
        capabilities: vec![Capability::Write, Capability::Refresh],
        adapter_version: VERSION.to_owned(),
        // XWiki's REST API takes HTTP basic auth. The host attaches it from
        // the config's `username` and the secret, to requests for the
        // instance only. Tokens need an XWiki extension, so none here.
        auth_methods: vec![AuthMethod::UserPassword],
        accepts_account: false,
        min_sync_interval_secs: knobas_adapter_sdk::spi::DEFAULT_MIN_SYNC_INTERVAL_SECS,
        // The wiki role's three optional writes, in the order the action
        // bar draws them.
        write_ops: vec![
            "comment".to_owned(),
            "update_page".to_owned(),
            "create_page".to_owned(),
        ],
        entity_kinds: vec![KindInfo {
            id: PAGE_KIND.to_owned(),
            label: "Page".to_owned(),
            plural: "Pages".to_owned(),
            monogram: "PG".to_owned(),
            // A full sync lists every page of the configured spaces, so a
            // page that stopped coming back was deleted and may be swept.
            full_sync_exhaustive: true,
            refreshes: true,
            title_stays_in_mirror: false,
            searchable: true,
        }],
        config_schema: config_schema(),
        payload_paths: vec![payload_paths()],
        roles: vec![RoleClaim::new(WIKI, ["doc_content"])],
        source_actions: Vec::new(),
        direct_actions: Vec::new(),
        compares_read: Vec::new(),
        clone_from: Vec::new(),
        url_forms: Vec::new(),
        code_pages: None,
        by_hand_by_default: false,
        passwords: None,
        mirror_listings: Vec::new(),
        web_sign_in: None,
        web_links: None,
        credential_spelling: None,
        undeclared_reasons: std::collections::BTreeMap::new(),
        // `xwiki` resolves already, as the adapter kind typed out; `wiki`
        // is knobas' own alias for its built-in wikis and never reaches an
        // external adapter.
        search_aliases: vec!["xw".to_owned()],
        tree_shape: None,
        tree_sections: None,
        held_shape: None,
    }
}

/// Where a page keeps what knobas reads: all of it in the adapter's own
/// object of the payload ([`crate::page::EXTRA`]), which the sync writes on
/// every page, so the declarations always land. Not XWiki's own `space`
/// field, which is a string: a path into a string reads as the source
/// saying nothing, which no check can tell from a page with no space.
///
/// * The **project** is the page's top-level space (`Tidewater` for
///   `Tidewater.Engineering.Runbook.WebHome`): XWiki's nearest thing to a
///   Confluence space, and what an include or a page link names when it
///   names a space.
/// * The **parent** is the chain of pages above it, outermost first, each
///   answering to its title, which is what the Docs tree and `under:` read.
/// * The **editor** is the display name of whoever made the latest
///   version, which the projection draws too: knobas reads it here when it
///   searches docs, without calling the component.
/// * The **mentions** are the logins the page's body and comments mention,
///   which the Inbox's *mentioned* rule reads (knobas reads no name out of
///   the text).
#[must_use]
pub fn payload_paths() -> KindPaths {
    KindPaths {
        kind: PAGE_KIND.to_owned(),
        project_key: vec![PayloadPath::of([page::EXTRA, "space", "key"])],
        project_name: vec![PayloadPath::of([page::EXTRA, "space", "name"])],
        parent: vec![ParentPath {
            kind: PAGE_KIND.to_owned(),
            at: PayloadPath::of([page::EXTRA, "ancestors"]),
            names: vec![PayloadPath::of(["title"])],
            key: Vec::new(),
        }],
        labels: vec![knobas_adapter_sdk::spi::ListPath {
            at: PayloadPath::of([page::EXTRA, "tags"]),
            entry: PayloadPath::of(Vec::<String>::new()),
        }],
        editor_name: vec![PayloadPath::of([page::EXTRA, "editor"])],
        mentions: vec![knobas_adapter_sdk::spi::ListPath {
            at: PayloadPath::of([page::EXTRA, "mentions"]),
            entry: PayloadPath::of(Vec::<String>::new()),
        }],
        ..KindPaths::default()
    }
}

/// The JSON Schema the Add-source form is generated from. No secret goes
/// here: the password lives in the OS keychain.
#[must_use]
pub fn config_schema() -> serde_json::Value {
    serde_json::json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["username"],
        "properties": {
            "username": {
                "type": "string",
                "title": "Username",
                "description": "Your XWiki login. The password goes in the credential field; knobas sends both as HTTP basic auth to this wiki only."
            },
            "wiki": {
                "type": "string", "default": "xwiki", "title": "Wiki",
                "description": "The wiki to read, for a farm. `xwiki` is the main wiki."
            },
            "spaces": {
                "type": "array", "default": [], "title": "Spaces",
                "description": "Top-level spaces to sync, e.g. Tidewater. Leave empty to sync every space whose pages are not hidden.",
                "items": { "type": "string", "minLength": 1 }
            },
            "page_size": {
                "type": "integer", "minimum": 1, "maximum": 100, "default": 50,
                "title": "Pages per request"
            },
            // The host paces this source's requests at these, and the
            // source's page offers them. Every page costs four requests and
            // XWiki renders one of them, so five a second, as knobas paces
            // its own wikis.
            "rate_per_sec": {
                "type": "integer", "minimum": 1, "default": 5,
                "title": "Requests per second",
                "description": "How fast knobas sends this wiki's requests."
            },
            "rate_burst": {
                "type": "integer", "minimum": 1, "default": 10,
                "title": "Request burst",
                "description": "How many requests knobas sends at once before pacing them."
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The checks install runs on the descriptor alone: every claimed role
    /// is covered by the kinds, paths and reads declared.
    #[test]
    fn the_wiki_claim_is_covered() {
        let d = descriptor("tidewiki", "Tidewater wiki");
        knobas_adapter_sdk::spi::role::check(&d).expect("the wiki claim is covered");
    }

    /// What a wiki takes up of 1.8.0 passes the checks install and the
    /// battery hold a descriptor to: the editor's path on the page kind
    /// only, the search aliases spelled as knobas reads them and none of
    /// them a built-in's (`wiki` is Confluence's and XWiki's alike, so
    /// `in:wiki` never reaches this adapter).
    #[test]
    fn the_editor_path_and_the_search_alias_pass_install_s_checks() {
        let d = descriptor("tidewiki", "Tidewater wiki");
        knobas_adapter_sdk::spi::docs::check_editor_name(&d)
            .expect("the editor path is well formed");
        knobas_adapter_sdk::spi::search_aliases::check(&d).expect("the aliases are well spelled");
        assert_eq!(d.payload_paths[0].editor_name.len(), 1);
        assert_eq!(d.search_aliases, ["xw"]);
    }

    /// The default rate, declared where the host reads it: the `default`
    /// of `rate_per_sec` and `rate_burst` in the config schema, which the
    /// source's page offers for the reader to change.
    #[test]
    fn the_default_rate_is_declared_in_the_config_schema() {
        let schema = config_schema();
        let default = |key: &str| schema["properties"][key]["default"].as_u64();
        assert_eq!(default("rate_per_sec"), Some(5));
        assert_eq!(default("rate_burst"), Some(10));
        assert_eq!(schema["properties"]["rate_per_sec"]["minimum"], 1);
    }

    /// The declared editor path finds, on a page payload, the editor the
    /// projection draws: knobas reads it there without calling the
    /// component, and the docs contract holds the two equal on every page.
    #[test]
    fn the_editor_path_finds_the_editor_the_projection_draws() {
        fn at<'a>(v: &'a serde_json::Value, p: &PayloadPath) -> Option<&'a serde_json::Value> {
            p.0.iter().try_fold(v, |v, seg| v.get(seg))
        }
        let extra = crate::page::Extra {
            editor: Some("Mara Lindqvist".into()),
            ..Default::default()
        };
        let payload = serde_json::json!({
            "content": "A page.",
            "majorVersion": 2,
            "modifier": "XWiki.MaraLindqvist",
            page::EXTRA: extra,
        });
        let path = &payload_paths().editor_name[0];
        let drawn = crate::docs::project(PAGE_KIND, &payload).expect("a page");
        assert_eq!(
            at(&payload, path).and_then(|v| v.as_str()),
            Some("Mara Lindqvist")
        );
        assert_eq!(drawn.editor_name.as_deref(), Some("Mara Lindqvist"));

        // A payload synced before the field existed names no editor either way.
        let mut old = payload.clone();
        old[page::EXTRA].as_object_mut().unwrap().remove("editor");
        assert_eq!(at(&old, path), None);
        assert_eq!(
            crate::docs::project(PAGE_KIND, &old).unwrap().editor_name,
            None
        );
    }

    /// Every declared path lands on a page payload the sync writes. The
    /// payload's top-level `space` is XWiki's string, so a path through it
    /// would read as nothing on every page.
    #[test]
    fn the_declared_paths_land_on_a_page_payload() {
        fn at<'a>(v: &'a serde_json::Value, p: &PayloadPath) -> Option<&'a serde_json::Value> {
            p.0.iter().try_fold(v, |v, seg| v.get(seg))
        }
        let extra = crate::page::Extra {
            space: crate::page::Space {
                key: "T".into(),
                name: "Team".into(),
            },
            ancestors: vec![crate::page::Ancestor {
                full_name: "T.WebHome".into(),
                title: "Team".into(),
            }],
            tags: vec!["x".into()],
            mentions: vec!["MaraLindqvist".into()],
            ..Default::default()
        };
        let payload = serde_json::json!({ "space": "T.Sub", page::EXTRA: extra });
        let paths = payload_paths();
        assert_eq!(
            at(&payload, &paths.project_key[0]).and_then(|v| v.as_str()),
            Some("T")
        );
        assert_eq!(
            at(&payload, &paths.project_name[0]).and_then(|v| v.as_str()),
            Some("Team")
        );
        assert!(at(&payload, &paths.parent[0].at).is_some_and(|v| v.is_array()));
        assert!(at(&payload, &paths.labels[0].at).is_some_and(|v| v.is_array()));
        assert_eq!(
            at(&payload, &paths.mentions[0].at),
            Some(&serde_json::json!(["MaraLindqvist"]))
        );

        // A page that mentions no one still carries the list, which the
        // role data check reads on every page.
        let none = serde_json::json!({ page::EXTRA: crate::page::Extra::default() });
        assert_eq!(
            at(&none, &paths.mentions[0].at),
            Some(&serde_json::json!([]))
        );
    }
}
