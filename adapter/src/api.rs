//! XWiki's REST API (`<base>/rest/…`) and its renderer (`<base>/bin/get/…`),
//! as far as this adapter reads and writes them.
//!
//! `base` is the XWiki web application's root, as the reader typed it:
//! `https://wiki.example.com/xwiki`, or the host alone for an XWiki
//! deployed at the server's root. Every request goes through the SDK's
//! HTTP client ([`knobas_adapter_sdk::http`]): the host attaches the
//! credential, paces the requests and answers each fault the way it does
//! for knobas' own adapters, and the client reads a status into the fault
//! classes (401 and 403 the credential's, a 404 a protocol error carrying
//! it, a write that got no answer unconfirmed).

use knobas_adapter_sdk::SourceError;
use knobas_adapter_sdk::http::{self, Request, Response};
use serde::Deserialize;
use serde_json::Value;

use crate::page;

/// One configured wiki.
pub struct Client {
    /// The web app root, no trailing slash.
    pub base: String,
    /// The SDK's client for `base`.
    http: http::Client,
    /// The wiki of a farm; `xwiki` is the main one.
    pub wiki: String,
    /// Results per listing request.
    pub page_size: u32,
    /// The configured login, which every listing must be served as
    /// ([`Client::listing`]); `None` holds no listing to a login.
    login: Option<String>,
}

/// A page as a listing names it.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Summary {
    pub full_name: String,
    #[serde(default)]
    pub title: Option<String>,
}

/// One modification, newest first.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Modification {
    pub page_id: String,
    pub modified: i64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Summaries {
    #[serde(default)]
    page_summaries: Vec<Summary>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct History {
    #[serde(default)]
    history_summaries: Vec<Modification>,
}

#[derive(Deserialize)]
struct Comments {
    #[serde(default)]
    comments: Vec<RestComment>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RestComment {
    id: u64,
    author: Option<String>,
    date: Option<i64>,
    #[serde(default)]
    text: String,
    reply_to: Option<u64>,
}

#[derive(Deserialize)]
struct Tags {
    #[serde(default)]
    tags: Vec<Tag>,
}

#[derive(Deserialize)]
struct Tag {
    name: String,
}

impl Client {
    /// A client for the instance at `base_url`, read leniently: a trailing
    /// slash and a pasted page address (`…/xwiki/bin/view/Main/`) are cut.
    #[must_use]
    pub fn new(base_url: &str, wiki: &str, page_size: u32) -> Self {
        let mut base = base_url.trim().trim_end_matches('/').to_owned();
        if let Some(at) = base.find("/bin/") {
            base.truncate(at);
        }
        if let Some(at) = base.find("/rest/") {
            base.truncate(at);
        }
        Self {
            http: http::Client::new(&base),
            base,
            wiki: wiki.to_owned(),
            page_size: page_size.clamp(1, 100),
            login: None,
        }
    }

    /// The client, holding every listing to `login`, the configured one
    /// ([`Client::listing`]). A blank login holds none, and the call has
    /// been refused before it lists anything ([`crate::login`]).
    #[must_use]
    pub fn with_login(mut self, login: Option<&str>) -> Self {
        self.login = login
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .map(str::to_owned);
        self
    }

    /// `scheme://host[:port]` of the instance.
    #[must_use]
    pub fn origin(&self) -> String {
        match self.base.find("://") {
            Some(at) => {
                let after = &self.base[at + 3..];
                let host_end = after.find('/').map_or(self.base.len(), |i| at + 3 + i);
                self.base[..host_end].to_owned()
            }
            None => self.base.clone(),
        }
    }

    /// The path of a resource of the configured wiki, under the base URL.
    fn rest(&self, path: &str) -> String {
        format!("/rest/wikis/{}{path}", encode(&self.wiki))
    }

    /// The REST path of a page: `/spaces/A/spaces/B/pages/C`.
    fn page_path(full_name: &str) -> String {
        let (spaces, name) = page::split(full_name);
        let mut path = String::new();
        for space in spaces {
            path.push_str("/spaces/");
            path.push_str(&encode(&space));
        }
        path.push_str("/pages/");
        path.push_str(&encode(&name));
        path
    }

    fn get(&self, path: &str) -> Result<Response, SourceError> {
        self.http.send(self.http.get(path))
    }

    /// A listing's GET, its answer held to the configured login.
    ///
    /// The login is asked once and kept ([`crate::login`]), so a password
    /// changed in XWiki alone goes unseen until the wiki refuses a request.
    /// A listing never is refused: XWiki serves it as the guest with a
    /// `200` that names only what a guest may see, and the sync would hand
    /// over every other page as deleted. XWiki names the user it served on
    /// every answer to an authenticated request (`XWiki-User`) and on no
    /// other, so the listing's own answer says it, without asking again.
    fn listing(&self, path: &str) -> Result<Response, SourceError> {
        served_as(self.get(path)?, self.login.as_deref())
    }

    /// A GET that answers `None` for a 404.
    fn get_found(&self, path: &str) -> Result<Option<Response>, SourceError> {
        found(self.get(path))
    }

    /// Send a write; its answer must be a success.
    fn write(&self, request: Request) -> Result<Response, SourceError> {
        self.http.send(request)
    }

    /// The server's version, from the REST root.
    ///
    /// # Errors
    ///
    /// The request's fault, or a protocol error naming a base URL that does
    /// not answer as XWiki's REST API.
    pub fn version(&self) -> Result<String, SourceError> {
        let url = self.http.url_for("/rest/");
        let not_xwiki = || {
            SourceError::protocol(format!(
                "{url} does not answer as XWiki's REST API: the base URL is the XWiki web app, \
                 usually ending in /xwiki"
            ))
        };
        let root: Value = self
            .get_found("/rest/")?
            .ok_or_else(not_xwiki)?
            .json()
            .map_err(|_| not_xwiki())?;
        Ok(root
            .get("version")
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .to_owned())
    }

    /// Whom XWiki serves this credential as, `None` for the guest.
    ///
    /// XWiki serves a request whose basic auth fails as the guest, with a
    /// `200`, wherever the wiki lets guests read. So no status says a
    /// password is wrong. What does is the `XWiki-User` header, which XWiki
    /// sets on every response to an authenticated request and on none
    /// other; the wiki's own REST resource is the cheapest to ask.
    ///
    /// # Errors
    ///
    /// The request's fault; a `401` or `403` is unauthorized.
    pub fn current_user(&self) -> Result<Option<String>, SourceError> {
        let response = self.get(&self.rest(""))?;
        Ok(response
            .header("xwiki-user")
            .map(str::trim)
            .filter(|user| !user.is_empty())
            .map(str::to_owned))
    }

    /// Every page whose reference starts with `space` (all pages when
    /// `space` is `None`), through every result page.
    ///
    /// # Errors
    ///
    /// The first request's fault.
    pub fn pages(&self, space: Option<&str>) -> Result<Vec<Summary>, SourceError> {
        let mut out = Vec::new();
        let mut start = 0u32;
        loop {
            let mut path = self.rest(&format!("/pages?start={start}&number={}", self.page_size));
            if let Some(space) = space {
                path.push_str("&space=");
                path.push_str(&encode(space));
            }
            let batch: Summaries = self.listing(&path)?.json()?;
            let n = batch.page_summaries.len();
            out.extend(batch.page_summaries);
            if n < self.page_size as usize {
                return Ok(out);
            }
            start += self.page_size;
        }
    }

    /// Every modification of the wiki since `since` (milliseconds), newest
    /// first.
    ///
    /// # Errors
    ///
    /// The first request's fault.
    pub fn modifications(&self, since: i64) -> Result<Vec<Modification>, SourceError> {
        let mut out = Vec::new();
        let mut start = 0u32;
        loop {
            let path = self.rest(&format!(
                "/modifications?date={since}&start={start}&number={}",
                self.page_size
            ));
            let batch: History = self.listing(&path)?.json()?;
            let n = batch.history_summaries.len();
            out.extend(
                batch
                    .history_summaries
                    .into_iter()
                    .filter(|m| m.modified >= since),
            );
            if n < self.page_size as usize {
                return Ok(out);
            }
            start += self.page_size;
        }
    }

    /// The instant of the wiki's newest modification, `None` for a wiki
    /// with none: where a full sync's cursor starts. Read from the
    /// modification list, the clock an incremental sync reads, and not from
    /// a page record's `modified`, which XWiki may stamp a second earlier
    /// than the version the list names.
    ///
    /// # Errors
    ///
    /// The request's fault.
    pub fn newest_modification(&self) -> Result<Option<i64>, SourceError> {
        let batch: History = self
            .listing(&self.rest("/modifications?start=0&number=1"))?
            .json()?;
        Ok(batch.history_summaries.first().map(|m| m.modified))
    }

    /// One page's record, `None` when the wiki has no such page.
    ///
    /// # Errors
    ///
    /// The request's fault.
    pub fn page(&self, full_name: &str) -> Result<Option<Value>, SourceError> {
        match self.get_found(&self.rest(&Self::page_path(full_name)))? {
            Some(response) => response.json().map(Some),
            None => Ok(None),
        }
    }

    /// One page's comments, oldest first.
    ///
    /// # Errors
    ///
    /// The request's fault.
    pub fn comments(&self, full_name: &str) -> Result<Vec<page::Comment>, SourceError> {
        let path = self.rest(&format!("{}/comments", Self::page_path(full_name)));
        let Some(response) = self.get_found(&path)? else {
            return Ok(Vec::new());
        };
        let comments: Comments = response.json()?;
        Ok(comments
            .comments
            .into_iter()
            .map(|c| page::Comment {
                id: c.id,
                author: c.author,
                date: c.date,
                text: c.text,
                reply_to: c.reply_to,
            })
            .collect())
    }

    /// One page's tags.
    ///
    /// # Errors
    ///
    /// The request's fault.
    pub fn tags(&self, full_name: &str) -> Result<Vec<String>, SourceError> {
        let path = self.rest(&format!("{}/tags", Self::page_path(full_name)));
        let Some(response) = self.get_found(&path)? else {
            return Ok(Vec::new());
        };
        let tags: Tags = response.json()?;
        Ok(tags.tags.into_iter().map(|t| t.name).collect())
    }

    /// One page rendered as annotated HTML, `None` when XWiki answers with
    /// anything but a rendering (a server error from a broken script, a
    /// page it cannot render).
    ///
    /// # Errors
    ///
    /// A transport fault, or a refused credential. XWiki sends a `bin/`
    /// request it serves as the guest, where guests may not view, to its
    /// login form, which the client follows: that is the credential's
    /// fault too, never the page's body.
    pub fn render(&self, full_name: &str) -> Result<Option<String>, SourceError> {
        let (spaces, name) = page::split(full_name);
        let mut path = "/bin/get".to_owned();
        for space in spaces {
            path.push('/');
            path.push_str(&encode(&space));
        }
        path.push('/');
        path.push_str(&encode(&name));
        path.push_str("?xpage=plain&outputSyntax=annotatedhtml&outputSyntaxVersion=5.0");
        rendering(self.http.exchange(self.http.get(&path))?)
    }

    /// A user's display name, `None` when the profile has none.
    ///
    /// # Errors
    ///
    /// The request's fault.
    pub fn user_name(&self, reference: &str) -> Result<Option<String>, SourceError> {
        let path = self.rest(&format!(
            "{}/objects/XWiki.XWikiUsers/0",
            Self::page_path(page::local(reference))
        ));
        let Some(response) = self.get_found(&path)? else {
            return Ok(None);
        };
        let object: Value = response.json()?;
        let property = |name: &str| {
            object
                .get("properties")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .find(|p| p.get("name").and_then(Value::as_str) == Some(name))
                .and_then(|p| p.get("value").and_then(Value::as_str))
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(str::to_owned)
        };
        let name = [property("first_name"), property("last_name")]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join(" ");
        Ok((!name.is_empty()).then_some(name))
    }

    /// The live table's answer at `path` (a [`crate::refusals::table_query`]),
    /// `None` when the wiki answers no table: a 404, or a body that is not
    /// its JSON.
    ///
    /// # Errors
    ///
    /// The request's fault; a `401` or `403` is unauthorized.
    pub fn live_table(&self, path: &str) -> Result<Option<Value>, SourceError> {
        Ok(self
            .get_found(path)?
            .and_then(|response| response.json::<Value>().ok()))
    }

    /// Write a page's title and source, creating it when it does not exist.
    ///
    /// # Errors
    ///
    /// The request's fault. A write is sent once: one that left and got no
    /// answer is unconfirmed, for a person to check.
    pub fn put_page(&self, full_name: &str, title: &str, content: &str) -> Result<(), SourceError> {
        let path = self.rest(&Self::page_path(full_name));
        // JSON, not a form: XWiki asks a form write for its CSRF token, and
        // a JSON one for none (basic auth is no cookie a page could ride).
        let body = serde_json::json!({
            "title": title,
            "syntax": "xwiki/2.1",
            "content": content,
            "comment": "Edited in knobas",
        });
        self.write(self.http.put(&path).json(&body)).map(|_| ())
    }

    /// Add a comment to a page; the answer is the new comment's id.
    ///
    /// # Errors
    ///
    /// The request's fault.
    pub fn post_comment(&self, full_name: &str, text: &str) -> Result<Option<u64>, SourceError> {
        let path = self.rest(&format!("{}/comments", Self::page_path(full_name)));
        let body = serde_json::json!({ "text": text });
        let response = self.write(self.http.post(&path).json(&body))?;
        Ok(serde_json::from_slice::<Value>(&response.body)
            .ok()
            .and_then(|c| c.get("id").and_then(Value::as_u64)))
    }
}

/// `response`, unless `login` is set and XWiki served the request as
/// someone else or as the guest: then the credential's fault.
fn served_as(response: Response, login: Option<&str>) -> Result<Response, SourceError> {
    let Some(login) = login else {
        return Ok(response);
    };
    let served = response
        .header("xwiki-user")
        .map(str::trim)
        .filter(|user| !user.is_empty())
        .map(page::account);
    if served.as_deref() == Some(login) {
        Ok(response)
    } else {
        Err(SourceError::Unauthorized { status: Some(401) })
    }
}

/// A read's answer, `None` for a 404.
fn found(answer: Result<Response, SourceError>) -> Result<Option<Response>, SourceError> {
    match answer {
        Ok(response) => Ok(Some(response)),
        Err(error) if error.status() == Some(404) => Ok(None),
        Err(error) => Err(error),
    }
}

/// A rendering's answer read: the page's HTML, `None` for an answer that is
/// no rendering, and the credential's fault for a refusal or a login form.
fn rendering(response: Response) -> Result<Option<String>, SourceError> {
    match response.status {
        401 | 403 => Err(SourceError::Unauthorized {
            status: Some(response.status),
        }),
        _ if response.url.contains("/bin/login/") => Err(SourceError::unauthorized()),
        200..=299 => Ok(Some(response.text())),
        _ => Ok(None),
    }
}

/// Percent-encode one URL path segment or query value (RFC 3986 unreserved
/// characters pass, every other byte is `%XX`). Not the SDK's
/// `Request::query`, which form-encodes a space as `+`: XWiki reads a path
/// segment, where `+` is a plus.
#[must_use]
pub fn encode(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(byte as char);
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn answer(status: u16, url: &str) -> Response {
        Response {
            status,
            headers: Vec::new(),
            body: b"<p>page</p>".to_vec(),
            url: url.to_owned(),
        }
    }

    #[test]
    fn a_segment_is_encoded_byte_by_byte() {
        assert_eq!(encode("Tidewater"), "Tidewater");
        assert_eq!(encode("On-call handbook"), "On-call%20handbook");
        assert_eq!(encode("a/b.c"), "a%2Fb.c");
        assert_eq!(encode("Zürich"), "Z%C3%BCrich");
    }

    #[test]
    fn a_404_is_no_page_and_other_faults_stay_faults() {
        let not_found = SourceError::Protocol {
            status: Some(404),
            message: "HTTP 404 Not Found".into(),
        };
        assert!(matches!(found(Err(not_found)), Ok(None)));
        assert!(matches!(
            found(Err(SourceError::Unauthorized { status: Some(401) })),
            Err(SourceError::Unauthorized { .. })
        ));
        assert!(found(Ok(answer(200, "http://w/x"))).unwrap().is_some());
    }

    #[test]
    fn a_listing_served_as_anyone_but_the_login_is_the_credential_s_fault() {
        let served = |user: Option<&str>| {
            let mut response = answer(200, "http://w/xwiki/rest/wikis/xwiki/pages");
            if let Some(user) = user {
                response
                    .headers
                    .push(("xwiki-user".to_owned(), user.to_owned()));
            }
            response
        };
        let login = Some("MaraLindqvist");
        assert!(served_as(served(Some("xwiki:XWiki.MaraLindqvist")), login).is_ok());
        assert!(matches!(
            served_as(served(None), login),
            Err(SourceError::Unauthorized { status: Some(401) })
        ));
        assert!(matches!(
            served_as(served(Some("xwiki:XWiki.JonasBecker")), login),
            Err(SourceError::Unauthorized { .. })
        ));
        assert!(served_as(served(None), None).is_ok(), "no login, no hold");
    }

    #[test]
    fn a_rendering_followed_to_the_login_form_is_the_credential_s_fault() {
        let page = "http://w/xwiki/bin/get/A/WebHome?xpage=plain";
        assert_eq!(
            rendering(answer(200, page)).unwrap().as_deref(),
            Some("<p>page</p>")
        );
        assert!(matches!(rendering(answer(500, page)), Ok(None)));
        assert!(matches!(
            rendering(answer(403, page)),
            Err(SourceError::Unauthorized { status: Some(403) })
        ));
        assert!(matches!(
            rendering(answer(
                200,
                "http://w/xwiki/bin/login/XWiki/XWikiLogin?xredirect=%2Fxwiki%2Fbin%2Fget%2FA"
            )),
            Err(SourceError::Unauthorized { .. })
        ));
    }

    #[test]
    fn a_pasted_address_is_cut_to_the_web_app() {
        let c = Client::new("http://wiki.example/xwiki/bin/view/Main/", "xwiki", 50);
        assert_eq!(c.base, "http://wiki.example/xwiki");
        assert_eq!(c.origin(), "http://wiki.example");
        let c = Client::new("https://wiki.example:8443/", "xwiki", 500);
        assert_eq!(c.base, "https://wiki.example:8443");
        assert_eq!(c.origin(), "https://wiki.example:8443");
        assert_eq!(c.page_size, 100);
    }

    #[test]
    fn a_nested_page_has_one_spaces_segment_per_space() {
        assert_eq!(
            Client::page_path("Tidewater.Engineering.WebHome"),
            "/spaces/Tidewater/spaces/Engineering/pages/WebHome"
        );
        assert_eq!(
            Client::page_path(r"A\.B.Page Name"),
            "/spaces/A.B/pages/Page%20Name"
        );
    }
}
