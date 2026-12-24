//! Posts, targets, validation, publishing with retries.

use rusqlite::params;
use serde_json::{Map, Value};

use crate::accounts::{build_ctx, get_account, mark_account, to_media};
use crate::db::{self, PostRow, TargetRow};
use crate::insights::get_idea;
use crate::manual;
use crate::platforms;
use crate::providers;
use crate::util::{arg_strs, bail, iso, js_string, json_or, new_id, now, permanent, Error, Obj, Result};
use crate::validate::{check, Check, Media};

const MAX_ATTEMPTS: i64 = 5;

/// One target as given by the agent, with the account id resolved.
pub struct TargetInput {
    pub account_id: String,
    pub content: Option<String>,
    pub media_ids: Option<Vec<String>>,
    pub options: Value,
}

/// The post fields of a tool call (content, media_ids, options, targets, idea_id).
pub struct PostInput<'a>(pub &'a Value);

impl PostInput<'_> {
    fn content(&self) -> String {
        match self.0.get("content") {
            None | Some(Value::Null) => String::new(),
            Some(v) => js_string(v),
        }
    }
    fn media_json(&self) -> String {
        serde_json::to_string(&arg_strs(self.0, "media_ids").unwrap_or_default()).unwrap_or_else(|_| "[]".into())
    }
    fn options_json(&self) -> String {
        match self.0.get("options") {
            None | Some(Value::Null) => "{}".into(),
            Some(v) => v.to_string(),
        }
    }
}

/// A product or campaign label: trimmed, lower case, empty means none.
fn label(v: &Value) -> Option<String> {
    match v {
        Value::Null => None,
        other => {
            let t = js_string(other).trim().to_lowercase();
            if t.is_empty() {
                None
            } else {
                Some(t)
            }
        }
    }
}

fn empty_obj() -> Value {
    Value::Object(Map::new())
}

/// Resolve the effective text, media and options of one target.
fn effective(
    post_content: &str,
    post_media: &str,
    post_options: &str,
    t_content: Option<&str>,
    t_media: Option<&str>,
    t_options: &str,
    platform: &str,
) -> (String, Vec<String>, Value) {
    let post_opts = json_or(Some(post_options), empty_obj());
    let mut merged = Map::new();
    if let Some(o) = post_opts.as_object() {
        for (k, v) in o {
            if !v.is_object() {
                merged.insert(k.clone(), v.clone());
            }
        }
        if let Some(per) = o.get(platform).and_then(|v| v.as_object()) {
            for (k, v) in per {
                merged.insert(k.clone(), v.clone());
            }
        }
    }
    if let Some(t) = json_or(Some(t_options), empty_obj()).as_object() {
        for (k, v) in t {
            merged.insert(k.clone(), v.clone());
        }
    }
    let post_media_ids = json_or(Some(post_media), Value::Array(vec![]));
    let media = match t_media {
        Some(m) => json_or(Some(m), post_media_ids),
        None => post_media_ids,
    };
    let ids = media.as_array().map(|a| a.iter().map(js_string).collect()).unwrap_or_default();
    (t_content.unwrap_or(post_content).to_string(), ids, Value::Object(merged))
}

/// Validate one target; returns `{account, platform, ok, errors, warnings, chars, maxChars}`.
fn validate_target(
    post: (&str, &str, &str),
    account_id: &str,
    t_content: Option<&str>,
    t_media: Option<&str>,
    t_options: &str,
) -> Result<(String, Check, String)> {
    let a = get_account(account_id)?;
    let p = platforms::get(&a.platform)?;
    let (text, media_ids, options) = effective(post.0, post.1, post.2, t_content, t_media, t_options, &a.platform);
    let rows = to_media(&media_ids)?;
    let media: Vec<Media> = rows.iter().map(Media::new).collect();
    Ok((a.label(), check(&a.platform, p.limits(), &text, &media, &options), a.platform.clone()))
}

fn norm_targets(input: &Value) -> Result<Vec<TargetInput>> {
    let list = input.get("targets").and_then(|v| v.as_array()).filter(|a| !a.is_empty());
    let Some(list) = list else { bail!("Give at least one target account") };
    list.iter()
        .map(|t| {
            let (id, content, media, options) = match t {
                Value::Object(_) => (
                    t.get("account_id").map(js_string).unwrap_or_else(|| "undefined".into()),
                    t.get("content").filter(|v| !v.is_null()).map(js_string),
                    arg_strs(t, "media_ids"),
                    t.get("options").filter(|v| !v.is_null()).cloned().unwrap_or_else(empty_obj),
                ),
                other => (js_string(other), None, None, empty_obj()),
            };
            Ok(TargetInput {
                account_id: get_account(&id)?.id,
                content,
                media_ids: media,
                options,
            })
        })
        .collect()
}

fn checks_json(checks: &[(String, Check, String)]) -> Value {
    Value::Array(checks.iter().map(|(acc, c, p)| c.to_json(acc, p)).collect())
}

fn fails_message(checks: &[(String, Check, String)]) -> Option<String> {
    let bad: Vec<String> = checks
        .iter()
        .filter(|c| !c.1.ok)
        .map(|(acc, c, _)| format!("- {acc}: {}", c.errors.join("; ")))
        .collect();
    if bad.is_empty() {
        None
    } else {
        Some(format!("Post fails validation:\n{}", bad.join("\n")))
    }
}

fn validate_input(input: &Value) -> Result<Vec<(String, Check, String)>> {
    let pi = PostInput(input);
    let (content, media, options) = (pi.content(), pi.media_json(), pi.options_json());
    norm_targets(input)?
        .iter()
        .map(|t| {
            let tm = t.media_ids.as_ref().map(|m| serde_json::to_string(m).unwrap_or_default());
            validate_target(
                (&content, &media, &options),
                &t.account_id,
                t.content.as_deref(),
                tm.as_deref(),
                &t.options.to_string(),
            )
        })
        .collect()
}

/// Check a post against every target's limits without saving anything.
pub fn validate_post(input: &Value) -> Result<Value> {
    Ok(checks_json(&validate_input(input)?))
}

pub fn create_post(input: &Value, status: &str, at: Option<i64>, force: bool) -> Result<Value> {
    let checks = validate_input(input)?;
    if status == "scheduled" && !force {
        if let Some(m) = fails_message(&checks) {
            bail!("{m}");
        }
    }
    let id = new_id("post");
    let ts = now();
    let at = if status == "scheduled" { Some(at.unwrap_or(ts)) } else { None };
    let pi = PostInput(input);
    let idea_id = input.get("idea_id").filter(|v| crate::util::truthy(Some(v))).map(js_string);
    if let Some(i) = &idea_id {
        get_idea(i)?;
    }
    let product = input.get("product").and_then(label);
    let campaign = input.get("campaign").and_then(label);
    let targets = norm_targets(input)?;
    db::tx(false, |c| {
        c.execute(
            "INSERT INTO posts (id, status, content, media, options, scheduled_at, created_at, updated_at, idea_id, product, campaign) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            params![id, status, pi.content(), pi.media_json(), pi.options_json(), at, ts, ts, idea_id, product, campaign],
        )?;
        insert_targets(c, &id, &targets, at)
    })?;
    Ok(Obj::new().set("post", get_post(&id)?).set("checks", checks_json(&checks)).build())
}

fn insert_targets(c: &rusqlite::Connection, post_id: &str, targets: &[TargetInput], at: Option<i64>) -> Result<()> {
    for t in targets {
        c.execute(
            "INSERT INTO targets (id, post_id, account_id, content, media, options, status, next_attempt_at) VALUES (?, ?, ?, ?, ?, ?, 'pending', ?)",
            params![
                new_id("tgt"),
                post_id,
                t.account_id,
                t.content,
                t.media_ids.as_ref().map(|m| serde_json::to_string(m).unwrap_or_default()),
                t.options.to_string(),
                at
            ],
        )?;
    }
    Ok(())
}

fn post_row(id: &str) -> Result<Option<PostRow>> {
    db::with(|c| db::opt_row(c, &format!("SELECT {} FROM posts WHERE id = ?", PostRow::COLS), [id], PostRow::from))
}

#[derive(Clone)]
struct TargetWithAccount {
    t: TargetRow,
    platform: String,
    name: String,
    handle: Option<String>,
    manual: bool,
}

impl TargetWithAccount {
    /// Targets joined with their account; append a WHERE clause.
    fn select() -> String {
        format!(
            "SELECT {}, a.platform, a.name, a.handle, COALESCE(json_extract(a.meta, '$.mode') = 'manual', 0) FROM targets t JOIN accounts a ON a.id = t.account_id",
            TargetRow::COLS
        )
    }
    fn from(r: &rusqlite::Row) -> rusqlite::Result<Self> {
        Ok(TargetWithAccount {
            t: TargetRow::from(r)?,
            platform: r.get(13)?,
            name: r.get(14)?,
            handle: r.get(15)?,
            manual: r.get(16)?,
        })
    }
    fn effective(&self, p: &PostRow) -> (String, Vec<String>, Value) {
        effective(
            &p.content,
            &p.media,
            &p.options,
            self.t.content.as_deref(),
            self.t.media.as_deref(),
            &self.t.options,
            &self.platform,
        )
    }
    /// The composer link, while the owner still has to post this target by hand.
    fn compose(&self, text: &str, options: &Value) -> Option<Value> {
        (self.manual && ["pending", "ready"].contains(&self.t.status.as_str())).then(|| manual::compose(text, options))
    }
}

/// What a reminder needs about a target that is still ready: post id, platform, handle, text, number
/// of thread parts, number of media. None when it is no longer waiting.
pub(crate) fn ready_target(target_id: &str) -> Result<Option<(String, String, String, String, usize, usize)>> {
    db::with(|c| {
        let sql = format!("{} WHERE t.id = ? AND t.status = 'ready'", TargetWithAccount::select());
        let Some(ta) = db::opt_row(c, &sql, [target_id], TargetWithAccount::from)? else {
            return Ok(None);
        };
        let Some(p) = db::opt_row(c, &format!("SELECT {} FROM posts WHERE id = ?", PostRow::COLS), [&ta.t.post_id], PostRow::from)? else {
            return Ok(None);
        };
        let (text, media, options) = ta.effective(&p);
        let parts = 1 + options.get("thread").and_then(|t| t.as_array()).map_or(0, |t| t.len());
        Ok(Some((p.id, ta.platform, ta.handle.unwrap_or(ta.name), text, parts, media.len())))
    })
}

/// Posts whose time (scheduled, else created) falls in [from, to), with every target's effective text,
/// media and options: the data behind the calendar page. `ready` has the posts waiting to be posted by
/// hand, whatever their date.
pub fn calendar_data(from: i64, to: i64) -> Result<Value> {
    db::with(|c| {
        let posts = db::rows(
            c,
            &format!(
                "SELECT {} FROM posts WHERE COALESCE(scheduled_at, created_at) >= ? AND COALESCE(scheduled_at, created_at) < ? ORDER BY COALESCE(scheduled_at, created_at) LIMIT 2000",
                PostRow::COLS
            ),
            params![from, to],
            PostRow::from,
        )?;
        let accounts = db::rows(c, "SELECT id, platform, name, handle, status FROM accounts ORDER BY platform, name", [], |r| {
            Ok(Obj::new()
                .set("id", r.get::<_, String>(0)?)
                .set("platform", r.get::<_, String>(1)?)
                .set("name", r.get::<_, String>(2)?)
                .set("handle", r.get::<_, Option<String>>(3)?)
                .set("status", r.get::<_, String>(4)?)
                .build())
        })?;
        let ready = db::rows(
            c,
            &format!(
                "SELECT {} FROM posts WHERE id IN (SELECT post_id FROM targets WHERE status = 'ready') ORDER BY scheduled_at LIMIT 200",
                PostRow::COLS
            ),
            [],
            PostRow::from,
        )?;
        let all = |list: &[PostRow]| list.iter().map(|p| calendar_post(c, p)).collect::<Result<Vec<Value>>>();
        Ok(Obj::new()
            .set("accounts", accounts)
            .set("posts", all(&posts)?)
            .set("ready", all(&ready)?)
            .build())
    })
}

fn calendar_post(c: &rusqlite::Connection, p: &PostRow) -> Result<Value> {
    let targets = db::rows(
        c,
        &format!("{} WHERE t.post_id = ?", TargetWithAccount::select()),
        [&p.id],
        TargetWithAccount::from,
    )?;
    let mut ts = Vec::with_capacity(targets.len());
    for ta in &targets {
        let (text, ids, options) = ta.effective(p);
        let t = &ta.t;
        ts.push(
            Obj::new()
                .set("account_id", t.account_id.clone())
                .set("platform", ta.platform.clone())
                .set("name", ta.name.clone())
                .set("handle", ta.handle.clone())
                .set("status", t.status.clone())
                .opt("manual", ta.manual.then_some(true))
                .opt("compose", ta.compose(&text, &options))
                .set("text", text)
                .set("media", calendar_media(c, &ids)?)
                .set("options", options)
                .opt("max_chars", platforms::get(&ta.platform).ok().and_then(|pl| pl.limits()["maxChars"].as_i64()))
                .opt("url", t.remote_url.clone())
                .opt("error", t.error.clone())
                .opt("published_at", t.published_at.map(iso))
                .build(),
        );
    }
    Ok(Obj::new()
        .set("id", p.id.clone())
        .set("status", p.status.clone())
        .set("at", iso(p.scheduled_at.unwrap_or(p.created_at)))
        .set("scheduled", p.scheduled_at.is_some())
        .opt("product", p.product.clone())
        .opt("campaign", p.campaign.clone())
        .set("targets", ts)
        .build())
}

fn calendar_media(c: &rusqlite::Connection, ids: &[String]) -> Result<Vec<Value>> {
    let mut out = Vec::new();
    for id in ids {
        let row = db::opt_row(c, "SELECT mime, url, alt, filename FROM media WHERE id = ?", [id], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<String>>(2)?,
                r.get::<_, String>(3)?,
            ))
        })?;
        if let Some((mime, url, alt, filename)) = row {
            out.push(
                Obj::new()
                    .set("id", id.clone())
                    .set("url", url)
                    .set("kind", crate::media::kind_of(&mime))
                    .set("mime", mime)
                    .opt("alt", alt)
                    .set("filename", filename)
                    .build(),
            );
        }
    }
    Ok(out)
}

pub fn get_post(id: &str) -> Result<Value> {
    let (p, targets) = db::with(|c| {
        let Some(p) = db::opt_row(c, &format!("SELECT {} FROM posts WHERE id = ?", PostRow::COLS), [id], PostRow::from)? else {
            bail!("Unknown post {id}");
        };
        let targets = db::rows(c, &format!("{} WHERE post_id = ?", TargetWithAccount::select()), [id], TargetWithAccount::from)?;
        Ok((p, targets))
    })?;
    Ok(post_json(&p, &targets))
}

fn post_json(p: &PostRow, targets: &[TargetWithAccount]) -> Value {
    let targets: Vec<Value> = targets
        .iter()
        .map(|ta| {
            let t = &ta.t;
            let (text, _, options) = ta.effective(p);
            Obj::new()
                .set("id", t.id.clone())
                .set("account_id", t.account_id.clone())
                .set("account", format!("{}:{}", ta.platform, ta.handle.as_deref().unwrap_or(&ta.name)))
                .set("status", t.status.clone())
                .opt("manual", ta.manual.then_some(true))
                .opt("compose", ta.compose(&text, &options))
                .opt("content", t.content.clone())
                .opt(
                    "media_ids",
                    t.media.as_deref().filter(|m| !m.is_empty()).map(|m| json_or(Some(m), Value::Array(vec![]))),
                )
                .set("options", json_or(Some(&t.options), empty_obj()))
                .set("attempts", t.attempts)
                .opt(
                    "next_attempt_at",
                    if t.status == "pending" {
                        t.next_attempt_at.filter(|x| *x != 0).map(iso)
                    } else {
                        None
                    },
                )
                .opt("remote_id", t.remote_id.clone())
                .opt("url", t.remote_url.clone())
                .opt("error", t.error.clone())
                .opt("published_at", t.published_at.filter(|x| *x != 0).map(iso))
                .build()
        })
        .collect();
    Obj::new()
        .set("id", p.id.clone())
        .set("status", p.status.clone())
        .set("content", p.content.clone())
        .set("media_ids", json_or(Some(&p.media), Value::Array(vec![])))
        .set("options", json_or(Some(&p.options), empty_obj()))
        .set("scheduled_at", p.scheduled_at.filter(|x| *x != 0).map(iso))
        .opt("idea_id", p.idea_id.clone())
        .opt("product", p.product.clone())
        .opt("campaign", p.campaign.clone())
        .set("created_at", iso(p.created_at))
        .set("targets", targets)
        .build()
}

/// Filters shared by list_posts and bulk_posts.
#[derive(Default)]
pub struct PostFilter {
    pub status: Option<String>,
    pub from: Option<i64>,
    pub to: Option<i64>,
    pub account_id: Option<String>,
    pub product: Option<String>,
    pub campaign: Option<String>,
    pub limit: Option<i64>,
    /// Keep the whole text instead of the 200-character preview.
    pub full: bool,
}

pub fn list_posts(f: PostFilter) -> Result<Value> {
    let PostFilter {
        status,
        from,
        to,
        account_id,
        product,
        campaign,
        limit,
        full,
    } = f;
    let mut wh: Vec<&str> = vec![];
    let mut args: Vec<rusqlite::types::Value> = vec![];
    if let Some(p) = product.as_ref().and_then(|v| label(&Value::String(v.clone()))) {
        if p == "none" {
            wh.push("p.product IS NULL");
        } else {
            wh.push("p.product = ?");
            args.push(p.into());
        }
    }
    if let Some(c) = campaign.as_ref().and_then(|v| label(&Value::String(v.clone()))) {
        if c == "none" {
            wh.push("p.campaign IS NULL");
        } else {
            wh.push("p.campaign = ?");
            args.push(c.into());
        }
    }
    if let Some(s) = status.filter(|s| !s.is_empty()) {
        wh.push("p.status = ?");
        args.push(s.into());
    }
    if let Some(f) = from.filter(|x| *x != 0) {
        wh.push("COALESCE(p.scheduled_at, p.created_at) >= ?");
        args.push(f.into());
    }
    if let Some(t) = to.filter(|x| *x != 0) {
        wh.push("COALESCE(p.scheduled_at, p.created_at) < ?");
        args.push(t.into());
    }
    if let Some(a) = account_id.filter(|s| !s.is_empty()) {
        wh.push("EXISTS (SELECT 1 FROM targets t WHERE t.post_id = p.id AND t.account_id = ?)");
        args.push(get_account(&a)?.id.into());
    }
    args.push(limit.unwrap_or(if full { 200 } else { 50 }).into());
    let w = if wh.is_empty() {
        String::new()
    } else {
        format!("WHERE {}", wh.join(" AND "))
    };
    let sql = format!("SELECT p.id FROM posts p {w} ORDER BY COALESCE(p.scheduled_at, p.created_at) DESC LIMIT ?");
    // The TS version calls getPost per row, and each one scans `targets` (no index on post_id).
    // Here all targets of the page come from one scan; the output is the same.
    let (posts, targets) = db::with(|c| {
        let ids = db::rows(c, &sql, rusqlite::params_from_iter(args.iter()), |r| r.get::<_, String>(0))?;
        if ids.is_empty() {
            return Ok((vec![], vec![]));
        }
        let marks = vec!["?"; ids.len()].join(",");
        let posts = db::rows(
            c,
            &format!("SELECT {} FROM posts WHERE id IN ({marks})", PostRow::COLS),
            rusqlite::params_from_iter(ids.iter()),
            PostRow::from,
        )?;
        let targets = db::rows(
            c,
            &format!("{} WHERE post_id IN ({marks})", TargetWithAccount::select()),
            rusqlite::params_from_iter(ids.iter()),
            TargetWithAccount::from,
        )?;
        // Keep the page order of `ids`.
        let posts: Vec<PostRow> = ids.iter().filter_map(|id| posts.iter().find(|p| &p.id == id).cloned()).collect();
        Ok((posts, targets))
    })?;
    let mut out = vec![];
    for post in &posts {
        let mine: Vec<_> = targets.iter().filter(|t| t.t.post_id == post.id).cloned().collect();
        let mut p = post_json(post, &mine);
        if let (false, Some(Value::String(content))) = (full, p.get_mut("content")) {
            let units: Vec<u16> = content.encode_utf16().collect();
            if units.len() > 200 {
                *content = format!("{}…", String::from_utf16_lossy(&units[..200]));
            }
        }
        out.push(p);
    }
    Ok(Value::Array(out))
}

/// Change many posts at once: everything matching the filter goes back to draft or is cancelled.
/// `dry_run` (the default in the tool) only lists what would change.
pub fn bulk_posts(f: PostFilter, action: &str, dry_run: bool) -> Result<Value> {
    if !["draft", "cancel"].contains(&action) {
        bail!("action must be draft or cancel");
    }
    if f.product.is_none() && f.campaign.is_none() && f.account_id.is_none() && f.from.is_none() && f.to.is_none() {
        bail!("Give at least one of product, campaign, account_id, from or to, so a bulk change never matches every post");
    }
    // Only posts that have not gone out can change; with no status given, match scheduled ones.
    let status = f.status.clone().filter(|s| !s.is_empty()).unwrap_or_else(|| "scheduled".into());
    if !["draft", "scheduled", "ready", "failed"].contains(&status.as_str()) {
        bail!("status must be draft, scheduled, ready or failed for a bulk change");
    }
    let found = list_posts(PostFilter {
        status: Some(status),
        limit: Some(500),
        ..f
    })?;
    let mut matched = vec![];
    let mut changed = vec![];
    let mut skipped = vec![];
    for p in found.as_array().cloned().unwrap_or_default() {
        let id = js_string(&p["id"]);
        let st = js_string(&p["status"]);
        let preview: String = js_string(&p["content"]).chars().take(60).collect();
        let accounts: Vec<Value> = p["targets"]
            .as_array()
            .map(|t| t.iter().map(|x| x["account"].clone()).collect())
            .unwrap_or_default();
        matched.push(
            Obj::new()
                .set("id", id.clone())
                .set("status", st.clone())
                .set("scheduled_at", p["scheduled_at"].clone())
                .set("product", p["product"].clone())
                .set("campaign", p["campaign"].clone())
                .set("targets", Value::Array(accounts))
                .set("preview", preview)
                .build(),
        );
        if dry_run {
            continue;
        }
        let done = match action {
            "draft" if st == "draft" => {
                skipped.push(Value::String(format!("{id}: already a draft")));
                continue;
            }
            "draft" => schedule_post(&id, None, false),
            _ => cancel_post(&id),
        };
        match done {
            Ok(_) => changed.push(Value::String(id)),
            Err(e) => skipped.push(Value::String(format!("{id}: {e}"))),
        }
    }
    Ok(Obj::new()
        .set("dry_run", dry_run)
        .set("action", action)
        .set("matched", Value::Array(matched))
        .set("changed", Value::Array(changed))
        .set("skipped", Value::Array(skipped))
        .build())
}

pub fn update_post(id: &str, patch: &Value, scheduled_at: Option<Option<i64>>) -> Result<Value> {
    let Some(p) = post_row(id)? else { bail!("Unknown post {id}") };
    if !["draft", "scheduled", "ready", "failed"].contains(&p.status.as_str()) {
        bail!("Post is {}; only drafts, scheduled, ready and failed posts can be edited", p.status);
    }
    let pi = PostInput(patch);
    let content = match patch.get("content") {
        None | Some(Value::Null) => p.content.clone(),
        Some(_) => pi.content(),
    };
    let media = if patch.get("media_ids").map(|v| crate::util::truthy(Some(v))).unwrap_or(false) {
        pi.media_json()
    } else {
        p.media.clone()
    };
    let options = if patch.get("options").map(|v| crate::util::truthy(Some(v))).unwrap_or(false) {
        pi.options_json()
    } else {
        p.options.clone()
    };
    let new_targets = if patch.get("targets").map(|v| crate::util::truthy(Some(v))).unwrap_or(false) {
        Some(norm_targets(patch)?)
    } else {
        None
    };
    // The time of a ready post has passed, so a new API target would go out at once.
    if p.status == "ready" && new_targets.is_some() && scheduled_at.is_none() {
        bail!("This post is due; to change its targets also give `at`: a new time, or null for a draft");
    }
    // A key that is present sets the label; null or "" clears it. Absent keeps it.
    let product = match patch.get("product") {
        Some(v) => label(v),
        None => p.product.clone(),
    };
    let campaign = match patch.get("campaign") {
        Some(v) => label(v),
        None => p.campaign.clone(),
    };
    db::tx(false, |c| {
        c.execute(
            "UPDATE posts SET content = ?, media = ?, options = ?, product = ?, campaign = ?, updated_at = ? WHERE id = ?",
            params![content, media, options, product, campaign, now(), id],
        )?;
        if let Some(ts) = &new_targets {
            c.execute("DELETE FROM targets WHERE post_id = ? AND status != 'published'", [id])?;
            let at = if p.status == "scheduled" { p.scheduled_at } else { None };
            insert_targets(c, id, ts, at)?;
        }
        Ok(())
    })?;
    if let Some(at) = scheduled_at {
        return schedule_post(id, at, false);
    }
    Ok(Obj::new().set("post", get_post(id)?).set("checks", checks_json(&checks_for(id)?)).build())
}

fn checks_for(id: &str) -> Result<Vec<(String, Check, String)>> {
    let (p, targets) = db::with(|c| {
        let p = db::opt_row(c, &format!("SELECT {} FROM posts WHERE id = ?", PostRow::COLS), [id], PostRow::from)?;
        let t = db::rows(
            c,
            &format!(
                "SELECT {} FROM targets t WHERE post_id = ? AND status IN ('pending', 'ready', 'failed')",
                TargetRow::COLS
            ),
            [id],
            TargetRow::from,
        )?;
        Ok((p, t))
    })?;
    let Some(p) = p else { bail!("Unknown post {id}") };
    targets
        .iter()
        .map(|t| {
            validate_target(
                (&p.content, &p.media, &p.options),
                &t.account_id,
                t.content.as_deref(),
                t.media.as_deref(),
                &t.options,
            )
        })
        .collect()
}

/// Schedule (or with at = None, unschedule back to draft). Failed targets are retried.
pub fn schedule_post(id: &str, at: Option<i64>, force: bool) -> Result<Value> {
    let Some(p) = post_row(id)? else { bail!("Unknown post {id}") };
    if p.status == "publishing" || p.status == "published" {
        bail!("Post is already {}", p.status);
    }
    let checks = checks_for(id)?;
    if at.is_some() && !force {
        if let Some(m) = fails_message(&checks) {
            bail!("{m}");
        }
    }
    db::tx(false, |c| {
        c.execute(
            "UPDATE posts SET status = ?, scheduled_at = ?, updated_at = ? WHERE id = ?",
            params![if at.is_none() { "draft" } else { "scheduled" }, at, now(), id],
        )?;
        c.execute(
            "UPDATE targets SET status = 'pending', attempts = 0, error = NULL, next_attempt_at = ? WHERE post_id = ? AND status IN ('pending', 'ready', 'failed', 'cancelled')",
            params![at, id],
        )?;
        Ok(())
    })?;
    Ok(Obj::new().set("post", get_post(id)?).set("checks", checks_json(&checks)).build())
}

pub fn cancel_post(id: &str) -> Result<Value> {
    let p = get_post(id)?;
    if p["status"] == "published" {
        bail!("Post is already published; use delete_published to remove it from the platforms");
    }
    db::tx(false, |c| {
        c.execute(
            "UPDATE targets SET status = 'cancelled', next_attempt_at = NULL WHERE post_id = ? AND status IN ('pending', 'ready')",
            [id],
        )?;
        c.execute("UPDATE posts SET status = 'cancelled', updated_at = ? WHERE id = ?", params![now(), id])?;
        if p["status"] == "ready" {
            // Its other targets may be live already.
            rollup(c, id)?;
        }
        Ok(())
    })?;
    get_post(id)
}

pub fn delete_post(id: &str) -> Result<Value> {
    let p = get_post(id)?;
    if p["targets"].as_array().into_iter().flatten().any(|t| t["status"] == "publishing") {
        bail!("Post is being published right now");
    }
    db::with(|c| {
        c.execute("DELETE FROM posts WHERE id = ?", [id])?;
        Ok(())
    })?;
    Ok(Obj::new().set("deleted", id).build())
}

/// Set the post's status from its targets. `ready` wins over published and failed: something is left to do.
pub(crate) fn rollup(c: &rusqlite::Connection, post_id: &str) -> Result<()> {
    let counts = db::rows(
        c,
        "SELECT status, COUNT(*) AS n FROM targets WHERE post_id = ? GROUP BY status",
        [post_id],
        |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)),
    )?;
    let n = |s: &str| counts.iter().find(|x| x.0 == s).map(|x| x.1).unwrap_or(0);
    let status = if n("publishing") > 0 || n("pending") > 0 {
        if n("publishing") > 0 {
            "publishing"
        } else {
            "scheduled"
        }
    } else if n("ready") > 0 {
        "ready"
    } else if n("published") > 0 && (n("failed") > 0 || n("cancelled") > 0) {
        if n("failed") > 0 {
            "partial"
        } else {
            "published"
        }
    } else if n("published") > 0 {
        "published"
    } else if n("failed") > 0 {
        "failed"
    } else {
        "cancelled"
    };
    c.execute(
        "UPDATE posts SET status = ?, updated_at = ? WHERE id = ? AND status != 'draft'",
        params![status, now(), post_id],
    )?;
    Ok(())
}

fn backoff(attempt: i64) -> i64 {
    (30_000i64 * 2i64.pow((attempt - 1).clamp(0, 20) as u32)).min(60 * 60_000)
}

fn load_target(target_id: &str) -> Result<(TargetRow, PostRow)> {
    db::with(|c| {
        let Some(t) = db::opt_row(
            c,
            &format!("SELECT {} FROM targets t WHERE id = ?", TargetRow::COLS),
            [target_id],
            TargetRow::from,
        )?
        else {
            bail!("Unknown target {target_id}");
        };
        let Some(p) = db::opt_row(c, &format!("SELECT {} FROM posts WHERE id = ?", PostRow::COLS), [&t.post_id], PostRow::from)? else {
            bail!("Unknown post {}", t.post_id);
        };
        Ok((t, p))
    })
}

pub fn publish_target(target_id: &str) -> Result<()> {
    let (t, post) = load_target(target_id)?;
    let a = get_account(&t.account_id)?;
    if a.is_manual() {
        // claim() already keeps these away from publishing; never let one fail or retry here.
        return db::tx(true, |c| make_ready(c, &t.id, &t.post_id));
    }
    let p = platforms::get(&a.platform)?;
    let (text, media_ids, options) = effective(
        &post.content,
        &post.media,
        &post.options,
        t.content.as_deref(),
        t.media.as_deref(),
        &t.options,
        &a.platform,
    );
    let outcome = (|| -> Result<providers::Published> {
        if a.status == "reauth_required" {
            permanent!("{} needs to be reconnected", a.name);
        }
        let rows = to_media(&media_ids)?;
        let media: Vec<Media> = rows.iter().map(Media::new).collect();
        let v = check(&a.platform, p.limits(), &text, &media, &options);
        if !v.ok {
            return Err(Error::Permanent(v.errors.join("; ")));
        }
        let ctx = build_ctx(&a, &text, &media_ids, options.clone(), false)?;
        match providers::publish(&a.platform, &ctx) {
            Ok(r) => Ok(r),
            // One forced refresh on 401, then retry once.
            Err(e) if e.auth_failed() && p.has("refresh") => {
                let ctx = build_ctx(&get_account(&a.id)?, &text, &media_ids, options.clone(), true)?;
                providers::publish(&a.platform, &ctx)
            }
            Err(e) => Err(e),
        }
    })();
    match outcome {
        Ok(res) => {
            db::with(|c| {
                c.execute(
                    "UPDATE targets SET status = 'published', remote_id = ?, remote_url = ?, error = NULL, published_at = ?, next_attempt_at = NULL WHERE id = ?",
                    params![res.id, res.url, now(), t.id],
                )?;
                Ok(())
            })?;
            crate::automations::bind_next_post(&a.id, &res.id)?;
        }
        Err(err) => {
            let attempts = t.attempts + 1;
            let retry = err.retryable() && attempts < MAX_ATTEMPTS;
            if err.auth_failed() {
                mark_account(&a.id, "reauth_required")?;
            }
            let msg: String = err.to_string().chars().take(2000).collect();
            db::with(|c| {
                c.execute(
                    "UPDATE targets SET status = ?, attempts = ?, error = ?, next_attempt_at = ? WHERE id = ?",
                    params![
                        if retry { "pending" } else { "failed" },
                        attempts,
                        msg,
                        if retry { Some(now() + backoff(attempts)) } else { None },
                        t.id
                    ],
                )?;
                Ok(())
            })?;
        }
    }
    db::with(|c| rollup(c, &t.post_id))
}

/// A due target on a manual account: the owner's turn.
fn make_ready(c: &rusqlite::Connection, target_id: &str, post_id: &str) -> Result<()> {
    manual::queue_reminder(c, target_id)?;
    c.execute(
        "UPDATE targets SET status = 'ready', error = NULL, next_attempt_at = NULL WHERE id = ? AND status IN ('pending', 'publishing')",
        [target_id],
    )?;
    rollup(c, post_id)
}

/// Take one pending target: true when the caller must publish it. Manual ones become ready instead,
/// and true is never returned for them. Call inside an immediate transaction.
fn claim(c: &rusqlite::Connection, id: &str, post_id: &str, manual: bool) -> Result<bool> {
    if manual {
        make_ready(c, id, post_id)?;
        return Ok(false);
    }
    // next_attempt_at doubles as the claim time while publishing (see recover_interrupted).
    Ok(c.execute(
        "UPDATE targets SET status = 'publishing', next_attempt_at = ? WHERE id = ? AND status = 'pending'",
        params![now(), id],
    )? > 0)
}

const IS_MANUAL: &str = "COALESCE((SELECT json_extract(a.meta, '$.mode') = 'manual' FROM accounts a WHERE a.id = t.account_id), 0)";

/// Claim due targets atomically (BEGIN IMMEDIATE) so two processes on one database never double-post.
/// Due targets on manual accounts become `ready` and are not returned.
pub fn claim_due(limit: i64) -> Result<Vec<String>> {
    db::tx(true, |c| {
        let ts = now();
        let rows = db::rows(
            c,
            &format!(
                "SELECT t.id, t.post_id, {IS_MANUAL} FROM targets t JOIN posts p ON p.id = t.post_id
             WHERE t.status = 'pending' AND p.status NOT IN ('draft', 'cancelled') AND t.next_attempt_at IS NOT NULL AND t.next_attempt_at <= ?
             ORDER BY t.next_attempt_at LIMIT ?"
            ),
            params![ts, limit],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, bool>(2)?)),
        )?;
        let mut claimed = vec![];
        for (id, post_id, manual) in rows {
            if claim(c, &id, &post_id, manual)? {
                claimed.push(id);
                c.execute("UPDATE posts SET status = 'publishing' WHERE id = ?", [post_id])?;
            }
        }
        Ok(claimed)
    })
}

/// Due targets, without claiming them (SIAR_SCHEDULER=dry).
pub fn count_due() -> Result<i64> {
    db::with(|c| {
        Ok(c.query_row(
            "SELECT COUNT(*) FROM targets t JOIN posts p ON p.id = t.post_id
             WHERE t.status = 'pending' AND p.status NOT IN ('draft', 'cancelled') AND t.next_attempt_at IS NOT NULL AND t.next_attempt_at <= ?",
            [now()],
            |r| r.get(0),
        )?)
    })
}

/// Targets stuck in 'publishing' (process killed mid-upload) may or may not be live, so they are
/// marked failed for a human to check instead of being retried. Only claims older than the lease.
pub fn recover_interrupted(lease_ms: i64) -> Result<usize> {
    db::with(|c| {
        let stuck = db::rows(
            c,
            "SELECT id, post_id FROM targets WHERE status = 'publishing' AND COALESCE(next_attempt_at, 0) < ?",
            [now() - lease_ms],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
        )?;
        for (id, post_id) in &stuck {
            c.execute(
                "UPDATE targets SET status = 'failed', next_attempt_at = NULL, error = 'Interrupted while publishing; check the platform before retrying' WHERE id = ?",
                [id],
            )?;
            rollup(c, post_id)?;
        }
        Ok(stuck.len())
    })
}

/// Publish several targets in parallel threads (Promise.all in TS).
pub fn publish_all(ids: &[String]) {
    std::thread::scope(|s| {
        for id in ids {
            s.spawn(move || {
                if let Err(e) = publish_target(id) {
                    eprintln!("{} [scheduler] target {id} {e}", iso(now()));
                }
            });
        }
    });
}

pub fn publish_now(post_id: &str, force: bool) -> Result<Value> {
    schedule_post(post_id, Some(now()), force)?;
    let ids = db::tx(true, |c| {
        let rows = db::rows(
            c,
            &format!("SELECT t.id, {IS_MANUAL} FROM targets t WHERE t.post_id = ? AND t.status = 'pending'"),
            [post_id],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, bool>(1)?)),
        )?;
        let mut out = vec![];
        for (id, manual) in rows {
            if claim(c, &id, post_id, manual)? {
                out.push(id);
            }
        }
        Ok(out)
    })?;
    publish_all(&ids);
    get_post(post_id)
}

fn published_targets(post_id: &str) -> Result<(PostRow, Vec<TargetRow>)> {
    let Some(post) = post_row(post_id)? else { bail!("Unknown post {post_id}") };
    let targets = db::with(|c| {
        db::rows(
            c,
            &format!("SELECT {} FROM targets t WHERE post_id = ? AND status = 'published'", TargetRow::COLS),
            [post_id],
            TargetRow::from,
        )
    })?;
    Ok((post, targets))
}

pub fn delete_published(post_id: &str, account_ids: Option<Vec<String>>) -> Result<Value> {
    let (post, targets) = published_targets(post_id)?;
    let only: Option<Vec<String>> = match account_ids {
        Some(ids) => Some(ids.iter().map(|x| get_account(x).map(|a| a.id)).collect::<Result<_>>()?),
        None => None,
    };
    let mut out = vec![];
    for t in targets {
        if let Some(o) = &only {
            if !o.contains(&t.account_id) {
                continue;
            }
        }
        let a = get_account(&t.account_id)?;
        if a.is_manual() {
            out.push(
                Obj::new()
                    .set("account", a.name.clone())
                    .set("deleted", false)
                    .set("reason", "posted by hand; delete it in the platform's app")
                    .build(),
            );
            continue;
        }
        let p = platforms::get(&a.platform)?;
        if !p.has("remove") {
            out.push(
                Obj::new()
                    .set("account", a.name.clone())
                    .set("deleted", false)
                    .set("reason", format!("{} has no delete API", p.name))
                    .build(),
            );
            continue;
        }
        let (text, _, options) = effective(
            &post.content,
            &post.media,
            &post.options,
            t.content.as_deref(),
            t.media.as_deref(),
            &t.options,
            &a.platform,
        );
        let r = (|| {
            let ctx = build_ctx(&a, &text, &[], options, false)?;
            providers::remove(&a.platform, &ctx, t.remote_id.as_deref().unwrap_or_default())
        })();
        match r {
            Ok(()) => {
                db::with(|c| {
                    c.execute("UPDATE targets SET status = 'cancelled', error = 'Deleted from platform' WHERE id = ?", [&t.id])?;
                    Ok(())
                })?;
                out.push(Obj::new().set("account", a.name.clone()).set("deleted", true).build());
            }
            Err(e) => out.push(
                Obj::new()
                    .set("account", a.name.clone())
                    .set("deleted", false)
                    .set("reason", e.to_string())
                    .build(),
            ),
        }
    }
    db::with(|c| rollup(c, post_id))?;
    Ok(Value::Array(out))
}

pub fn store_metric(target_id: &str, m: &Value) -> Result<()> {
    db::with(|c| {
        c.execute(
            "INSERT OR REPLACE INTO metrics (target_id, fetched_at, data) VALUES (?, ?, ?)",
            params![target_id, now(), m.to_string()],
        )?;
        Ok(())
    })
}

pub fn post_metrics(post_id: &str) -> Result<Value> {
    let (post, targets) = published_targets(post_id)?;
    let mut out = vec![];
    for t in targets {
        let a = get_account(&t.account_id)?;
        let p = platforms::get(&a.platform)?;
        let base = Obj::new().set("account", a.label()).set("url", t.remote_url.clone());
        if a.is_manual() {
            out.push(
                base.set("metrics", manual::latest_metrics(&t.id)?)
                    .set("note", "Manual account: these are the numbers saved with record_metrics")
                    .build(),
            );
            continue;
        }
        if !p.has("metrics") {
            out.push(base.set("metrics", Value::Null).set("note", format!("{} has no analytics API", p.name)).build());
            continue;
        }
        let (text, _, options) = effective(
            &post.content,
            &post.media,
            &post.options,
            t.content.as_deref(),
            t.media.as_deref(),
            &t.options,
            &a.platform,
        );
        let r = (|| -> Result<Value> {
            let ctx = build_ctx(&a, &text, &[], options, false)?;
            let m = providers::metrics(&a.platform, &ctx, t.remote_id.as_deref().unwrap_or_default())?;
            store_metric(&t.id, &m)?;
            Ok(m)
        })();
        out.push(match r {
            Ok(m) => base.set("metrics", m).build(),
            Err(e) => base.set("metrics", Value::Null).set("error", e.to_string()).build(),
        });
    }
    Ok(Value::Array(out))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn options_merge_like_ts() {
        let (text, media, opts) = effective(
            "hello",
            "[\"med_a\"]",
            r#"{"made_for_kids":false,"youtube":{"title":"T"},"x":{"thread":["2/"]},"tags":["a"]}"#,
            None,
            None,
            r#"{"title":"Override"}"#,
            "youtube",
        );
        assert_eq!(text, "hello");
        assert_eq!(media, vec!["med_a".to_string()]);
        assert_eq!(opts.to_string(), r#"{"made_for_kids":false,"tags":["a"],"title":"Override"}"#);
    }

    #[test]
    fn backoff_doubles_and_caps() {
        assert_eq!(backoff(1), 30_000);
        assert_eq!(backoff(2), 60_000);
        assert_eq!(backoff(10), 3_600_000);
    }
}
