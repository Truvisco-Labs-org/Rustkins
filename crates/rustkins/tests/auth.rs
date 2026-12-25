mod common;

use common::sample_job;
use reqwest::StatusCode;
use reqwest::redirect::Policy;
use rustkins::{Config, Role, RustkinsError, TokenStore, spawn_server};

fn client() -> reqwest::Client {
    reqwest::Client::builder()
        .redirect(Policy::none())
        .build()
        .expect("build client")
}

#[tokio::test]
async fn api_tokens_enforce_read_and_write_roles() {
    let tmp = tempfile::tempdir().unwrap();
    let store = TokenStore::new(tmp.path());
    let read = store.create("reader", Role::Read).unwrap();
    let write = store.create("writer", Role::Write).unwrap();
    let server = spawn_server(Config::new(tmp.path()).with_executors(1))
        .await
        .unwrap();
    let base = server.url();
    let http = client();

    // Health stays public.
    let response = http.get(format!("{base}/healthz")).send().await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);

    // No token is rejected with a JSON error and a Bearer challenge.
    let response = http.get(format!("{base}/api/jobs")).send().await.unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let challenge = response
        .headers()
        .get("www-authenticate")
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_owned();
    assert_eq!(challenge, "Bearer");
    let body: serde_json::Value = response.json().await.unwrap();
    assert!(
        body["error"]
            .as_str()
            .unwrap()
            .contains("authentication required"),
        "{body}"
    );

    // A wrong token is rejected.
    let response = http
        .get(format!("{base}/api/jobs"))
        .bearer_auth("rk_wrong")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let body: serde_json::Value = response.json().await.unwrap();
    assert!(
        body["error"]
            .as_str()
            .unwrap()
            .contains("invalid API token"),
        "{body}"
    );

    // Read tokens can list and get.
    let response = http
        .get(format!("{base}/api/jobs"))
        .bearer_auth(&read.token)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);

    // Read tokens cannot change state.
    let response = http
        .post(format!("{base}/api/jobs"))
        .bearer_auth(&read.token)
        .json(&sample_job("denied", &[("Build", &["echo no"])]))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let body: serde_json::Value = response.json().await.unwrap();
    assert!(
        body["error"]
            .as_str()
            .unwrap()
            .contains("write role required"),
        "{body}"
    );

    // Write tokens can create jobs and trigger builds.
    let response = http
        .post(format!("{base}/api/jobs"))
        .bearer_auth(&write.token)
        .json(&sample_job("allowed", &[("Build", &["echo yes"])]))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);

    let response = http
        .post(format!("{base}/api/jobs/allowed/builds"))
        .bearer_auth(&write.token)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);

    let response = http
        .get(format!("{base}/api/jobs/allowed/builds/1"))
        .bearer_auth(&read.token)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);

    // A revoked token stops working immediately.
    assert!(store.revoke("writer").unwrap());
    let response = http
        .post(format!("{base}/api/jobs/allowed/builds"))
        .bearer_auth(&write.token)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

    server.shutdown().await;
}

#[tokio::test]
async fn browser_login_sessions_enforce_roles_and_csrf_and_logout() {
    let tmp = tempfile::tempdir().unwrap();
    let store = TokenStore::new(tmp.path());
    let read = store.create("reader", Role::Read).unwrap();
    let write = store.create("writer", Role::Write).unwrap();
    let server = spawn_server(Config::new(tmp.path()).with_executors(1))
        .await
        .unwrap();
    let base = server.url();
    let http = client();

    // Browser GET without a session redirects to login with a next path.
    let response = http.get(format!("{base}/")).send().await.unwrap();
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(
        response.headers().get("location").unwrap(),
        "/login?next=%2F"
    );

    // API requests from a browser without a token get JSON, not HTML.
    let response = http.get(format!("{base}/api/jobs")).send().await.unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert!(
        response
            .headers()
            .get("content-type")
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("application/json")
    );

    let login = http.get(format!("{base}/login")).send().await.unwrap();
    assert_eq!(login.status(), StatusCode::OK);
    let login_html = login.text().await.unwrap();
    assert!(login_html.contains("action=\"/login\""), "{login_html}");
    assert!(login_html.contains("type=\"password\""), "{login_html}");

    // Bad token shows the form again.
    let response = http
        .post(format!("{base}/login"))
        .header("content-type", "application/x-www-form-urlencoded")
        .body("token=rk_wrong&next=%2F")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let body = response.text().await.unwrap();
    assert!(body.contains("Invalid token"), "{body}");

    // Read login works.
    let response = http
        .post(format!("{base}/login"))
        .header("content-type", "application/x-www-form-urlencoded")
        .body(format!("token={}&next=%2F", read.token))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(response.headers().get("location").unwrap(), "/");
    let set_cookie = response
        .headers()
        .get("set-cookie")
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();
    assert!(set_cookie.contains("rustkins_session="), "{set_cookie}");
    assert!(set_cookie.contains("HttpOnly"), "{set_cookie}");
    assert!(set_cookie.contains("SameSite=Lax"), "{set_cookie}");
    assert!(set_cookie.contains("Max-Age=14400"), "{set_cookie}");
    let read_cookie = set_cookie.split(';').next().unwrap().to_owned();

    let home = http
        .get(format!("{base}/"))
        .header("cookie", &read_cookie)
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(
        home.contains("Signed in as <strong>reader</strong> (read)"),
        "{home}"
    );
    assert!(home.contains("Read-only access"), "{home}");
    assert!(!home.contains("action=\"/ui/jobs\""), "{home}");

    // Read session cannot create a job, even with a same-origin header.
    let response = http
        .post(format!("{base}/ui/jobs"))
        .header("cookie", &read_cookie)
        .header("origin", &base)
        .header("content-type", "application/x-www-form-urlencoded")
        .body("name=blocked&description=&pipeline=stages%3A+%5B%5D")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let body = response.text().await.unwrap();
    assert!(body.contains("write role required"), "{body}");

    // Read session can read pages and APIs.
    let response = http
        .get(format!("{base}/api/jobs"))
        .header("cookie", &read_cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);

    // Write login works with an explicit next path.
    let response = http
        .post(format!("{base}/login"))
        .header("content-type", "application/x-www-form-urlencoded")
        .body(format!("token={}&next=%2Fjobs%2Fdemo", write.token))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(response.headers().get("location").unwrap(), "/jobs/demo");
    let write_cookie = response
        .headers()
        .get("set-cookie")
        .unwrap()
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned();

    // Open redirect targets fall back to "/".
    let response = http
        .post(format!("{base}/login"))
        .header("content-type", "application/x-www-form-urlencoded")
        .body(format!("token={}&next=%2F%2Fevil.example", write.token))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(response.headers().get("location").unwrap(), "/");

    // Write session can create a job when the Origin matches.
    let response = http
        .post(format!("{base}/ui/jobs"))
        .header("cookie", &write_cookie)
        .header("origin", &base)
        .header("content-type", "application/x-www-form-urlencoded")
        .body(
            "name=demo&description=&pipeline=stages%3A%0A++-+name%3A+Build%0A++++steps%3A%0A++++++-+sh%3A+echo+hello%0A",
        )
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(response.headers().get("location").unwrap(), "/jobs/demo");

    // A cross-site post with a valid write cookie is rejected.
    let response = http
        .post(format!("{base}/ui/jobs/demo/builds"))
        .header("cookie", &write_cookie)
        .header("origin", "http://evil.example")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let body = response.text().await.unwrap();
    assert!(body.contains("cross-site requests"), "{body}");

    // The same post with a matching Origin succeeds.
    let response = http
        .post(format!("{base}/ui/jobs/demo/builds"))
        .header("cookie", &write_cookie)
        .header("origin", &base)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(
        response.headers().get("location").unwrap(),
        "/jobs/demo/builds/1"
    );

    // Logout clears the session and removes the server-side session.
    let response = http
        .post(format!("{base}/logout"))
        .header("cookie", &write_cookie)
        .header("origin", &base)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(response.headers().get("location").unwrap(), "/login");
    let cleared = response
        .headers()
        .get("set-cookie")
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();
    assert!(cleared.contains("Max-Age=0"), "{cleared}");

    let response = http
        .get(format!("{base}/"))
        .header("cookie", &write_cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(
        response.headers().get("location").unwrap(),
        "/login?next=%2F"
    );

    // Cross-site logout is rejected.
    let response = http
        .post(format!("{base}/logout"))
        .header("origin", "http://evil.example")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);

    // Revoking a token ends existing browser sessions for that token immediately.
    let response = http
        .post(format!("{base}/login"))
        .header("content-type", "application/x-www-form-urlencoded")
        .body(format!("token={}&next=%2F", write.token))
        .send()
        .await
        .unwrap();
    let active_cookie = response
        .headers()
        .get("set-cookie")
        .unwrap()
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned();
    let response = http
        .get(format!("{base}/api/jobs"))
        .header("cookie", &active_cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert!(store.revoke("writer").unwrap());
    let response = http
        .get(format!("{base}/api/jobs"))
        .header("cookie", &active_cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

    server.shutdown().await;
}

#[tokio::test]
async fn serve_refuses_non_local_address_without_tokens() {
    let tmp = tempfile::tempdir().unwrap();
    let addr = "0.0.0.0:0".parse().unwrap();
    let error = rustkins::serve(Config::new(tmp.path()), addr)
        .await
        .unwrap_err();
    assert!(matches!(error, RustkinsError::AuthRequired), "{error}");
    let message = error.to_string();
    assert!(message.contains("non-local"), "{message}");
    assert!(message.contains("token"), "{message}");
}

#[tokio::test]
async fn token_login_and_logout_cookies_are_secure_behind_https_proxy() {
    let tmp = tempfile::tempdir().unwrap();
    let token = TokenStore::new(tmp.path())
        .create("writer", Role::Write)
        .unwrap();
    let server = spawn_server(Config::new(tmp.path()).with_executors(1))
        .await
        .unwrap();
    let base = server.url();
    let http = client();

    let response = http
        .post(format!("{base}/login"))
        .header("x-forwarded-proto", "https")
        .header("content-type", "application/x-www-form-urlencoded")
        .body(format!("token={}&next=%2F", token.token))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    let cookie = response
        .headers()
        .get("set-cookie")
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();
    assert!(cookie.contains("; Secure"), "{cookie}");
    assert!(cookie.contains("HttpOnly"), "{cookie}");
    assert!(cookie.contains("SameSite=Lax"), "{cookie}");

    let logout = http
        .post(format!("{base}/logout"))
        .header("x-forwarded-proto", "https")
        .header("cookie", cookie.split(';').next().unwrap())
        .send()
        .await
        .unwrap();
    assert_eq!(logout.status(), StatusCode::SEE_OTHER);
    let cleared = logout
        .headers()
        .get("set-cookie")
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();
    assert!(cleared.contains("Max-Age=0"), "{cleared}");
    assert!(cleared.contains("; Secure"), "{cleared}");

    let response = http
        .post(format!("{base}/login"))
        .header("content-type", "application/x-www-form-urlencoded")
        .body(format!("token={}&next=%2F", token.token))
        .send()
        .await
        .unwrap();
    let cookie = response
        .headers()
        .get("set-cookie")
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();
    assert!(!cookie.contains("Secure"), "{cookie}");
    assert!(cookie.contains("Max-Age=14400"), "{cookie}");

    server.shutdown().await;
}

#[tokio::test]
async fn browser_sessions_survive_server_restart() {
    let tmp = tempfile::tempdir().unwrap();
    let token = TokenStore::new(tmp.path())
        .create("writer", Role::Write)
        .unwrap();
    let server = spawn_server(Config::new(tmp.path()).with_executors(1))
        .await
        .unwrap();
    let base = server.url();
    let http = client();

    let response = http
        .post(format!("{base}/login"))
        .header("content-type", "application/x-www-form-urlencoded")
        .body(format!("token={}&next=%2F", token.token))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    let set_cookie = response
        .headers()
        .get("set-cookie")
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();
    assert!(set_cookie.contains("Max-Age=14400"), "{set_cookie}");
    let cookie = set_cookie.split(';').next().unwrap().to_owned();
    assert!(tmp.path().join("sessions.json").exists());
    server.shutdown().await;

    // A new server on the same data directory keeps the login session.
    let server = spawn_server(Config::new(tmp.path()).with_executors(1))
        .await
        .unwrap();
    let base = server.url();
    let response = http
        .get(format!("{base}/api/jobs"))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    server.shutdown().await;
}
