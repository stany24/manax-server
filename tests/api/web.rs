//! The web UI at `/web`: gate, sign-in with a cookie session, sign-out, CSRF, headers, translations, HTML refusals.

use axum::http::Method;
use axum::http::StatusCode;
use chrono::{DateTime, Duration, Utc};
use diesel::prelude::*;
use manax_library::ErrorCode;
use manax_server::db::DbError;
use manax_server::schema::sessions;
use manax_server::schema::users;

use crate::common::{Browser, PASSWORD, Server, Setup, WEB_HOST};

impl Server {
    /// The sessions stored: kind and expiry.
    async fn sessions(&self) -> Vec<(i32, DateTime<Utc>)> {
        self.db
            .run(|c| {
                sessions::table
                    .order(sessions::id)
                    .select((sessions::kind, sessions::expiry))
                    .load(c)
                    .map_err(DbError::from)
            })
            .await
            .unwrap()
    }
}

fn is_page(answer: &crate::common::Answer) -> bool {
    answer.header("content-type").starts_with("text/html") && answer.text().contains("<html")
}

#[tokio::test]
async fn with_the_feature_off_every_web_path_is_not_found() {
    let server = Server::with_web().await;
    server.set_web(false);
    let browser = Browser::new(&server);
    for path in [
        "/",
        "/web",
        "/web/",
        "/web/login",
        "/web/nothing",
        "/web/static/abc/app.css",
    ] {
        browser
            .get(path)
            .await
            .assert_refused(StatusCode::NOT_FOUND, ErrorCode::EndpointDoesNotExist);
    }
    browser
        .sign_in("reader", PASSWORD)
        .await
        .assert_refused(StatusCode::NOT_FOUND, ErrorCode::EndpointDoesNotExist);
    assert_eq!(server.sessions().await.len(), 1, "only the owner's client session");
    // As a path that does not exist at all.
    let unrouted = browser.get("/nothing").await;
    assert_eq!(unrouted.status, StatusCode::NOT_FOUND);
    assert_eq!(unrouted.text(), browser.get("/web").await.text());
}

#[tokio::test]
async fn the_root_leads_to_the_web_ui() {
    let server = Server::with_web().await;
    let answer = Browser::new(&server).get("/").await;
    assert_eq!(answer.status, StatusCode::TEMPORARY_REDIRECT);
    assert_eq!(answer.header("location"), "/web");
}

#[tokio::test]
async fn a_user_signs_in_sees_the_home_page_and_signs_out() {
    let server = Server::with_web().await;
    let browser = Browser::new(&server);

    let unsigned = browser.get("/web").await;
    assert_eq!(unsigned.status, StatusCode::SEE_OTHER);
    assert_eq!(unsigned.header("location"), "/web/login?next=%2Fweb");

    let login = browser.get("/web/login?next=%2Fweb").await;
    assert_eq!(login.status, StatusCode::OK);
    assert!(is_page(&login));
    let text = login.text();
    assert!(text.contains(r#"<html lang="en">"#), "{text}");
    assert!(text.contains(r#"name="password""#));
    assert!(text.contains(r#"name="next" value="/web""#));

    let signed_in = browser.sign_in("reader", PASSWORD).await;
    assert_eq!(signed_in.status, StatusCode::SEE_OTHER);
    assert_eq!(signed_in.header("location"), "/web");
    let cookie = signed_in.header("set-cookie");
    assert!(cookie.starts_with("manax_web_session="), "{cookie}");
    for part in ["HttpOnly", "SameSite=Lax", "Path=/web", "Max-Age=7776000"] {
        assert!(cookie.contains(part), "{part} in {cookie}");
    }
    assert!(!cookie.contains("Secure"));
    assert_eq!(
        server.sessions().await.len(),
        2,
        "the owner's client session and this one"
    );

    let home = browser.get("/web").await;
    assert_eq!(home.status, StatusCode::OK);
    assert!(is_page(&home));
    assert!(home.text().contains("reader"));
    assert!(home.text().contains("Sign out"));
    // A signed-in user has no use for the sign-in page.
    let again = browser.get("/web/login").await;
    assert_eq!(
        (again.status, again.header("location").as_str()),
        (StatusCode::SEE_OTHER, "/web")
    );

    let out = browser.post("/web/logout", &[]).await;
    assert_eq!(out.status, StatusCode::SEE_OTHER);
    assert_eq!(out.header("location"), "/web/login");
    assert!(out.header("set-cookie").contains("Max-Age=0"));
    assert_eq!(browser.cookie(), None);
    assert_eq!(server.sessions().await.len(), 1, "only the client session is left");
    assert_eq!(browser.get("/web").await.status, StatusCode::SEE_OTHER);

    assert_eq!(
        server.attempt_kinds().await.into_iter().skip(1).collect::<Vec<_>>(),
        [("Login".to_owned(), true), ("Logout".to_owned(), true)]
    );
}

#[tokio::test]
async fn the_cookie_is_the_sessions_and_never_a_refresh_token() {
    let server = Server::with_web().await;
    let browser = Browser::new(&server);
    browser.sign_in("reader", PASSWORD).await;
    let token = browser.cookie().unwrap();
    let hashed = server.sessions().await;
    assert_eq!(hashed.iter().map(|(kind, _)| *kind).collect::<Vec<_>>(), [0, 1]);

    // Not rotated: the browser sends requests in parallel.
    for _ in 0..3 {
        assert_eq!(browser.get("/web").await.status, StatusCode::OK);
    }
    assert_eq!(browser.cookie(), Some(token.clone()));
    assert_eq!(server.sessions().await.len(), 2);

    // The token opens nothing of the API and is no refresh token.
    server
        .call(Method::GET, "/api/features", Some(&token), None)
        .await
        .assert_refused(StatusCode::UNAUTHORIZED, ErrorCode::InvalidToken);
    for path in ["/api/auth/refresh", "/api/auth/resume"] {
        let answer = server
            .call(
                Method::POST,
                path,
                None,
                Some(serde_json::json!({ "refreshToken": token })),
            )
            .await;
        answer.assert_refused(StatusCode::UNAUTHORIZED, ErrorCode::InvalidToken);
    }
    assert_eq!(browser.get("/web").await.status, StatusCode::OK, "the session went on");
}

#[tokio::test]
async fn the_api_and_the_catalog_ignore_the_cookie() {
    let server = Server::with_web().await;
    let browser = Browser::new(&server);
    browser.sign_in("reader", PASSWORD).await;
    let cookie = format!("manax_web_session={}", browser.cookie().unwrap());
    let with_cookie = [("cookie", cookie.as_str())];
    for path in ["/api/features", "/api/me/permissions", "/api/libraries"] {
        let answer = browser.get_with(path, &with_cookie).await;
        assert_eq!(answer.status, StatusCode::UNAUTHORIZED, "{path}");
    }
    let answer = browser.get_with("/opds/v1.2/catalog", &with_cookie).await;
    assert_eq!(answer.status, StatusCode::UNAUTHORIZED);
    assert!(answer.headers.contains_key("www-authenticate"));
}

#[tokio::test]
async fn a_wrong_password_shows_the_form_again_and_counts_for_the_lockout() {
    let server = Server::with_web().await;
    let browser = Browser::new(&server);
    for _ in 0..5 {
        let answer = browser.sign_in("reader", "wrong").await;
        assert_eq!(answer.status, StatusCode::UNAUTHORIZED);
        assert!(is_page(&answer));
        assert!(answer.text().contains("Wrong username or password."));
        assert!(answer.text().contains(r#"name="password""#));
    }
    assert_eq!(browser.cookie(), None);

    // The sixth is checked, then the lockout starts.
    assert_eq!(
        browser.sign_in("reader", "wrong").await.status,
        StatusCode::UNAUTHORIZED
    );
    let locked = browser.sign_in("reader", PASSWORD).await;
    assert_eq!(locked.status, StatusCode::TOO_MANY_REQUESTS);
    assert!(locked.text().contains("Too many attempts."));
    assert!(locked.header("retry-after").parse::<u64>().unwrap() > 0);
    assert_eq!(browser.cookie(), None);
    assert_eq!(server.sessions().await.len(), 1, "no web session was opened");

    // The lockout is the API's too.
    server
        .login("reader", PASSWORD)
        .await
        .assert_refused(StatusCode::TOO_MANY_REQUESTS, ErrorCode::TooManyLoginAttempts);

    let kinds = server.attempt_kinds().await;
    assert_eq!(kinds.iter().filter(|(kind, ok)| kind == "Login" && !ok).count(), 6);
}

#[tokio::test]
async fn an_unknown_name_and_a_name_that_is_too_long_are_refused_alike() {
    let server = Server::with_web().await;
    let browser = Browser::new(&server);
    let unknown = browser.sign_in("nobody", PASSWORD).await;
    assert_eq!(unknown.status, StatusCode::UNAUTHORIZED);
    assert!(unknown.text().contains("Wrong username or password."));
    let before = server.attempt_kinds().await.len();
    let long = "a".repeat(51);
    let refused = browser.sign_in(&long, PASSWORD).await;
    assert_eq!(refused.status, StatusCode::UNAUTHORIZED);
    assert_eq!(
        server.attempt_kinds().await.len(),
        before,
        "a name over 50 characters is not stored"
    );
}

#[tokio::test]
async fn a_server_nobody_claimed_is_not_claimed_by_the_web_ui() {
    let server = Server::start().await;
    server.set_web(true);
    let browser = Browser::new(&server);
    let page = browser.get("/web/login").await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(page.text().contains("Set the server up with the desktop client first."));
    assert!(!page.text().contains("<form"));
    // `<form` is in the sign-out form of a signed-in page only.
    let attempt = browser.sign_in("owner", PASSWORD).await;
    assert_eq!(attempt.status, StatusCode::FORBIDDEN);
    assert!(
        attempt
            .text()
            .contains("Set the server up with the desktop client first.")
    );
    assert_eq!(browser.cookie(), None);
    let users: i64 = server
        .db
        .run(|c| users::table.count().get_result(c).map_err(DbError::from))
        .await
        .unwrap();
    assert_eq!(users, 0);
    assert!(server.attempt_kinds().await.is_empty());
}

#[tokio::test]
async fn a_request_that_changes_something_must_come_from_a_page_of_the_server() {
    let server = Server::with_web().await;
    let browser = Browser::new(&server);
    let fields = [("username", "reader"), ("password", PASSWORD)];

    for headers in [
        &[("origin", "http://evil.test")][..],
        &[("origin", "null")],
        &[("origin", "http://manax.test.evil.test")],
        &[("referer", "http://evil.test/web/login")],
        &[],
    ] {
        let answer = browser.post_with("/web/login", &fields, headers).await;
        assert_eq!(answer.status, StatusCode::FORBIDDEN, "{headers:?}");
        assert!(is_page(&answer), "{headers:?}");
    }
    assert!(server.sessions().await.len() == 1 && browser.cookie().is_none());

    // The referer does when there is no origin.
    let referer = format!("http://{WEB_HOST}/web/login");
    let answer = browser
        .post_with("/web/login", &fields, &[("referer", referer.as_str())])
        .await;
    assert_eq!(answer.status, StatusCode::SEE_OTHER);

    // A sign-out from elsewhere leaves the session.
    let answer = browser
        .post_with("/web/logout", &[], &[("origin", "http://evil.test")])
        .await;
    assert_eq!(answer.status, StatusCode::FORBIDDEN);
    assert_eq!(server.sessions().await.len(), 2);
    assert_eq!(browser.get("/web").await.status, StatusCode::OK);
}

#[tokio::test]
async fn behind_a_proxy_the_host_and_scheme_are_the_ones_it_forwards() {
    let server = Server::with_web().await;
    let browser = Browser::new(&server);
    // The peer of the tests is loopback: a proxy.
    let forwarded = [
        ("host", "inner:5246"),
        ("x-forwarded-host", "manax.example"),
        ("x-forwarded-proto", "https"),
        ("origin", "https://manax.example"),
    ];
    let answer = browser
        .post_with(
            "/web/login",
            &[("username", "reader"), ("password", PASSWORD)],
            &forwarded,
        )
        .await;
    assert_eq!(answer.status, StatusCode::SEE_OTHER);
    assert!(
        answer.header("set-cookie").contains("; Secure"),
        "{}",
        answer.header("set-cookie")
    );

    // Not from a proxy, they are anyone's words.
    let server = Server::start_with(Setup {
        peer: "8.8.8.8:4000".parse().unwrap(),
        ..Setup::default()
    })
    .await;
    server.sign_in("owner", PASSWORD).await;
    server.add_user("reader", PASSWORD, "Adult", &[]).await;
    server.set_web(true);
    let browser = Browser::new(&server);
    let answer = browser
        .post_with(
            "/web/login",
            &[("username", "reader"), ("password", PASSWORD)],
            &forwarded,
        )
        .await;
    assert_eq!(answer.status, StatusCode::FORBIDDEN);
    let answer = browser.sign_in("reader", PASSWORD).await;
    assert_eq!(answer.status, StatusCode::SEE_OTHER);
    assert!(!answer.header("set-cookie").contains("Secure"));
}

#[tokio::test]
async fn after_signing_in_the_user_goes_where_they_were_going_and_nowhere_else() {
    let server = Server::with_web().await;
    for (next, to) in [
        ("/web/series/3?page=2", "/web/series/3?page=2"),
        ("//evil.test", "/web"),
        ("https://evil.test/web/", "/web"),
        ("/api/users", "/web"),
        ("/web/login", "/web"),
        ("", "/web"),
    ] {
        let browser = Browser::new(&server);
        let answer = browser
            .post(
                "/web/login",
                &[("username", "reader"), ("password", PASSWORD), ("next", next)],
            )
            .await;
        assert_eq!(
            (answer.status, answer.header("location").as_str()),
            (StatusCode::SEE_OTHER, to),
            "{next}"
        );
    }
    // An unsigned page request keeps where it was going, encoded.
    let browser = Browser::new(&server);
    let answer = browser.get("/web/series?page=2&q=a%20b").await;
    assert_eq!(
        answer.status,
        StatusCode::NOT_FOUND,
        "no such page yet, and no sign-in asked for it"
    );
}

#[tokio::test]
async fn an_unsigned_htmx_request_is_sent_to_the_sign_in_page_by_the_browser() {
    let server = Server::with_web().await;
    let browser = Browser::new(&server);
    let answer = browser.get_with("/web", &[("hx-request", "true")]).await;
    assert_eq!(answer.status, StatusCode::OK);
    assert_eq!(answer.header("hx-redirect"), "/web/login?next=%2Fweb");
    assert!(!answer.headers.contains_key("location"));
    assert_eq!(answer.header("cache-control"), "no-store");
}

#[tokio::test]
async fn an_htmx_request_gets_the_content_alone_and_going_back_the_whole_page() {
    let server = Server::with_web().await;
    let browser = Browser::new(&server);
    browser.sign_in("reader", PASSWORD).await;

    let fragment = browser.get_with("/web", &[("hx-request", "true")]).await;
    let text = fragment.text();
    assert!(text.starts_with("<title>Home · Manax</title>"), "{text}");
    assert!(!text.contains("<html") && !text.contains("<body"));
    assert!(text.contains("reader"));

    let back = browser
        .get_with(
            "/web",
            &[("hx-request", "true"), ("hx-history-restore-request", "true")],
        )
        .await;
    assert!(is_page(&back));
    assert!(is_page(&browser.get("/web").await));
}

#[tokio::test]
async fn pages_are_not_cached_and_carry_the_security_headers() {
    let server = Server::with_web().await;
    let browser = Browser::new(&server);
    browser.sign_in("reader", PASSWORD).await;
    for answer in [
        browser.get("/web").await,
        Browser::new(&server).get("/web/login").await,
        browser.get("/web/nothing").await,
    ] {
        assert_eq!(answer.header("cache-control"), "no-store");
        assert!(answer.header("vary").contains("HX-Request"));
        assert!(answer.header("content-type").starts_with("text/html"));
        let policy = answer.header("content-security-policy");
        assert!(policy.contains("script-src 'self'"), "{policy}");
        assert!(policy.contains("frame-ancestors 'none'"));
        assert!(!policy.contains("unsafe"));
        assert_eq!(answer.header("x-content-type-options"), "nosniff");
        assert_eq!(answer.header("referrer-policy"), "same-origin");
    }
    let page = browser.get("/web").await.text();
    // No inline script, style or handler: the policy would refuse them.
    for inline in ["<script>", "<style", "style=\"", "onclick=", "hx-on"] {
        assert!(!page.contains(inline), "{inline}");
    }
    assert!(page.contains(r#"name="htmx-config""#));
    assert!(page.contains(r#""allowEval":false"#));
}

#[tokio::test]
async fn the_stylesheet_and_htmx_are_served_under_a_versioned_path_for_good() {
    let server = Server::with_web().await;
    let browser = Browser::new(&server);
    let page = browser.get("/web/login").await.text();
    let href = |attribute: &str| {
        let rest = page.split(attribute).nth(1).unwrap();
        rest.split('"').next().unwrap().to_owned()
    };
    let css = href(r#"<link rel="stylesheet" href=""#);
    let script = href(r#"<script src=""#);
    assert!(css.starts_with("/web/static/") && css.ends_with("/app.css"), "{css}");
    assert!(script.ends_with("/htmx-2.0.11.min.js"), "{script}");

    for (path, kind) in [(&css, "text/css"), (&script, "text/javascript")] {
        // No sign-in needed: the sign-in page loads them.
        let answer = browser.get(path).await;
        assert_eq!(answer.status, StatusCode::OK, "{path}");
        assert!(answer.header("content-type").starts_with(kind));
        assert_eq!(answer.header("cache-control"), "public, max-age=31536000, immutable");
        assert_eq!(answer.header("x-content-type-options"), "nosniff");
        assert!(!answer.body.is_empty());
    }
    let stale = css.replace("/web/static/", "/web/static/0");
    assert_eq!(browser.get(&stale).await.status, StatusCode::NOT_FOUND);
    assert_eq!(browser.get("/web/static/x/y.css").await.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn the_language_comes_from_accept_language_english_otherwise() {
    let server = Server::with_web().await;
    let french = Browser::new(&server).with("accept-language", "fr-CH, fr;q=0.9, en;q=0.8");
    let login = french.get("/web/login").await.text();
    assert!(login.contains(r#"<html lang="fr">"#), "{login}");
    assert!(
        login.contains("Nom d&#39;utilisateur") || login.contains("Nom d'utilisateur"),
        "{login}"
    );
    assert!(login.contains("Se connecter"));

    let answer = french.sign_in("reader", "wrong").await;
    assert!(
        answer
            .text()
            .contains("Nom d&#39;utilisateur ou mot de passe incorrect."),
        "{}",
        answer.text()
    );
    french.sign_in("reader", PASSWORD).await;
    let home = french.get("/web").await.text();
    assert!(home.contains("Accueil") && home.contains("Se déconnecter"), "{home}");
    let missing = french.get("/web/nothing").await.text();
    assert!(missing.contains("Page introuvable"), "{missing}");

    for header in ["de, ja;q=0.7", "", "*"] {
        let browser = Browser::new(&server).with("accept-language", Box::leak(header.to_owned().into_boxed_str()));
        assert!(
            browser.get("/web/login").await.text().contains(r#"<html lang="en">"#),
            "{header}"
        );
    }
    assert!(Browser::new(&server).get("/web/login").await.text().contains("Sign in"));
}

#[tokio::test]
async fn refusals_are_pages_in_the_layout() {
    let server = Server::with_web().await;
    let browser = Browser::new(&server);
    browser.sign_in("reader", PASSWORD).await;

    let missing = browser.get("/web/nothing/here").await;
    assert_eq!(missing.status, StatusCode::NOT_FOUND);
    assert!(is_page(&missing));
    assert!(missing.text().contains("Page not found"));
    assert!(missing.text().contains("Sign out"), "the layout knows the user");

    let wrong_method = browser.post("/web", &[]).await;
    assert_eq!(wrong_method.status, StatusCode::METHOD_NOT_ALLOWED);
    assert!(is_page(&wrong_method));

    let forbidden = browser
        .post_with("/web/logout", &[], &[("origin", "http://evil.test")])
        .await;
    assert_eq!(forbidden.status, StatusCode::FORBIDDEN);
    assert!(forbidden.text().contains("Forbidden"));

    // A request htmx makes gets the fragment of the page, which it swaps in.
    let fragment = browser.get_with("/web/nothing", &[("hx-request", "true")]).await;
    assert_eq!(fragment.status, StatusCode::NOT_FOUND);
    assert!(fragment.text().starts_with("<title>Page not found"));

    // Unreadable forms too.
    let bad = browser
        .request(
            Method::POST,
            "/web/login",
            &[("origin", "http://manax.test")],
            Some("password=x".into()),
        )
        .await;
    assert!(is_page(&bad), "{}", bad.text());
    assert!(bad.status.is_client_error());

    // Nothing of the JSON refusals leaks.
    for answer in [&missing, &wrong_method, &forbidden, &bad] {
        assert!(!answer.header("content-type").contains("json"));
    }
}

#[tokio::test]
async fn what_ends_a_users_sessions_ends_their_web_sessions() {
    let server = Server::with_web().await;
    let owner = server.sign_in("owner", PASSWORD).await;
    let reader = server.sign_in("reader", PASSWORD).await;
    let reader_id = reader.user.id;
    // Signing out on a device only ends that device's session.
    let browser = signed_in_with(&server, PASSWORD).await;
    server
        .call(Method::POST, "/api/auth/logout", Some(&reader.access_token), None)
        .await;
    assert_eq!(browser.get("/web").await.status, StatusCode::OK);

    server
        .call(
            Method::POST,
            "/api/auth/logout-everywhere",
            Some(&server.sign_in("reader", PASSWORD).await.access_token),
            None,
        )
        .await;
    assert_ended(&browser).await;

    let browser = signed_in_with(&server, PASSWORD).await;
    let token = server.sign_in("reader", PASSWORD).await.access_token;
    assert_eq!(
        server.change_password(&token, PASSWORD, "Another-horse-2").await.status,
        StatusCode::OK
    );
    assert_ended(&browser).await;

    let browser = signed_in_with(&server, "Another-horse-2").await;
    let reset = server
        .call(
            Method::POST,
            &format!("/api/users/{reader_id}/password-reset"),
            Some(&owner.access_token),
            None,
        )
        .await;
    assert_eq!(reset.status, StatusCode::OK);
    assert_ended(&browser).await;

    let new_password = reset.text();
    let browser = signed_in_with(&server, &new_password).await;
    let deleted = server
        .call(
            Method::DELETE,
            &format!("/api/users/{reader_id}"),
            Some(&owner.access_token),
            None,
        )
        .await;
    assert!(deleted.status.is_success(), "{}", deleted.text());
    assert_ended(&browser).await;
    assert_eq!(server.sessions().await.iter().filter(|(kind, _)| *kind == 1).count(), 0);
}

async fn signed_in_with<'a>(server: &'a Server, password: &str) -> Browser<'a> {
    let browser = Browser::new(server);
    assert_eq!(browser.sign_in("reader", password).await.status, StatusCode::SEE_OTHER);
    assert_eq!(browser.get("/web").await.status, StatusCode::OK);
    browser
}

#[tokio::test]
async fn a_web_session_expires_idle_slides_when_used_and_dies_at_its_lifetime() {
    let server = Server::with_web().await;
    let browser = Browser::new(&server);
    browser.sign_in("reader", PASSWORD).await;
    let expiry_of = || async {
        server
            .sessions()
            .await
            .into_iter()
            .find(|(kind, _)| *kind == 1)
            .unwrap()
            .1
    };
    let first = expiry_of().await;
    assert!(first > Utc::now() + Duration::days(29));

    // Used within the minute: nothing is written.
    browser.get("/web").await;
    assert_eq!(expiry_of().await, first);

    // Used later: slid.
    let earlier = Utc::now() + Duration::days(10);
    set_expiry(&server, earlier).await;
    browser.get("/web").await;
    assert!(expiry_of().await > Utc::now() + Duration::days(29));

    // Idle past its expiry: gone, and the row with it.
    set_expiry(&server, Utc::now() - Duration::seconds(1)).await;
    assert_eq!(browser.get("/web").await.status, StatusCode::SEE_OTHER);
    assert!(server.sessions().await.iter().all(|(kind, _)| *kind == 0));

    // Past its lifetime, however recently used.
    browser.sign_in("reader", PASSWORD).await;
    server
        .db
        .run(|c| {
            diesel::update(sessions::table.filter(sessions::kind.eq(1)))
                .set(sessions::created.eq(Utc::now() - Duration::days(366)))
                .execute(c)
                .map_err(DbError::from)
        })
        .await
        .unwrap();
    assert_eq!(browser.get("/web").await.status, StatusCode::SEE_OTHER);
    assert!(server.sessions().await.iter().all(|(kind, _)| *kind == 0));
}

async fn set_expiry(server: &Server, expiry: DateTime<Utc>) {
    server
        .db
        .run(move |c| {
            diesel::update(sessions::table.filter(sessions::kind.eq(1)))
                .set(sessions::expiry.eq(expiry))
                .execute(c)
                .map_err(DbError::from)
        })
        .await
        .unwrap();
}

#[tokio::test]
async fn the_sweep_drops_expired_web_sessions() {
    let server = Server::with_web().await;
    let browser = Browser::new(&server);
    browser.sign_in("reader", PASSWORD).await;
    set_expiry(&server, Utc::now() - Duration::seconds(1)).await;
    let tokens = server.state.tokens.clone();
    server
        .db
        .run(move |c| tokens.sweep(c).map_err(DbError::from))
        .await
        .unwrap();
    assert!(server.sessions().await.iter().all(|(kind, _)| *kind == 0));
}

async fn assert_ended(browser: &Browser<'_>) {
    let answer = browser.get("/web").await;
    assert_eq!(answer.status, StatusCode::SEE_OTHER, "still signed in");
}
