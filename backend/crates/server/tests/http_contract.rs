//! Black-box checks against a running Retrospected backend.

use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::Duration;

use serde_json::Value;

struct Server {
    child: std::process::Child,
    base: String,
    db: String,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = Command::new("psql")
            .env("PGPASSWORD", "postgres")
            .args([
                "-h",
                "127.0.0.1",
                "-U",
                "postgres",
                "-d",
                "postgres",
                "-c",
                &format!("DROP DATABASE IF EXISTS \"{}\" WITH (FORCE)", self.db),
            ])
            .output();
    }
}

fn psql(db: &str, sql: &str) -> String {
    let output = Command::new("psql")
        .env("PGPASSWORD", "postgres")
        .args([
            "-h",
            "127.0.0.1",
            "-U",
            "postgres",
            "-d",
            db,
            "-At",
            "-c",
            sql,
        ])
        .output()
        .expect("psql");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

async fn boot() -> Server {
    boot_with(0, &[]).await
}

async fn boot_with(slot: u16, extra: &[(&str, &str)]) -> Server {
    let db = format!("retro_api_{}_{slot}", std::process::id());
    psql("postgres", &format!("DROP DATABASE IF EXISTS \"{db}\""));
    psql(
        "postgres",
        &format!("CREATE DATABASE \"{db}\" OWNER postgres"),
    );
    let port = 3400 + (std::process::id() % 500) + u32::from(slot);
    let mut child = Command::new(server_bin())
        .env("DB_HOST", "127.0.0.1")
        .env("DB_PORT", "5432")
        .env("DB_USER", "postgres")
        .env("DB_PASSWORD", "postgres")
        .env("DB_NAME", &db)
        .env("REDIS_ENABLED", "true")
        .env("REDIS_HOST", "127.0.0.1")
        .env("SELF_HOSTED", "true")
        .env("SELF_HOSTED_ADMIN", "admin@localhost")
        .env("BACKEND_PORT", port.to_string())
        .env("SESSION_SECRET", "test-secret")
        .env("ANTHROPIC_API_KEY", "")
        .env("STRIPE_SECRET", "sk_test_dummy")
        .env("STRIPE_WEBHOOK_SECRET", "whsec_test")
        // Override a developer `.env` so OAuth capability flags stay off in CI/local runs.
        .env("GOOGLE_KEY", "")
        .env("GOOGLE_SECRET", "")
        .env("GITHUB_KEY", "")
        .env("GITHUB_SECRET", "")
        .env("TWITTER_KEY", "")
        .env("TWITTER_SECRET", "")
        .env("SLACK_KEY", "")
        .env("SLACK_SECRET", "")
        .env("MICROSOFT_KEY", "")
        .env("MICROSOFT_SECRET", "")
        .env("OKTA_KEY", "")
        .env("OKTA_SECRET", "")
        .env("OKTA_AUDIENCE", "")
        .envs(extra.iter().copied())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn backend");
    let base = format!("http://127.0.0.1:{port}");
    let client = reqwest::Client::new();
    for _ in 0..50 {
        if client
            .get(format!("{base}/healthz"))
            .send()
            .await
            .ok()
            .is_some_and(|r| r.status().is_success())
        {
            return Server { child, base, db };
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    let _ = child.kill();
    let _ = child.wait();
    panic!("backend did not become healthy");
}

fn server_bin() -> PathBuf {
    let path =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/debug/retrospected-server");
    assert!(
        path.is_file(),
        "missing server binary at {}; run cargo build -p retrospected-server before cargo test",
        path.display()
    );
    path
}

fn cookie_from(response: &reqwest::Response) -> String {
    response
        .headers()
        .get_all(reqwest::header::SET_COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .find_map(|value| value.split(';').next().map(str::to_owned))
        .expect("set-cookie")
}

#[tokio::test]
async fn http_contract() {
    let server = boot().await;
    let client = reqwest::Client::new();
    let ping = client
        .get(format!("{}/api/ping", server.base))
        .send()
        .await
        .unwrap();
    assert_eq!(ping.text().await.unwrap(), "pong");

    let caps: Value = client
        .get(format!("{}/api/admin/self-hosting", server.base))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(caps["selfHosted"], true);
    assert_eq!(caps["oAuth"]["google"], false);
    assert_eq!(caps["adminEmail"], "admin@localhost");

    let anon = client
        .post(format!("{}/api/auth/anonymous/login", server.base))
        .json(&serde_json::json!({"username": "ANONUSER__Ada__ANONUSER", "password": "secret"}))
        .send()
        .await
        .unwrap();
    assert_eq!(anon.status(), 200);
    let cookie = cookie_from(&anon);
    let me: Value = client
        .get(format!("{}/api/me", server.base))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(me["name"], "Ada");
    assert_eq!(me["accountType"], "anonymous");

    // The home page starts a retro with Content-Type: application/json and no body.
    let created = client
        .post(format!("{}/api/create", server.base))
        .header("cookie", &cookie)
        .header("content-type", "application/json")
        .body("")
        .send()
        .await
        .unwrap();
    assert_eq!(
        created.status(),
        200,
        "starting a retro must accept an empty JSON body, got {}",
        created.status()
    );
    let created: Value = created.json().await.unwrap();
    let session_id = created["id"].as_str().unwrap().to_owned();
    assert_eq!(created["columns"].as_array().unwrap().len(), 3);
    assert!(created["encrypted"].is_null());

    let encrypted = client
        .post(format!("{}/api/create", server.base))
        .header("cookie", &cookie)
        .header("content-type", "application/json")
        .body(r#"{"encryptedCheck":"check-value"}"#)
        .send()
        .await
        .unwrap();
    assert_eq!(encrypted.status(), 200);
    let encrypted: Value = encrypted.json().await.unwrap();
    assert_eq!(encrypted["encrypted"], "check-value");
    let encrypted_id = encrypted["id"].as_str().unwrap();

    let summary_anon = client
        .post(format!("{}/api/ai/summary", server.base))
        .json(&serde_json::json!({"id": encrypted_id}))
        .send()
        .await
        .unwrap();
    assert_eq!(summary_anon.status(), 401, "summary requires a login");
    let stored_anon = client
        .get(format!("{}/api/ai/summary/{encrypted_id}", server.base))
        .send()
        .await
        .unwrap();
    assert_eq!(
        stored_anon.status(),
        401,
        "reading a summary requires a login"
    );
    let edit_anon = client
        .patch(format!("{}/api/ai/summary/{encrypted_id}", server.base))
        .json(&serde_json::json!({"summary": "edited"}))
        .send()
        .await
        .unwrap();
    assert_eq!(
        edit_anon.status(),
        401,
        "editing a summary requires a login"
    );

    let summary_encrypted = client
        .post(format!("{}/api/ai/summary", server.base))
        .header("cookie", &cookie)
        .json(&serde_json::json!({"id": encrypted_id}))
        .send()
        .await
        .unwrap();
    assert_eq!(
        summary_encrypted.status(),
        403,
        "an encrypted board must not be sent to the model"
    );

    psql(
        &server.db,
        &format!("UPDATE sessions SET options_blur_cards = true WHERE id = '{session_id}'"),
    );
    let summary_blurred = client
        .post(format!("{}/api/ai/summary", server.base))
        .header("cookie", &cookie)
        .json(&serde_json::json!({"id": session_id}))
        .send()
        .await
        .unwrap();
    assert_eq!(summary_blurred.status(), 403, "blurred cards stay hidden");
    psql(
        &server.db,
        &format!("UPDATE sessions SET options_blur_cards = false WHERE id = '{session_id}'"),
    );

    let summary_missing_key = client
        .post(format!("{}/api/ai/summary", server.base))
        .header("cookie", &cookie)
        .json(&serde_json::json!({"id": session_id}))
        .send()
        .await
        .unwrap();
    assert_eq!(summary_missing_key.status(), 500);
    assert_eq!(
        summary_missing_key.text().await.unwrap(),
        "AI is not configured"
    );
    let stored: Value = client
        .get(format!("{}/api/ai/summary/{session_id}", server.base))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        stored["summary"].is_null(),
        "a new board has no saved summary"
    );
    assert_eq!(stored["stale"], false);

    let taken = format!("taken-{}@example.com", std::process::id());
    let taken_user = format!("user-taken-{}", std::process::id());
    let taken_identity = format!("identity-taken-{}", std::process::id());
    psql(
        &server.db,
        &format!("INSERT INTO users (id, name, email) VALUES ('{taken_user}', 'Taken', '{taken}')"),
    );
    psql(
        &server.db,
        &format!(
            "INSERT INTO users_identities (id, user_id, account_type, username) VALUES ('{taken_identity}', '{taken_user}', 'google', '{taken}')"
        ),
    );
    let hijack = client
        .post(format!("{}/api/register", server.base))
        .json(&serde_json::json!({"name": "Hijack", "username": taken, "password": "stolen-password", "language": "en-GB"}))
        .send()
        .await
        .unwrap();
    assert_eq!(
        hijack.status(),
        403,
        "a password must not attach to an existing email"
    );
    assert_eq!(hijack.text().await.unwrap(), "User already exists");
    assert_eq!(
        client
            .post(format!("{}/api/auth/login", server.base))
            .json(&serde_json::json!({"username": taken, "password": "stolen-password"}))
            .send()
            .await
            .unwrap()
            .status(),
        403,
        "the rejected password must not log in"
    );

    let email = format!("ada-{}@example.com", std::process::id());
    let registered: Value = client
        .post(format!("{}/api/register", server.base))
        .header("cookie", &cookie)
        .json(&serde_json::json!({"name": "Ada Lovelace", "username": email, "password": "correct-horse", "language": "en-GB"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(registered["loggedIn"], true);
    let cookie = cookie_from(
        &client
            .post(format!("{}/api/auth/login", server.base))
            .json(&serde_json::json!({"username": email, "password": "correct-horse"}))
            .send()
            .await
            .unwrap(),
    );

    let quota: Value = client
        .get(format!("{}/api/quota", server.base))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(quota["quota"], 50);

    let previous: Value = client
        .get(format!("{}/api/previous", server.base))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(previous
        .as_array()
        .unwrap()
        .iter()
        .any(|item| item["id"] == session_id));

    let renamed: Value = client
        .post(format!("{}/api/me/username", server.base))
        .header("cookie", &cookie)
        .json(&serde_json::json!({"name": "Ada Lovelace"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(renamed["name"], "Ada Lovelace");
    let translated: Value = client
        .post(format!("{}/api/me/language", server.base))
        .header("cookie", &cookie)
        .json(&serde_json::json!({"language": "fr-FR"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(translated["language"], "fr-FR");
    assert_eq!(
        client
            .delete(format!("{}/api/session/{session_id}", server.base))
            .header("cookie", &cookie)
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    let gmail: bool = client
        .get(format!("{}/api/stripe/domain/gmail.com", server.base))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let custom: bool = client
        .get(format!(
            "{}/api/stripe/domain/retrospected.com",
            server.base
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(!gmail);
    assert!(custom);

    let missing = client
        .post(format!("{}/api/reset", server.base))
        .json(&serde_json::json!({"email": "missing@example.com"}))
        .send()
        .await
        .unwrap();
    assert_eq!(missing.status(), 404);
    assert_eq!(
        client
            .post(format!("{}/api/reset", server.base))
            .json(&serde_json::json!({"email": email}))
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    let code = psql(
        &server.db,
        &format!("SELECT email_verification FROM users_identities WHERE username = '{email}'"),
    );
    assert!(!code.is_empty());
    let reset = client
        .post(format!("{}/api/reset-password", server.base))
        .json(&serde_json::json!({"email": email, "code": code, "password": "new-password"}))
        .send()
        .await
        .unwrap();
    assert_eq!(reset.status(), 200);
    let cookie = cookie_from(&reset);

    let webhook = client
        .post(format!("{}/api/stripe/webhook", server.base))
        .header("stripe-signature", "t=1,v1=deadbeef")
        .body("{}")
        .send()
        .await
        .unwrap();
    assert_eq!(webhook.status(), 400);

    let ai = client
        .post(format!("{}/api/ai/chat", server.base))
        .json(&serde_json::json!({"id": "c", "messages": []}))
        .send()
        .await
        .unwrap();
    assert_eq!(ai.status(), 401);

    let demo: Value = client
        .post(format!("{}/api/demo", server.base))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(demo["demo"], true);
    assert_eq!(demo["name"], "My Retro Demo");

    let deleted = client
        .delete(format!("{}/api/me", server.base))
        .header("cookie", &cookie)
        .json(
            &serde_json::json!({"deleteSessions": true, "deletePosts": true, "deleteVotes": true}),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(deleted.status(), 200);
    assert_eq!(
        client
            .get(format!("{}/api/me", server.base))
            .header("cookie", &cookie)
            .send()
            .await
            .unwrap()
            .status(),
        401
    );
}

#[tokio::test]
async fn oauth_callback_without_the_starter_cookie_does_not_log_in() {
    let server = boot_with(
        5,
        &[("GOOGLE_KEY", "test-key"), ("GOOGLE_SECRET", "test-secret")],
    )
    .await;
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    let start = client
        .get(format!("{}/api/auth/google", server.base))
        .send()
        .await
        .unwrap();
    assert!(
        start.status().is_redirection(),
        "google start returned {}",
        start.status()
    );
    let cookie = cookie_from(&start);
    let location = start
        .headers()
        .get("location")
        .and_then(|value| value.to_str().ok())
        .unwrap_or("");
    let state = location
        .split("state=")
        .nth(1)
        .and_then(|value| value.split('&').next())
        .unwrap_or("");
    assert!(!state.is_empty(), "authorize url included state");
    let callback = client
        .get(format!(
            "{}/api/auth/google/callback?code=nope&state={state}",
            server.base
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(callback.status(), 403);
    assert_eq!(
        client
            .get(format!("{}/api/me", server.base))
            .header("cookie", &cookie)
            .send()
            .await
            .unwrap()
            .status(),
        401,
        "a callback without the starter cookie must not authenticate that session"
    );
}

#[tokio::test]
async fn admin_routes_follow_the_self_hosted_flag() {
    let client = reqwest::Client::new();
    let hosted = boot_with(2, &[("SELF_HOSTED", "false")]).await;
    let caps: Value = client
        .get(format!("{}/api/admin/self-hosting", hosted.base))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(caps["adminEmail"], "");
    let hosted_cookie = register_admin(&client, &hosted.base).await;
    assert_eq!(
        client
            .get(format!("{}/api/admin/users", hosted.base))
            .header("cookie", &hosted_cookie)
            .send()
            .await
            .unwrap()
            .status(),
        403,
        "hosted deployments must not expose admin mutations"
    );

    let local = boot_with(3, &[]).await;
    let local_cookie = register_admin(&client, &local.base).await;
    assert_eq!(
        client
            .get(format!("{}/api/admin/users", local.base))
            .header("cookie", &local_cookie)
            .send()
            .await
            .unwrap()
            .status(),
        200,
        "the configured self-hosted admin email can list users"
    );

    let seeded = boot_with(4, &[("SELF_HOSTED_ADMIN_PASSWORD", "seed-secret")]).await;
    let seeded_login = client
        .post(format!("{}/api/auth/login", seeded.base))
        .json(&serde_json::json!({"username": "admin@localhost", "password": "seed-secret"}))
        .send()
        .await
        .unwrap();
    assert_eq!(seeded_login.status(), 200, "the seeded admin can log in");
    let taken = client
        .post(format!("{}/api/register", seeded.base))
        .json(&serde_json::json!({"name": "Other", "username": "admin@localhost", "password": "other-password", "language": "en-GB"}))
        .send()
        .await
        .unwrap();
    assert_eq!(
        taken.status(),
        403,
        "the seeded admin email is already taken"
    );
}

async fn register_admin(client: &reqwest::Client, base: &str) -> String {
    let registered = client
        .post(format!("{base}/api/register"))
        .json(&serde_json::json!({"name": "Admin", "username": "admin@localhost", "password": "admin-password", "language": "en-GB"}))
        .send()
        .await
        .unwrap();
    assert_eq!(registered.status(), 200, "admin registration");
    cookie_from(&registered)
}

#[tokio::test]
async fn unverified_password_cannot_log_in_when_mail_is_configured() {
    let server = boot_with(
        1,
        &[
            ("SELF_HOSTED", "false"),
            ("MAIL_SMTP_HOST", "127.0.0.1"),
            ("MAIL_PORT", "1"),
            ("MAIL_SECURE", "false"),
            ("MAIL_SENDER", "test@example.com"),
        ],
    )
    .await;
    let client = reqwest::Client::new();
    let email = format!("verify-{}@example.com", std::process::id());
    let registered = client
        .post(format!("{}/api/register", server.base))
        .json(&serde_json::json!({"name": "Ada Lovelace", "username": email, "password": "correct-horse", "language": "en-GB"}))
        .send()
        .await
        .unwrap();
    assert_eq!(registered.status(), 200);
    let registered: Value = registered.json().await.unwrap();
    assert_eq!(registered["loggedIn"], false);
    assert_eq!(
        client
            .post(format!("{}/api/auth/login", server.base))
            .json(&serde_json::json!({"username": email, "password": "correct-horse"}))
            .send()
            .await
            .unwrap()
            .status(),
        403,
        "login must wait until the verification code is accepted"
    );
    let missing_reset = client
        .post(format!("{}/api/reset", server.base))
        .json(&serde_json::json!({"email": "missing@example.com"}))
        .send()
        .await
        .unwrap();
    assert_eq!(
        missing_reset.status(),
        200,
        "hosted reset must not reveal missing emails"
    );
    let missing_code = client
        .post(format!("{}/api/validate", server.base))
        .json(&serde_json::json!({"email": "missing@example.com", "code": "nope"}))
        .send()
        .await
        .unwrap();
    assert_eq!(missing_code.status(), 403);
    assert_eq!(missing_code.text().await.unwrap(), "Code not valid");
    let code = psql(
        &server.db,
        &format!("SELECT email_verification FROM users_identities WHERE username = '{email}'"),
    );
    assert!(!code.is_empty());
    let validated = client
        .post(format!("{}/api/validate", server.base))
        .json(&serde_json::json!({"email": email, "code": code}))
        .send()
        .await
        .unwrap();
    assert_eq!(validated.status(), 200);
    assert_eq!(
        client
            .post(format!("{}/api/auth/login", server.base))
            .json(&serde_json::json!({"username": email, "password": "correct-horse"}))
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
}

#[tokio::test]
async fn login_rotates_the_session_and_logout_clears_it() {
    let server = boot_with(9, &[]).await;
    let client = reqwest::Client::new();
    let anon = client
        .post(format!("{}/api/auth/anonymous/login", server.base))
        .json(&serde_json::json!({"username": "ANONUSER__Ada__ANONUSER", "password": "secret"}))
        .send()
        .await
        .unwrap();
    let first = cookie_from(&anon);
    let email = format!("rotate-{}@example.com", std::process::id());
    let registered = client
        .post(format!("{}/api/register", server.base))
        .header("cookie", &first)
        .json(&serde_json::json!({"name": "Ada", "username": email, "password": "correct-horse", "language": "en-GB"}))
        .send()
        .await
        .unwrap();
    assert_eq!(registered.status(), 200);
    let second = cookie_from(&registered);
    assert_ne!(first, second, "login must issue a new session cookie");
    let logout = client
        .post(format!("{}/api/logout", server.base))
        .header("cookie", &second)
        .send()
        .await
        .unwrap();
    let cleared = logout
        .headers()
        .get_all(reqwest::header::SET_COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .any(|value| value.to_ascii_lowercase().contains("max-age=0"));
    assert!(cleared, "logout must expire connect.sid");
}

#[tokio::test]
async fn unsigned_slack_and_empty_stripe_secret_are_rejected() {
    let server = boot_with(8, &[]).await;
    let client = reqwest::Client::new();
    let slack = client
        .post(format!("{}/api/slack/create", server.base))
        .header("content-type", "application/json")
        .body(r#"{"user_id":"U1","text":"retro","response_url":"https://example.com/hook"}"#)
        .send()
        .await
        .unwrap();
    assert_eq!(slack.status(), 401, "slack commands need a signature");

    let unsigned = boot_with(7, &[("STRIPE_WEBHOOK_SECRET", "")]).await;
    let webhook = client
        .post(format!("{}/api/stripe/webhook", unsigned.base))
        .header("stripe-signature", "t=1,v1=deadbeef")
        .body("{}")
        .send()
        .await
        .unwrap();
    assert_eq!(
        webhook.status(),
        400,
        "an empty webhook secret must not verify"
    );
}

#[tokio::test]
async fn socket_refuses_anonymous_edits_and_locked_board_reads() {
    let server = boot_with(6, &[]).await;
    let client = reqwest::Client::new();
    let anon = client
        .post(format!("{}/api/auth/anonymous/login", server.base))
        .json(&serde_json::json!({"username": "ANONUSER__Ada__ANONUSER", "password": "secret"}))
        .send()
        .await
        .unwrap();
    let cookie = cookie_from(&anon);
    let created: Value = client
        .post(format!("{}/api/create", server.base))
        .header("cookie", &cookie)
        .header("content-type", "application/json")
        .body("")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let session_id = created["id"].as_str().unwrap();
    let edit = socket_roundtrip(
        &server.base,
        None,
        "retrospected/posts/edit",
        &serde_json::json!({
            "sessionId": session_id,
            "ack": "1",
            "payload": {"post": {"id": "missing", "content": "x", "column": 0, "rank": "a"}, "groupId": null}
        }),
    )
    .await;
    assert!(
        edit.contains("action_unauthorised"),
        "an edit with no user must be refused, got {edit}"
    );

    psql(
        &server.db,
        &format!("UPDATE sessions SET locked = true WHERE id = '{session_id}'"),
    );
    let request = socket_roundtrip(
        &server.base,
        None,
        "retrospected/session/request",
        &serde_json::json!({"sessionId": session_id, "ack": "2", "payload": null}),
    )
    .await;
    assert!(
        request.contains("locked"),
        "a stranger must not read a locked board, got {request}"
    );
}

struct PollingSocket {
    client: reqwest::Client,
    url: String,
}

async fn open_socket(base: &str, cookie: Option<&str>) -> PollingSocket {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap();
    let mut open = client.get(format!("{base}/socket.io/?EIO=4&transport=polling"));
    if let Some(cookie) = cookie {
        open = open.header("cookie", cookie);
    }
    let opened = open.send().await.unwrap().text().await.unwrap();
    let sid = opened
        .split("\"sid\":\"")
        .nth(1)
        .and_then(|value| value.split('"').next())
        .unwrap_or("")
        .to_owned();
    assert!(!sid.is_empty(), "socket handshake returned {opened}");
    let url = format!("{base}/socket.io/?EIO=4&transport=polling&sid={sid}");
    client
        .post(&url)
        .header("content-type", "text/plain;charset=UTF-8")
        .body("40")
        .send()
        .await
        .unwrap();
    let _ = client.get(&url).send().await.unwrap().text().await;
    PollingSocket { client, url }
}

impl PollingSocket {
    async fn emit(&self, event: &str, payload: &Value) {
        let packet = format!("42{}", serde_json::json!([event, payload]));
        self.client
            .post(&self.url)
            .header("content-type", "text/plain;charset=UTF-8")
            .body(packet)
            .send()
            .await
            .unwrap();
    }
}

async fn socket_roundtrip(
    base: &str,
    cookie: Option<&str>,
    event: &str,
    payload: &Value,
) -> String {
    let socket = open_socket(base, cookie).await;
    socket.emit(event, payload).await;
    let mut body = String::new();
    for _ in 0..4 {
        let chunk = socket
            .client
            .get(&socket.url)
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        if chunk.is_empty() {
            continue;
        }
        body.push_str(&chunk);
        if body.contains("action_unauthorised") || body.contains("\"type\":\"locked\"") {
            break;
        }
    }
    body
}

async fn anonymous_user(client: &reqwest::Client, base: &str, name: &str) -> (String, String) {
    let response = client
        .post(format!("{base}/api/auth/anonymous/login"))
        .json(&serde_json::json!({
            "username": format!("ANONUSER__{name}__ANONUSER"),
            "password": "secret",
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200, "{name} should be able to log in");
    let cookie = cookie_from(&response);
    let me: Value = client
        .get(format!("{base}/api/me"))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let id = me["id"].as_str().unwrap_or("").to_owned();
    assert!(!id.is_empty(), "{name} should have a user id, got {me}");
    (cookie, id)
}

fn stored_post(db: &str, id: &str) -> Option<(String, String, String)> {
    let row = psql(
        db,
        &format!("SELECT content, COALESCE(action, ''), user_id FROM posts WHERE id = '{id}'"),
    );
    if row.is_empty() {
        return None;
    }
    let mut parts = row.splitn(3, '|');
    Some((
        parts.next().unwrap_or("").to_owned(),
        parts.next().unwrap_or("").to_owned(),
        parts.next().unwrap_or("").to_owned(),
    ))
}

async fn wait_for_post(db: &str, id: &str, content: &str, action: &str, author: &str) {
    let mut last = String::from("<missing>");
    for _ in 0..30 {
        if let Some((stored_content, stored_action, stored_author)) = stored_post(db, id) {
            last = format!("{stored_content}|{stored_action}|{stored_author}");
            if stored_content == content && stored_action == action && stored_author == author {
                return;
            }
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("post {id} was {last}, wanted {content}|{action}|{author}");
}

#[tokio::test]
async fn a_logged_in_participant_can_set_an_action_on_another_authors_card() {
    let server = boot_with(1, &[]).await;
    let client = reqwest::Client::new();
    let (owner_cookie, _) = anonymous_user(&client, &server.base, "Ada").await;
    let (author_cookie, author_id) = anonymous_user(&client, &server.base, "Bea").await;
    let (peer_cookie, _) = anonymous_user(&client, &server.base, "Cy").await;
    let created: Value = client
        .post(format!("{}/api/create", server.base))
        .header("cookie", &owner_cookie)
        .header("content-type", "application/json")
        .body("")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let session_id = created["id"].as_str().unwrap();
    let post_id = "b7c1c0a0-6530-4c1a-9c1a-000000000653";
    let content = "Ship the notes";

    let author = open_socket(&server.base, Some(&author_cookie)).await;
    author
        .emit(
            "retrospected/posts/add/success",
            &serde_json::json!({
                "sessionId": session_id,
                "ack": "1",
                "payload": {
                    "id": post_id,
                    "content": content,
                    "column": 0,
                    "action": null,
                    "giphy": null,
                    "rank": "m",
                    "group": null
                }
            }),
        )
        .await;
    wait_for_post(&server.db, post_id, content, "", &author_id).await;

    let owner = open_socket(&server.base, Some(&owner_cookie)).await;
    owner
        .emit(
            "retrospected/posts/edit",
            &serde_json::json!({
                "sessionId": session_id,
                "ack": "2",
                "payload": {
                    "post": {
                        "id": post_id,
                        "content": content,
                        "action": "Book a follow-up",
                        "giphy": null,
                        "column": 0,
                        "rank": "m"
                    },
                    "groupId": null
                }
            }),
        )
        .await;
    wait_for_post(&server.db, post_id, content, "Book a follow-up", &author_id).await;

    let peer = open_socket(&server.base, Some(&peer_cookie)).await;
    peer.emit(
        "retrospected/posts/edit",
        &serde_json::json!({
            "sessionId": session_id,
            "ack": "3",
            "payload": {
                "post": {
                    "id": post_id,
                    "content": content,
                    "action": "Bring it to the next retro",
                    "giphy": null,
                    "column": 0,
                    "rank": "m"
                },
                "groupId": null
            }
        }),
    )
    .await;
    wait_for_post(
        &server.db,
        post_id,
        content,
        "Bring it to the next retro",
        &author_id,
    )
    .await;

    let rejected = socket_roundtrip(
        &server.base,
        Some(&peer_cookie),
        "retrospected/posts/edit",
        &serde_json::json!({
            "sessionId": session_id,
            "ack": "4",
            "payload": {
                "post": {
                    "id": post_id,
                    "content": "rewritten by someone else",
                    "action": "Bring it to the next retro",
                    "giphy": null,
                    "column": 0,
                    "rank": "m"
                },
                "groupId": null
            }
        }),
    )
    .await;
    assert!(
        rejected.contains("action_unauthorised"),
        "rewriting another author's card must be refused, got {rejected}"
    );
    let (stored_content, stored_action, stored_author) = stored_post(&server.db, post_id)
        .expect("the card should still be stored after the refused edit");
    assert_eq!(
        (
            stored_content.as_str(),
            stored_action.as_str(),
            stored_author.as_str()
        ),
        (content, "Bring it to the next retro", author_id.as_str()),
        "a refused text edit must leave the card, its action, and its author unchanged"
    );
}
