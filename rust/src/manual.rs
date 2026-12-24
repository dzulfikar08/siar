//! Manual accounts: siar plans, checks and schedules the posts, the owner publishes them by hand.
//! Such an account has a handle and no tokens. A due target becomes `ready` instead of being
//! published, and stays there until it is marked as posted or skipped. Nothing here, and nothing
//! that starts from a manual account, calls the platform (accounts::build_ctx refuses).

use rusqlite::params;
use serde_json::{json, Map, Value};

use crate::accounts::{get_account, list_account_rows, save_accounts, Connected};
use crate::db::{self, AccountRow};
use crate::platforms;
use crate::posts::{get_post, rollup, store_metric};
use crate::util::{bail, json_or, now, str_of, uri_component, Obj, Result};

/// Longer links may be cut or refused by browsers and apps; the text is then only copied.
const MAX_COMPOSE_URL: usize = 4000;

/// Add an account by its handle only.
pub fn connect(platform: &str, handle: Option<String>) -> Result<Value> {
    let p = platforms::get(platform)?;
    if p.meta.get("manual").is_none() {
        let can: Vec<&str> = platforms::all()
            .iter()
            .filter(|p| p.meta.get("manual").is_some())
            .map(|p| p.id.as_str())
            .collect();
        bail!("{} has no manual mode yet. Manual mode works for: {}", p.name, can.join(", "));
    }
    let handle = handle.unwrap_or_default();
    let handle = handle.trim().trim_start_matches('@');
    if !valid_handle(handle) {
        bail!("Give the account's handle, e.g. @name: 1-15 letters, digits or underscores");
    }
    let taken = list_account_rows(Some(platform))?
        .iter()
        .any(|a| !a.is_manual() && a.handle.as_deref().is_some_and(|h| h.trim_start_matches('@').eq_ignore_ascii_case(handle)));
    if taken {
        bail!("{platform}:{handle} is already connected through the API; disconnect it first to post by hand");
    }
    let connected = save_accounts(
        platform,
        &[Connected {
            external_id: format!("manual:{}", handle.to_lowercase()),
            name: handle.to_string(),
            handle: Some(handle.to_string()),
            secret: json!({}),
            meta: Some(json!({ "mode": "manual" })),
            expires_at: None,
        }],
    )?;
    Ok(Obj::new()
        .set("connected", connected)
        .set(
            "then",
            "schedule posts as usual; when one is due it becomes ready and the owner posts it by hand, then mark_posted or skip_post",
        )
        .build())
}

/// X usernames.
fn valid_handle(h: &str) -> bool {
    (1..=15).contains(&h.len()) && h.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
}

/// Link that opens X's composer with the first part's text filled in. It cannot carry media, and a
/// very long text is left out (`prefilled` is then false).
pub fn compose(text: &str, options: &Value) -> Value {
    let base = "https://x.com/intent/post";
    let reply = options
        .get("reply_to")
        .filter(|v| crate::util::truthy(Some(v)))
        .map(|v| format!("in_reply_to={}", uri_component(&crate::util::js_string(v))));
    let link = |with_text: bool| {
        let mut q: Vec<String> = vec![];
        if with_text {
            q.push(format!("text={}", uri_component(text)));
        }
        q.extend(reply.clone());
        if q.is_empty() {
            base.to_string()
        } else {
            format!("{base}?{}", q.join("&"))
        }
    };
    let full = link(true);
    let prefilled = full.len() <= MAX_COMPOSE_URL;
    Obj::new()
        .set("url", if prefilled { full } else { link(false) })
        .set("prefilled", prefilled)
        .build()
}

/// (clean URL, post id) of a pasted X post link. Only x.com and twitter.com links pass, because the
/// calendar shows the URL as a link.
fn post_url(raw: &str) -> Result<(String, String)> {
    let raw = raw.trim();
    let rest = raw.strip_prefix("https://").or_else(|| raw.strip_prefix("http://")).unwrap_or(raw);
    let mut parts = rest.split(['?', '#']).next().unwrap_or("").split('/');
    let host = parts.next().unwrap_or("").to_ascii_lowercase();
    let host_ok = ["x.com", "www.x.com", "mobile.x.com", "twitter.com", "www.twitter.com", "mobile.twitter.com"].contains(&host.as_str());
    let (user, word, id) = (parts.next().unwrap_or(""), parts.next().unwrap_or(""), parts.next().unwrap_or(""));
    if !host_ok || !valid_handle(user) || word != "status" || id.is_empty() || id.len() > 25 || !id.bytes().all(|c| c.is_ascii_digit()) {
        bail!("That is not a link to an X post; it looks like https://x.com/name/status/1234567890");
    }
    Ok((format!("https://x.com/{user}/status/{id}"), id.to_string()))
}

struct Target {
    id: String,
    account_id: String,
    status: String,
}

/// The post's status and its manual targets, only those of `account` when given.
fn targets(c: &rusqlite::Connection, post_id: &str, account: Option<&AccountRow>) -> Result<(String, Vec<Target>)> {
    let Some(status) = db::opt_row(c, "SELECT status FROM posts WHERE id = ?", [post_id], |r| r.get::<_, String>(0))? else {
        bail!("Unknown post {post_id}");
    };
    let mut list = db::rows(
        c,
        "SELECT t.id, t.account_id, t.status FROM targets t JOIN accounts a ON a.id = t.account_id
         WHERE t.post_id = ? AND json_extract(a.meta, '$.mode') = 'manual'",
        [post_id],
        |r| {
            Ok(Target {
                id: r.get(0)?,
                account_id: r.get(1)?,
                status: r.get(2)?,
            })
        },
    )?;
    if let Some(a) = account {
        list.retain(|t| t.account_id == a.id);
    }
    if list.is_empty() {
        bail!("This post has no target on a manual account; siar publishes the others itself");
    }
    Ok((status, list))
}

fn manual_account(account_id: Option<&str>) -> Result<Option<AccountRow>> {
    let Some(id) = account_id.filter(|s| !s.is_empty()) else { return Ok(None) };
    let a = get_account(id)?;
    if !a.is_manual() {
        bail!("{} is not a manual account; siar publishes its posts itself", a.label());
    }
    Ok(Some(a))
}

/// Targets the owner can finish now. Scheduled ones count too: posting early must not lead to a
/// second reminder later.
fn open_targets(post_status: &str, list: Vec<Target>) -> Result<Vec<Target>> {
    if post_status == "draft" {
        bail!("This post is still a draft; schedule it first");
    }
    let states: Vec<String> = list.iter().map(|t| t.status.clone()).collect();
    let open: Vec<Target> = list.into_iter().filter(|t| t.status == "ready" || t.status == "pending").collect();
    if open.is_empty() {
        bail!("Nothing to do by hand on this post: it is already {}", states.join(", "));
    }
    Ok(open)
}

/// The owner posted it. `url` is the live post's link; it can also be added after marking.
pub fn mark_posted(post_id: &str, account_id: Option<&str>, url: Option<&str>, at: Option<i64>) -> Result<Value> {
    let account = manual_account(account_id)?;
    let link = url.filter(|u| !u.trim().is_empty()).map(post_url).transpose()?;
    if at.is_some_and(|t| t > now() + 60_000) {
        bail!("`at` is when the post went live, so it cannot be in the future");
    }
    db::tx(true, |c| {
        let (status, list) = targets(c, post_id, account.as_ref())?;
        if link.is_some() && list.len() > 1 {
            bail!("This post has several manual targets; give account_id with the url");
        }
        if let Some((url, id)) = &link {
            if list[0].status == "published" {
                c.execute(
                    "UPDATE targets SET remote_id = ?, remote_url = ?, published_at = COALESCE(?, published_at) WHERE id = ?",
                    params![id, url, at, list[0].id],
                )?;
                return Ok(());
            }
        }
        let (url, id) = link.clone().unzip();
        for t in open_targets(&status, list)? {
            c.execute(
                "UPDATE targets SET status = 'published', remote_id = ?, remote_url = ?, error = NULL, published_at = ?, next_attempt_at = NULL WHERE id = ?",
                params![id, url, at.unwrap_or_else(now), t.id],
            )?;
        }
        rollup(c, post_id)
    })?;
    get_post(post_id)
}

/// The owner decided not to post it.
pub fn skip(post_id: &str, account_id: Option<&str>) -> Result<Value> {
    let account = manual_account(account_id)?;
    db::tx(true, |c| {
        let (status, list) = targets(c, post_id, account.as_ref())?;
        for t in open_targets(&status, list)? {
            c.execute(
                "UPDATE targets SET status = 'cancelled', error = 'Skipped by the owner', next_attempt_at = NULL WHERE id = ?",
                [&t.id],
            )?;
        }
        rollup(c, post_id)
    })?;
    get_post(post_id)
}

/// Numbers the owner read in the app, stored like a fetched snapshot.
pub fn record_metrics(post_id: &str, account_id: Option<&str>, metrics: Option<&Value>) -> Result<Value> {
    let account = manual_account(account_id)?;
    let given: Map<String, Value> = metrics.and_then(|m| m.as_object()).cloned().unwrap_or_default();
    if given.is_empty() || !given.values().all(|v| v.as_f64().is_some_and(|n| n >= 0.0)) {
        bail!("Give metrics as numbers, e.g. {{\"impressions\": 1200, \"likes\": 14}}");
    }
    let (_, list) = db::with(|c| targets(c, post_id, account.as_ref()))?;
    let done: Vec<&Target> = list.iter().filter(|t| t.status == "published").collect();
    match done.as_slice() {
        [t] => store_metric(&t.id, &Value::Object(given))?,
        [] => bail!("Mark the post as posted first (mark_posted)"),
        _ => bail!("This post has several manual targets; give account_id"),
    }
    crate::insights::metric_history(post_id)
}

/// The newest numbers typed in for a target.
pub fn latest_metrics(target_id: &str) -> Result<Option<Value>> {
    let data = db::with(|c| {
        db::opt_row(
            c,
            "SELECT data FROM metrics WHERE target_id = ? ORDER BY fetched_at DESC LIMIT 1",
            [target_id],
            |r| r.get::<_, String>(0),
        )
    })?;
    Ok(data.map(|d| json_or(Some(&d), Value::Null)))
}

// ---------- reminders ----------

/// Bot token and chat id, when the owner wants a Telegram message for each ready post.
fn reminder_chat() -> Option<(String, String)> {
    let get = |k: &str| crate::config::env(k).map(|v| v.trim().to_string()).filter(|v| !v.is_empty());
    Some((get("SIAR_REMINDER_TELEGRAM_TOKEN")?, get("SIAR_REMINDER_TELEGRAM_CHAT")?))
}

/// Called in the transaction that makes a target ready, so a restart does not lose the reminder.
pub(crate) fn queue_reminder(c: &rusqlite::Connection, target_id: &str) -> Result<()> {
    if reminder_chat().is_some() {
        c.execute("INSERT OR REPLACE INTO kv (key, value) VALUES (?, '')", [format!("remind:{target_id}")])?;
    }
    Ok(())
}

/// Send the queued reminders. One that fails is queued again while its post is still ready.
pub fn send_reminders() -> Result<usize> {
    let Some((token, chat)) = reminder_chat() else { return Ok(0) };
    let keys: Vec<String> = db::with(|c| db::rows(c, "SELECT key FROM kv WHERE key LIKE 'remind:%'", [], |r| r.get(0)))?;
    let mut sent = 0;
    for key in keys {
        // Taking it out first keeps two processes on one database from both sending it.
        if db::with(|c| Ok(c.execute("DELETE FROM kv WHERE key = ?", [&key])?))? == 0 {
            continue;
        }
        let target_id = key.trim_start_matches("remind:");
        let Some((post_id, platform, handle, text, parts, media)) = crate::posts::ready_target(target_id)? else {
            continue;
        };
        let name = platforms::get(&platform)?.name.clone();
        let mut short: String = text.chars().take(300).collect();
        if short.len() < text.len() {
            short.push('…');
        }
        let mut notes = String::new();
        if parts > 1 {
            notes += &format!("\nThread of {parts} parts");
        }
        if media > 0 {
            notes += &format!("\nMedia files: {media}");
        }
        let link = format!("{}/app#{post_id}", crate::config::config().public_url);
        let msg = format!("Ready to post on {name} (@{handle})\n\n{short}\n{notes}\n{link}");
        match crate::providers::chat::telegram_message(&token, &chat, &msg) {
            Ok(()) => sent += 1,
            Err(e) => {
                db::with(|c| queue_reminder(c, target_id))?;
                // The token is part of Telegram's URLs.
                bail!("{}", e.to_string().replace(&token, "<token>"));
            }
        }
    }
    Ok(sent)
}

/// POST /app/api/manual: the calendar page's only write, for manual targets only.
pub fn web_action(body: &Value) -> Result<Value> {
    let (Some(post), Some(account)) = (str_of(body, "post_id"), str_of(body, "account_id")) else {
        bail!("Give post_id and account_id");
    };
    match str_of(body, "action") {
        Some("posted") => mark_posted(post, Some(account), str_of(body, "url"), None),
        Some("skip") => skip(post, Some(account)),
        _ => bail!("action must be posted or skip"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn composer_link() {
        let c = compose("Hi & bye\n#1 +2 é", &json!({}));
        assert_eq!(c["url"], "https://x.com/intent/post?text=Hi%20%26%20bye%0A%231%20%2B2%20%C3%A9");
        assert_eq!(c["prefilled"], true);
        let r = compose("yes", &json!({ "reply_to": "123" }));
        assert_eq!(r["url"], "https://x.com/intent/post?text=yes&in_reply_to=123");
        let long = compose(&"word ".repeat(2000), &json!({ "long": true }));
        assert_eq!(long["url"], "https://x.com/intent/post");
        assert_eq!(long["prefilled"], false);
    }

    #[test]
    fn post_links() {
        for ok in [
            "https://x.com/dev/status/123?s=20",
            " x.com/dev/status/123/photo/1 ",
            "http://mobile.twitter.com/dev/status/123#m",
        ] {
            assert_eq!(post_url(ok).unwrap(), ("https://x.com/dev/status/123".to_string(), "123".to_string()), "{ok}");
        }
        for bad in [
            "javascript:alert(1)//x.com/dev/status/1",
            "https://x.com.evil.example/dev/status/1",
            "https://x.com/dev",
            "https://x.com/dev/status/abc",
            "https://x.com/a\"b/status/1",
            "https://example.com/dev/status/1",
        ] {
            assert!(post_url(bad).is_err(), "{bad}");
        }
    }
}
