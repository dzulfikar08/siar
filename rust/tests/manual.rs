//! Manual accounts end to end: tools, scheduler claims, and the calendar page's HTTP endpoints.
//! One test function, because the config, database and environment are process-wide.

use serde_json::{json, Value};
use std::io::Read;

use siar::util::{iso, now};

fn call(name: &str, args: Value) -> Result<Value, String> {
    let r = siar::mcp::handle(&json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": { "name": name, "arguments": args } })).unwrap();
    let text = r["result"]["content"][0]["text"].as_str().unwrap_or("").to_string();
    if r["result"]["isError"] == true {
        return Err(text);
    }
    Ok(serde_json::from_str(&text).unwrap())
}

fn sql(q: &str) {
    siar::db::with(|c| {
        c.execute_batch(q)?;
        Ok(())
    })
    .unwrap();
}

fn id_of(v: &Value) -> String {
    v["id"].as_str().unwrap().to_string()
}

/// Schedule a post in the future, then make it due.
fn due(args: Value) -> String {
    let mut args = args;
    args["at"] = json!(iso(now() + 60_000));
    let id = id_of(&call("schedule_post", args).unwrap()["post"]);
    sql(&format!("UPDATE targets SET next_attempt_at = 1 WHERE post_id = '{id}'"));
    id
}

fn get(id: &str) -> Value {
    call("get_post", json!({ "post_id": id })).unwrap()
}

/// One webhook that accepts everything.
fn fake_discord() -> u16 {
    let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let port = server.server_addr().to_ip().unwrap().port();
    std::thread::spawn(move || {
        for req in server.incoming_requests() {
            let body = json!({ "id": "m1", "name": "Hook", "channel_id": "c1", "guild_id": "g1" }).to_string();
            let _ = req.respond(
                tiny_http::Response::from_string(body).with_header(tiny_http::Header::from_bytes(&b"content-type"[..], &b"application/json"[..]).unwrap()),
            );
        }
    });
    port
}

struct Http {
    base: String,
    agent: ureq::Agent,
}

impl Http {
    fn get(&self, path: &str, cookie: &str) -> (u16, String, String) {
        let mut r = self.agent.get(format!("{}{path}", self.base)).header("cookie", cookie).call().unwrap();
        let disposition = r
            .headers()
            .get("content-disposition")
            .map(|v| v.to_str().unwrap().to_string())
            .unwrap_or_default();
        let body = String::from_utf8_lossy(&r.body_mut().read_to_vec().unwrap()).into_owned();
        (r.status().as_u16(), body, disposition)
    }
    fn post(&self, path: &str, headers: &[(&str, &str)], body: &str) -> (u16, String, String) {
        let mut rq = self.agent.post(format!("{}{path}", self.base));
        for (k, v) in headers {
            rq = rq.header(*k, *v);
        }
        let mut r = rq.send(body).unwrap();
        let cookie = r.headers().get("set-cookie").map(|v| v.to_str().unwrap().to_string()).unwrap_or_default();
        (r.status().as_u16(), r.body_mut().read_to_string().unwrap(), cookie)
    }
}

#[test]
fn manual_posting() {
    const TOKEN: &str = "test-token-0123456789abcdef";
    let dir = std::env::temp_dir().join(format!("siar-rs-manual-{}", siar::util::new_id("t")));
    std::fs::create_dir_all(&dir).unwrap();
    let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    std::env::set_var("SIAR_DATA_DIR", &dir);
    std::env::set_var("SIAR_VAULT_KEY", "BwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwc=");
    std::env::set_var("SIAR_API_TOKEN", TOKEN);
    std::env::set_var("SIAR_PORT", port.to_string());
    std::env::set_var("SIAR_PUBLIC_URL", format!("http://127.0.0.1:{port}"));
    std::env::remove_var("X_CLIENT_ID");
    siar::db::init().unwrap();

    // ---------- connect: a handle is enough ----------
    let e = call("connect_account", json!({ "platform": "x", "mode": "manual" })).unwrap_err();
    assert!(e.contains("handle"), "{e}");
    let e = call("connect_account", json!({ "platform": "threads", "mode": "manual", "handle": "dev" })).unwrap_err();
    assert!(e.contains("no manual mode"), "{e}");
    let e = call("connect_account", json!({ "platform": "x" })).unwrap_err();
    assert!(e.contains("X_CLIENT_ID"), "the API connector is still the default: {e}");
    let acc = call("connect_account", json!({ "platform": "x", "mode": "manual", "handle": "@Dev_One" })).unwrap()["connected"][0].clone();
    assert_eq!(acc["handle"], "Dev_One");
    assert_eq!(acc["meta"]["mode"], "manual");
    let x = id_of(&acc);
    let again = call("connect_account", json!({ "platform": "x", "mode": "manual", "handle": "dev_one" })).unwrap();
    assert_eq!(id_of(&again["connected"][0]), x, "the same account, not a second one");

    // no code path gets a context to call the API with
    let row = siar::accounts::get_account("x:dev_one").unwrap();
    let e = siar::accounts::build_ctx(&row, "", &[], json!({}), false).err().unwrap();
    assert!(e.to_string().contains("no API calls") && !e.retryable(), "{e}");
    assert_eq!(
        call("check_account", json!({ "account_id": x, "force_refresh": true })).unwrap()["status"],
        "active"
    );
    assert!(call("account_analytics", json!({ "account_id": x })).unwrap()[0]["metrics"].is_null());

    // ---------- the usual checks ----------
    let bad = call(
        "validate_post",
        json!({ "content": "ok", "targets": [x], "options": { "x": { "thread": ["y".repeat(281)] } } }),
    )
    .unwrap();
    assert_eq!(bad[0]["ok"], false);

    // ---------- due: ready, not published, failed or retried ----------
    std::fs::write(dir.join("dot.png"), b"\x89PNG\r\n\x1a\nxxxxxxxx").unwrap();
    let media = id_of(&call("stage_media", json!({ "path": dir.join("dot.png"), "alt": "a dot" })).unwrap());
    let p1 = due(json!({ "content": "Hello & hi", "media_ids": [media], "targets": [x], "product": "siar", "options": { "x": { "thread": ["two"] } } }));
    assert!(siar::posts::claim_due(10).unwrap().is_empty(), "nothing to publish");
    let p = get(&p1);
    assert_eq!(p["status"], "ready");
    assert_eq!(p["product"], "siar");
    let t = &p["targets"][0];
    assert_eq!(t["status"], "ready");
    assert_eq!(t["attempts"], 0);
    assert_eq!(t["compose"]["url"], "https://x.com/intent/post?text=Hello%20%26%20hi");
    assert!(t.get("published_at").is_none() && t.get("error").is_none());
    assert!(siar::posts::claim_due(10).unwrap().is_empty());
    siar::posts::recover_interrupted(0).unwrap();
    assert_eq!(get(&p1)["status"], "ready", "waits as long as it takes");
    assert_eq!(call("status", json!({})).unwrap()["ready_to_post"], json!([p1]));
    assert_eq!(call("list_posts", json!({ "status": "ready" })).unwrap().as_array().unwrap().len(), 1);
    // retry and publish_now only make it ready again; a target handed to the publisher does too
    assert_eq!(call("retry_post", json!({ "post_id": p1 })).unwrap()["status"], "ready");
    let target = t["id"].as_str().unwrap().to_string();
    sql(&format!("UPDATE targets SET status = 'publishing' WHERE id = '{target}'"));
    siar::posts::publish_target(&target).unwrap();
    assert_eq!(get(&p1)["targets"][0]["status"], "ready");

    // it can still be edited, moved to another time, or put back to a draft
    call("update_post", json!({ "post_id": p1, "content": "Hello" })).unwrap();
    assert_eq!(get(&p1)["status"], "ready");
    let e = call("update_post", json!({ "post_id": p1, "targets": [x] })).unwrap_err();
    assert!(e.contains("`at`"), "{e}");
    let moved = call("schedule_post", json!({ "post_id": p1, "at": iso(now() + 3_600_000) })).unwrap();
    assert_eq!(moved["post"]["status"], "scheduled");
    assert_eq!(moved["post"]["targets"][0]["status"], "pending");
    assert_eq!(call("update_post", json!({ "post_id": p1, "at": null })).unwrap()["post"]["status"], "draft");
    let e = call("mark_posted", json!({ "post_id": p1 })).unwrap_err();
    assert!(e.contains("draft"), "{e}");
    assert_eq!(call("publish_now", json!({ "post_id": p1 })).unwrap()["status"], "ready");

    // ---------- mark as posted ----------
    let e = call("record_metrics", json!({ "post_id": p1, "metrics": { "likes": 1 } })).unwrap_err();
    assert!(e.contains("mark_posted"), "{e}");
    let e = call("mark_posted", json!({ "post_id": p1, "url": "javascript:alert(1)" })).unwrap_err();
    assert!(e.contains("not a link"), "{e}");
    let e = call("mark_posted", json!({ "post_id": p1, "at": iso(now() + 3_600_000) })).unwrap_err();
    assert!(e.contains("future"), "{e}");
    assert_eq!(get(&p1)["status"], "ready");
    let at = "2026-12-01T08:00:00.000Z";
    let done = call("mark_posted", json!({ "post_id": p1, "at": at })).unwrap();
    assert_eq!(done["status"], "published");
    assert_eq!(done["targets"][0]["published_at"], at);
    assert!(done["targets"][0].get("compose").is_none());
    let e = call("mark_posted", json!({ "post_id": p1 })).unwrap_err();
    assert!(e.contains("already published"), "{e}");
    let linked = call("mark_posted", json!({ "post_id": p1, "url": "https://x.com/Dev_One/status/77?s=20" })).unwrap();
    assert_eq!(linked["targets"][0]["url"], "https://x.com/Dev_One/status/77", "the link can come later");
    assert_eq!(linked["targets"][0]["published_at"], at);
    assert!(call("skip_post", json!({ "post_id": p1 })).is_err());

    // ---------- numbers are typed in, never fetched ----------
    let none = call("post_analytics", json!({ "post_id": p1 })).unwrap();
    assert!(none[0]["metrics"].is_null() && none[0].get("error").is_none(), "{none}");
    assert_eq!(siar::insights::snapshot_metrics(10).unwrap(), 0);
    assert!(call("record_metrics", json!({ "post_id": p1, "metrics": { "likes": "many" } })).is_err());
    call("record_metrics", json!({ "post_id": p1, "metrics": { "impressions": 900, "likes": 4 } })).unwrap();
    assert_eq!(call("post_analytics", json!({ "post_id": p1 })).unwrap()[0]["metrics"]["impressions"], 900);
    assert_eq!(call("post_performance", json!({ "post_id": p1 })).unwrap()[0]["metrics"]["likes"], 4);
    assert_eq!(call("delete_published", json!({ "post_id": p1 })).unwrap()[0]["deleted"], false);
    assert_eq!(get(&p1)["status"], "published");

    // posted early: the scheduler has nothing left to do at the planned time
    let early = id_of(&call("schedule_post", json!({ "content": "early", "targets": [x], "at": iso(now() + 60_000) })).unwrap()["post"]);
    assert_eq!(call("mark_posted", json!({ "post_id": early })).unwrap()["status"], "published");

    // ---------- one post on a manual and an API account ----------
    let hook = format!("http://127.0.0.1:{}/hook", fake_discord());
    let d = id_of(&call("connect_account", json!({ "platform": "discord", "credentials": { "webhook_url": hook } })).unwrap()["connected"][0]);
    let mixed = due(json!({ "content": "both", "targets": [x, d] }));
    let ids = siar::posts::claim_due(10).unwrap();
    assert_eq!(ids.len(), 1, "only the API target");
    siar::posts::publish_all(&ids);
    let p = get(&mixed);
    assert_eq!(p["status"], "ready", "something is left to do");
    let state = |p: &Value, acc: &str| {
        p["targets"].as_array().unwrap().iter().find(|t| t["account_id"] == acc).unwrap()["status"]
            .as_str()
            .unwrap()
            .to_string()
    };
    assert_eq!((state(&p, &x).as_str(), state(&p, &d).as_str()), ("ready", "published"));
    let e = call("mark_posted", json!({ "post_id": mixed, "account_id": d })).unwrap_err();
    assert!(e.contains("not a manual account"), "{e}");
    let p = call("skip_post", json!({ "post_id": mixed })).unwrap();
    assert_eq!(p["status"], "published");
    assert_eq!((state(&p, &x).as_str(), state(&p, &d).as_str()), ("cancelled", "published"));
    // cancelling a half-done post keeps the live half on record
    let half = due(json!({ "content": "half", "targets": [x, d] }));
    siar::posts::publish_all(&siar::posts::claim_due(10).unwrap());
    assert_eq!(call("cancel_post", json!({ "post_id": half })).unwrap()["status"], "published");
    let only_api = id_of(&call("publish_now", json!({ "content": "api", "targets": [d] })).unwrap());
    assert!(call("mark_posted", json!({ "post_id": only_api })).is_err());

    // an API account with the same handle is never picked by guessing
    siar::accounts::save_accounts(
        "x",
        &[siar::accounts::Connected {
            external_id: "42".into(),
            name: "Dev".into(),
            handle: Some("dev_one".into()),
            secret: json!({ "access_token": "tok" }),
            meta: None,
            expires_at: None,
        }],
    )
    .unwrap();
    let e = call("validate_post", json!({ "content": "a", "targets": ["x:dev_one"] })).unwrap_err();
    assert!(e.contains("account id"), "{e}");
    let e = call("connect_account", json!({ "platform": "x", "mode": "manual", "handle": "dev_one" })).unwrap_err();
    assert!(e.contains("through the API"), "{e}");

    // ---------- the calendar page ----------
    let web = due(json!({ "content": "from the phone", "media_ids": [media], "targets": [x] }));
    let old = due(json!({ "content": "last year", "targets": [x] }));
    siar::posts::claim_due(10).unwrap();
    sql(&format!("UPDATE posts SET scheduled_at = 5 WHERE id = '{old}'"));
    siar::server::start().unwrap();
    let http = Http {
        base: format!("http://127.0.0.1:{port}"),
        agent: ureq::Agent::config_builder().http_status_as_error(false).max_redirects(0).build().new_agent(),
    };
    let body = json!({ "post_id": web, "account_id": x, "action": "posted", "url": "https://x.com/dev_one/status/9" }).to_string();
    let js = ("content-type", "application/json");
    // signed out: no write, no media
    assert_eq!(http.post("/app/api/manual", &[js], &body).0, 401);
    assert!(!http.get(&format!("/app/media/{media}"), "").1.contains("PNG"));
    // the bearer token is for /mcp, not for this endpoint
    let bearer = format!("Bearer {TOKEN}");
    assert_eq!(http.post("/app/api/manual", &[js, ("authorization", &bearer)], &body).0, 401);
    let (status, _, cookie) = http.post(
        "/app/login",
        &[("content-type", "application/x-www-form-urlencoded")],
        &format!("token={TOKEN}"),
    );
    assert_eq!(status, 303);
    assert!(cookie.contains("SameSite=Strict") && cookie.contains("HttpOnly"));
    let c = ("cookie", cookie.split(';').next().unwrap());
    // a form or script on a sibling subdomain
    assert_eq!(http.post("/app/api/manual", &[c, ("content-type", "text/plain")], &body).0, 403);
    assert_eq!(http.post("/app/api/manual", &[c, js, ("sec-fetch-site", "same-site")], &body).0, 403);
    assert_eq!(get(&web)["status"], "ready");

    let range = format!("from={}&to={}", iso(now() - 86_400_000), iso(now() + 86_400_000));
    let cal: Value = serde_json::from_str(&http.get(&format!("/app/api/posts?{range}"), c.1).1).unwrap();
    let ready: Vec<&str> = cal["ready"].as_array().unwrap().iter().map(|p| p["id"].as_str().unwrap()).collect();
    assert_eq!(ready, [old.as_str(), web.as_str()], "ready posts of any date");
    assert_eq!(
        cal["ready"][1]["targets"][0]["compose"]["url"],
        "https://x.com/intent/post?text=from%20the%20phone"
    );
    let (status, bytes, disposition) = http.get(&format!("/app/media/{media}"), c.1);
    assert_eq!(status, 200);
    assert!(bytes.contains("PNG"));
    assert_eq!(disposition, "attachment; filename=\"dot.png\"");
    assert_eq!(http.get("/app/media/med_nope", c.1).0, 404);

    let (status, out, _) = http.post("/app/api/manual", &[c, js, ("sec-fetch-site", "same-origin")], &body);
    assert_eq!(status, 200, "{out}");
    assert_eq!(get(&web)["status"], "published");
    assert_eq!(get(&web)["targets"][0]["url"], "https://x.com/dev_one/status/9");
    // the page cannot touch posts siar publishes itself, or do anything else
    let api = json!({ "post_id": only_api, "account_id": d, "action": "skip" }).to_string();
    assert_eq!(http.post("/app/api/manual", &[c, js], &api).0, 400);
    let other = json!({ "post_id": old, "account_id": x, "action": "delete" }).to_string();
    assert_eq!(http.post("/app/api/manual", &[c, js], &other).0, 400);
    let skip = json!({ "post_id": old, "account_id": x, "action": "skip" }).to_string();
    assert_eq!(http.post("/app/api/manual", &[c, js], &skip).0, 200);
    assert_eq!(get(&old)["status"], "cancelled");

    // ---------- reminders ----------
    assert_eq!(siar::manual::send_reminders().unwrap(), 0, "off by default, and nothing was queued while off");
    let bot = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let bot_port = bot.server_addr().to_ip().unwrap().port();
    let (tx, rx) = std::sync::mpsc::channel::<(String, Value)>();
    std::thread::spawn(move || {
        for (i, mut req) in bot.incoming_requests().enumerate() {
            let mut body = String::new();
            let _ = req.as_reader().read_to_string(&mut body);
            tx.send((req.url().to_string(), serde_json::from_str(&body).unwrap())).unwrap();
            // The first call fails.
            let (code, out) = if i == 0 { (502, "busy") } else { (200, "{\"ok\":true,\"result\":{}}") };
            let _ = req.respond(tiny_http::Response::from_string(out).with_status_code(code));
        }
    });
    std::env::set_var("SIAR_TELEGRAM_BASE", format!("http://127.0.0.1:{bot_port}"));
    std::env::set_var("SIAR_REMINDER_TELEGRAM_TOKEN", "123:secret");
    std::env::set_var("SIAR_REMINDER_TELEGRAM_CHAT", "55");
    let r1 = due(json!({ "content": "z".repeat(270), "media_ids": [media], "targets": [x], "options": { "x": { "thread": ["two"] } } }));
    let gone = due(json!({ "content": "posted before the reminder", "targets": [x] }));
    siar::posts::claim_due(10).unwrap();
    call("mark_posted", json!({ "post_id": gone })).unwrap();
    let e = siar::manual::send_reminders().unwrap_err().to_string();
    assert!(e.contains("502") && !e.contains("secret"), "{e}");
    assert_eq!(get(&r1)["status"], "ready", "a failed reminder does not touch the post");
    assert_eq!(siar::manual::send_reminders().unwrap(), 1, "sent on the next try");
    assert_eq!(siar::manual::send_reminders().unwrap(), 0, "once");
    let calls: Vec<(String, Value)> = rx.try_iter().collect();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[1].0, "/bot123:secret/sendMessage");
    assert_eq!(calls[1].1["chat_id"], "55");
    let text = calls[1].1["text"].as_str().unwrap();
    assert!(
        text.starts_with("Ready to post on X (@Dev_One)") || text.starts_with("Ready to post on X (@dev_one)"),
        "{text}"
    );
    assert!(
        text.contains("Thread of 2 parts") && text.contains("Media files: 1") && text.ends_with(&format!("/app#{r1}")),
        "{text}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}
