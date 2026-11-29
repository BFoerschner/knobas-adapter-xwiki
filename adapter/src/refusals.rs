//! The writes the login may not make on a page, and why: what knobas draws
//! disabled, with the reason beside it, instead of a write that fails once
//! it is sent (knobas 1.8.0, `refused_writes`).
//!
//! XWiki's REST API says nothing of rights. Its live table results page
//! (`XWiki.LiveTableResults`, in every XWiki Standard flavor) does: each
//! row says whether the current user may edit the page (`doc_hasedit`), as
//! XWiki's own rights check answers it, page rules, space rules and groups
//! included. It is a read, one request per page asked about.
//!
//! Only `update_page` is answered. A comment needs XWiki's *comment*
//! right, which a login may hold on a page it may not edit, and a new page
//! is governed by the rights of the space it goes in, not of the page it
//! goes under; the table says neither, so those asks get no verdict and
//! are drawn as before. A wiki without the page (a flavor that removed
//! it), or a page the table does not list, gets no verdict either.

use std::collections::BTreeMap;

use knobas_adapter_sdk::spi::grants::{RefusedWrite, WriteAsk};
use serde_json::Value;

/// The one write the table's answer speaks for.
pub const UPDATE_PAGE: &str = "update_page";

/// The path and query of the table's row for `full_name`. The table
/// filters a column by a substring, so its answer may hold other pages
/// too: [`may_edit`] picks the row of this one.
#[must_use]
pub fn table_query(full_name: &str) -> String {
    format!(
        "/bin/get/XWiki/LiveTableResults?outputSyntax=plain&collist=doc.fullName\
         &queryFilters=currentlanguage&offset=1&limit=50&reqNo=1&doc.fullName={}",
        crate::api::encode(full_name)
    )
}

/// Whether the table's `answer` says the current user may edit
/// `full_name`; `None` when it lists no such page.
#[must_use]
pub fn may_edit(answer: &Value, full_name: &str) -> Option<bool> {
    answer
        .get("rows")?
        .as_array()?
        .iter()
        .find(|row| row.get("doc_fullName").and_then(Value::as_str) == Some(full_name))?
        .get("doc_hasedit")?
        .as_bool()
}

/// The pages `asks` asks to edit, by entity, for the source `source_id`:
/// the full names to look up.
#[must_use]
pub fn pages_asked<'a>(asks: &'a [WriteAsk], source_id: &str) -> Vec<(&'a str, &'a str)> {
    let mut pages: Vec<(&str, &str)> = Vec::new();
    for ask in asks.iter().filter(|ask| ask.op == UPDATE_PAGE) {
        let Some(full_name) = ask
            .entity
            .strip_prefix(source_id)
            .and_then(|rest| rest.strip_prefix(':'))
            .filter(|name| !name.is_empty())
        else {
            continue;
        };
        if !pages.iter().any(|(entity, _)| *entity == ask.entity) {
            pages.push((ask.entity.as_str(), full_name));
        }
    }
    pages
}

/// The refusals among `asks`, given whether `login` may edit each page
/// looked up (by entity; a page missing from `editable` gets no verdict).
/// A field of `update_page` is refused with the write: XWiki tells none
/// apart.
#[must_use]
pub fn refused(
    asks: &[WriteAsk],
    editable: &BTreeMap<String, bool>,
    login: &str,
) -> Vec<RefusedWrite> {
    asks.iter()
        .filter(|ask| ask.op == UPDATE_PAGE)
        .filter(|ask| editable.get(&ask.entity) == Some(&false))
        .map(|ask| RefusedWrite::of(ask, format!("XWiki does not let {login} edit this page.")))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table() -> Value {
        // Shaped as XWiki 17.10's answer, cut to the fields read.
        serde_json::json!({
            "reqNo": 1, "totalrows": 3, "returnedrows": 3, "offset": 1,
            "rows": [
                { "doc_fullName": "Tidewater.Engineering.PaymentsArchitectureOverview.WebHome", "doc_hasedit": false },
                { "doc_fullName": "Tidewater.Engineering.WebHome", "doc_hasedit": true },
                { "doc_fullName": "Other.Tidewater.Engineering.WebHome", "doc_hasedit": false },
            ]
        })
    }

    #[test]
    fn the_table_s_row_of_the_page_says_whether_it_may_be_edited() {
        let answer = table();
        assert_eq!(
            may_edit(
                &answer,
                "Tidewater.Engineering.PaymentsArchitectureOverview.WebHome"
            ),
            Some(false)
        );
        assert_eq!(
            may_edit(&answer, "Tidewater.Engineering.WebHome"),
            Some(true)
        );
        assert_eq!(
            may_edit(&answer, "Tidewater.WebHome"),
            None,
            "a page not listed"
        );
        assert_eq!(
            may_edit(&serde_json::json!("<html>"), "Tidewater.WebHome"),
            None
        );
    }

    #[test]
    fn the_query_names_the_page_encoded_as_a_value() {
        let q = table_query("A.Page Name.WebHome");
        assert!(q.starts_with("/bin/get/XWiki/LiveTableResults?"));
        assert!(q.contains("collist=doc.fullName&"));
        assert!(q.ends_with("&doc.fullName=A.Page%20Name.WebHome"));
    }

    #[test]
    fn only_an_edit_of_a_page_of_this_source_is_looked_up_once() {
        let asks = [
            WriteAsk::new("tidewiki:A.WebHome", "update_page"),
            WriteAsk::new("tidewiki:A.WebHome", "comment"),
            WriteAsk::new("tidewiki:A.WebHome", "create_page"),
            WriteAsk {
                field: Some("body".into()),
                ..WriteAsk::new("tidewiki:A.WebHome", "update_page")
            },
            WriteAsk::new("tidewiki:B.WebHome", "update_page"),
            WriteAsk::new("other:A.WebHome", "update_page"),
        ];
        assert_eq!(
            pages_asked(&asks, "tidewiki"),
            [
                ("tidewiki:A.WebHome", "A.WebHome"),
                ("tidewiki:B.WebHome", "B.WebHome")
            ]
        );
    }

    #[test]
    fn a_page_the_login_may_not_edit_refuses_its_edit_with_the_reason() {
        let asks = [
            WriteAsk::new("tidewiki:Locked.WebHome", "update_page"),
            WriteAsk::new("tidewiki:Locked.WebHome", "comment"),
            WriteAsk::new("tidewiki:Locked.WebHome", "create_page"),
            WriteAsk::new("tidewiki:Open.WebHome", "update_page"),
            WriteAsk::new("tidewiki:Unlisted.WebHome", "update_page"),
        ];
        let editable = BTreeMap::from([
            ("tidewiki:Locked.WebHome".to_owned(), false),
            ("tidewiki:Open.WebHome".to_owned(), true),
        ]);
        let refused = refused(&asks, &editable, "MaraLindqvist");
        assert_eq!(refused.len(), 1);
        assert_eq!(refused[0].entity, "tidewiki:Locked.WebHome");
        assert_eq!(refused[0].op, "update_page");
        assert_eq!(
            refused[0].reason,
            "XWiki does not let MaraLindqvist edit this page."
        );
    }
}
