//! The web UI at `/web`: gate, sign-in with a cookie session, sign-out, CSRF, headers, translations, HTML refusals.

use axum::http::Method;
use axum::http::StatusCode;
use chrono::{DateTime, Duration, Utc};
use diesel::prelude::*;
use manax_library::ErrorCode;
use manax_library::dto::feature::{Feature, FeatureType};
use manax_library::dto::permission::Permission;
use manax_server::db::DbError;
use manax_server::schema::users;
use manax_server::schema::{
    history, ranks, reads, series, sessions, user_categories, user_category_series, user_ranks, volumes,
};
use serde_json::Value;
use serde_json::json;

use crate::common::{Browser, PASSWORD, Server, Setup, WEB_HOST, png};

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
    // The layout has the language switch, a form too.
    assert!(!page.text().contains(r#"action="/web/login""#) && !page.text().contains(r#"name="password""#));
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
    assert_eq!(answer.status, StatusCode::SEE_OTHER);
    assert_eq!(
        answer.header("location"),
        "/web/login?next=%2Fweb%2Fseries%3Fpage%3D2%26q%3Da%2520b"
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
    assert!(
        text.contains(r#"data-at="home""#),
        "the script marks the navigation with it"
    );
    assert!(!text.contains("<html") && !text.contains("<body"));
    assert!(text.contains(r#"id="home-latest""#), "{text}");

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
    // One variable holds the bottom inset, which one browser gets wrong: what reads it elsewhere would miss the fix.
    let style = browser.get(&css).await.text();
    assert_eq!(style.matches("env(safe-area-inset-bottom)").count(), 1);
    // The stylesheet names the fonts beside itself; the icon and the theme's script are files too.
    let base = css.trim_end_matches("app.css");
    for (name, kind) in [
        ("inter.woff2", "font/woff2"),
        ("space-grotesk.woff2", "font/woff2"),
        ("icon.svg", "image/svg+xml"),
        ("ui.js", "text/javascript"),
        ("pager.js", "text/javascript"),
        ("clock.js", "text/javascript"),
        ("lists.js", "text/javascript"),
        ("filters.js", "text/javascript"),
    ] {
        let answer = browser.get(&format!("{base}{name}")).await;
        assert_eq!(answer.status, StatusCode::OK, "{name}");
        assert!(answer.header("content-type").starts_with(kind), "{name}");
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

    for header in ["nl, ja;q=0.7", "", "*"] {
        let browser = Browser::new(&server).with("accept-language", Box::leak(header.to_owned().into_boxed_str()));
        assert!(
            browser.get("/web/login").await.text().contains(r#"<html lang="en">"#),
            "{header}"
        );
    }
    assert!(Browser::new(&server).get("/web/login").await.text().contains("Sign in"));
}

#[tokio::test]
async fn a_language_chosen_is_remembered_and_shows_the_page_again() {
    let server = Server::with_web().await;
    let browser = Browser::new(&server);
    let login = browser.get("/web/login").await.text();
    assert!(
        login.contains("English</button>") && login.contains("Français</button>"),
        "{login}"
    );

    let origin = format!("http://{WEB_HOST}");
    let choose = async |lang: &str, referer: &str| {
        let headers = [("origin", origin.as_str()), ("referer", referer)];
        browser.post_with("/web/language", &[("lang", lang)], &headers).await
    };
    let chosen = choose("fr", &format!("{origin}/web/login?next=%2Fweb%2Fseries")).await;
    assert_eq!(chosen.status, StatusCode::SEE_OTHER);
    assert_eq!(chosen.header("location"), "/web/login?next=%2Fweb%2Fseries");
    let cookie = chosen.header("set-cookie");
    assert!(cookie.starts_with("manax_web_language=fr; "), "{cookie}");

    let french = [("accept-language", "en"), ("cookie", "manax_web_language=fr")];
    let login = browser.get_with("/web/login", &french).await.text();
    assert!(login.contains(r#"<html lang="fr">"#), "{login}");

    // Only ever a page of the web UI.
    for referer in ["http://evil.test/", "http://evil.test//evil.test", "nothing"] {
        assert_eq!(choose("en", referer).await.header("location"), "/web", "{referer}");
    }
    let unknown = choose("xx", &origin).await;
    assert_eq!(unknown.status, StatusCode::BAD_REQUEST);
    assert!(is_page(&unknown) && !unknown.headers.contains_key("set-cookie"));
    let elsewhere = [("origin", "http://evil.test")];
    let refused = browser.post_with("/web/language", &[("lang", "fr")], &elsewhere).await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN);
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
    assert!(
        fragment.text().contains(r#"data-at="""#),
        "under no entry of the navigation"
    );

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

const READER_PERMISSIONS: [Permission; 7] = [
    Permission::ReadSeries,
    Permission::ReadChapters,
    Permission::ReadChapterRead,
    Permission::ReadLibraries,
    Permission::ReadTags,
    Permission::ReadPersons,
    Permission::ReadVolumes,
];

/// A signed-in browser of a user who reads everything the pages show.
async fn reader<'a>(server: &'a Server, name: &str, rating: &str) -> (Browser<'a>, i64) {
    let id = server.add_user(name, PASSWORD, rating, &READER_PERMISSIONS).await;
    let browser = Browser::new(server);
    assert_eq!(browser.sign_in(name, PASSWORD).await.status, StatusCode::SEE_OTHER);
    (browser, id)
}

fn set_feature(server: &Server, key: FeatureType, value: bool) {
    server.state.features.set(&[Feature { key, value }]).unwrap();
}

/// The sections of the home page, as its placeholders ask for them.
async fn sections(browser: &Browser<'_>) -> String {
    let mut text = String::new();
    for section in ["home-featured", "home-latest", "home-reading"] {
        let part = browser
            .get_with("/web", &[("hx-request", "true"), ("hx-target", section)])
            .await;
        assert_eq!(part.status, StatusCode::OK);
        text.push_str(&part.text());
    }
    text
}

fn titles(page: &str) -> Vec<String> {
    page.split("<span class=\"card-title\">")
        .skip(1)
        .map(|part| part.split("</span>").next().unwrap().to_owned())
        .collect()
}

async fn touch(server: &Server, serie: i64, days_ago: i64) {
    server
        .insert_returning_id(move |c| {
            diesel::update(series::table.find(serie))
                .set(series::last_modification.eq(Utc::now() - Duration::days(days_ago)))
                .execute(c)?;
            Ok(0)
        })
        .await;
}

async fn add_read(server: &Server, user: i64, chapter: i64, page: i64) {
    server
        .insert_returning_id(move |c| {
            diesel::insert_into(reads::table)
                .values((
                    reads::chapter_id.eq(chapter),
                    reads::user_id.eq(user),
                    reads::page.eq(page),
                    reads::date.eq(Utc::now()),
                ))
                .execute(c)?;
            Ok(0)
        })
        .await;
}

#[tokio::test]
async fn the_series_list_is_sorted_searched_and_filtered() {
    let server = Server::with_web().await;
    let (browser, _) = reader(&server, "ada", "Adult").await;
    let beta = server.add_serie("beta", None).await;
    let alpha = server.add_serie("Alpha", None).await;
    let gamma = server.add_serie("Gamma", None).await;
    touch(&server, beta, 1).await;
    touch(&server, alpha, 3).await;
    touch(&server, gamma, 2).await;
    server.add_chapter(gamma, 1, &[("1.png", png(10, 10))]).await;
    server
        .add_chapter(gamma, 2, &[("1.png", png(10, 10)), ("2.png", png(10, 10))])
        .await;
    server.add_chapter(beta, 1, &[("1.png", png(10, 10))]).await;
    let shelf = server.add_shelf("shelf", &[beta]).await;
    let tag = server.add_tag("fun", &[alpha, gamma]).await;

    let page = browser.get("/web/series").await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(is_page(&page));
    assert_eq!(
        titles(&page.text()),
        ["Alpha", "beta", "Gamma"],
        "by name, case ignored"
    );
    let tab = format!(r#"<a href="/web/series?library={shelf}""#);
    assert!(page.text().contains(&format!("{tab}>shelf</a>")));
    assert!(
        page.text()
            .contains(r#"<a href="/web/series" aria-current="page">All series</a>"#)
    );

    let updated = browser.get("/web/series?sort=updated").await;
    assert_eq!(titles(&updated.text()), ["beta", "Gamma", "Alpha"], "latest first");
    let oldest = browser.get("/web/series?sort=updated&order=asc").await;
    assert_eq!(titles(&oldest.text()), ["Alpha", "Gamma", "beta"]);
    let sorts = oldest.text();
    assert!(!sorts.contains("<select"), "{sorts}");
    assert!(sorts.contains(r#"name="sort" value="updated" checked>"#), "{sorts}");
    assert!(sorts.contains(r#"name="order" value="asc" checked>"#));
    assert!(sorts.contains("<span data-shown>Ascending</span>"));
    let chapters = browser.get("/web/series?sort=chapters").await;
    assert_eq!(titles(&chapters.text()), ["Gamma", "beta", "Alpha"]);
    assert!(chapters.text().contains("2 chapters"));
    assert!(chapters.text().contains("1 chapter<"));

    let found = browser.get("/web/series?q=gam").await;
    assert_eq!(titles(&found.text()), ["Gamma"]);
    let none = browser.get("/web/series?q=zzz").await;
    assert!(titles(&none.text()).is_empty());
    assert!(none.text().contains("No series found."));
    let library = browser.get(&format!("/web/series?library={shelf}")).await;
    assert_eq!(titles(&library.text()), ["beta"]);
    assert!(
        library
            .text()
            .contains(&format!(r#"{tab} aria-current="page">shelf</a>"#))
    );
    assert!(
        library.text().contains(&format!(r#"name="library" value="{shelf}""#)),
        "searching stays in the library"
    );
    let tagged = browser.get(&format!("/web/series?tag={tag}")).await;
    assert_eq!(titles(&tagged.text()), ["Alpha", "Gamma"]);
    assert!(tagged.text().contains("2 series"));
    assert!(
        tagged
            .text()
            .contains(r#"<a class="chip" href="/web/series?sort=name&#38;order=asc" aria-label="Remove fun">fun"#),
        "a filter leads to the list without it"
    );
    let gone = browser
        .get(&format!("/web/series?tag={tag}&tag=9999&person=9999"))
        .await;
    assert_eq!(
        titles(&gone.text()),
        ["Alpha", "Gamma"],
        "a tag or person that is gone does not filter"
    );
    assert!(
        !gone.text().contains("9999"),
        "nor is it kept in the links and the form"
    );
    let escaped = browser.get("/web/series?q=%25").await;
    assert!(titles(&escaped.text()).is_empty(), "a wildcard is matched literally");
}

#[tokio::test]
async fn the_series_list_ignores_the_filters_on_what_the_user_may_not_read() {
    let server = Server::with_web().await;
    let one = server.add_serie("One", None).await;
    server.add_serie("Two", None).await;
    let shelf = server.add_shelf("shelf", &[one]).await;
    let tag = server.add_tag("fun", &[one]).await;
    let (_, person) = server.add_credit("Lovelace", "", "author", &[one]).await;
    let (ada, _) = reader(&server, "ada", "Adult").await;
    server
        .add_user("narrow", PASSWORD, "Adult", &[Permission::ReadSeries])
        .await;
    let narrow = Browser::new(&server);
    narrow.sign_in("narrow", PASSWORD).await;
    for filter in [
        format!("library={shelf}"),
        format!("tag={tag}"),
        format!("person={person}"),
    ] {
        let path = format!("/web/series?{filter}");
        assert_eq!(titles(&ada.get(&path).await.text()), ["One"], "{filter}");
        assert_eq!(titles(&narrow.get(&path).await.text()), ["One", "Two"], "{filter}");
    }
}

#[tokio::test]
async fn a_list_is_paged_and_each_page_comes_whole_or_as_a_fragment() {
    let server = Server::with_web().await;
    let (browser, _) = reader(&server, "ada", "Adult").await;
    for number in 0..30 {
        server.add_serie(&format!("serie {number:02}"), None).await;
    }

    let first = browser.get("/web/series").await;
    assert_eq!(titles(&first.text()).len(), 24);
    assert!(first.text().contains(r#"id="more-1""#));
    assert!(first.text().contains("/web/series?sort=name&#38;order=asc&#38;page=2"));

    // The end of the list coming into view asks for the cards alone.
    let more = browser
        .get_with(
            "/web/series?sort=name&order=asc&page=2",
            &[("hx-request", "true"), ("hx-target", "more-1")],
        )
        .await;
    let text = more.text();
    assert!(!text.contains("<html") && !text.contains("<title>"), "{text}");
    assert_eq!(titles(&text).len(), 6);
    assert!(!text.contains("more-"), "the last page links to none");
    assert_eq!(more.header("vary"), "HX-Request, Accept-Language");

    // `live.js` gets back as many cards as are on screen, and the link to those after them.
    for (shown, given) in [("0", 24), ("24", 24), ("30", 30)] {
        let live = browser
            .get_with(
                "/web/series",
                &[("hx-request", "true"), ("hx-target", "content"), ("x-live", shown)],
            )
            .await
            .text();
        assert_eq!(titles(&live).len(), given, "{shown}");
        assert_eq!(live.contains(r#"id="more-1""#), given == 24, "{shown}");
        assert!(!live.contains("more-2"), "{shown}");
    }

    // The form swaps the results alone, a link the content with its title, a restore the whole page.
    let swap = [("hx-request", "true"), ("hx-target", "results")];
    let untagged = browser.get_with("/web/series?q=serie+0", &swap).await.text();
    assert!(
        !untagged.contains("tag-count"),
        "without tags the form has no button to tell"
    );
    server.add_tag("fun", &[]).await;
    let results = browser.get_with("/web/series?q=serie+0", &swap).await;
    assert!(!results.text().contains("<h1") && titles(&results.text()).len() == 10);
    assert!(
        results.text().contains(r#"id="tag-count" hx-swap-oob="true""#),
        "the button of the form is told how many tags are chosen"
    );
    assert!(!first.text().contains("hx-swap-oob") && !text.contains("hx-swap-oob"));
    let content = browser
        .get_with("/web/series", &[("hx-request", "true"), ("hx-target", "content")])
        .await;
    assert!(content.text().starts_with("<title>Series · Manax</title>"));
    assert!(content.text().contains(">Series</h1>") && !content.text().contains("<html"));
    let restored = browser
        .get_with(
            "/web/series",
            &[
                ("hx-request", "true"),
                ("hx-history-restore-request", "true"),
                ("hx-target", "content"),
            ],
        )
        .await;
    assert!(restored.text().contains("<html"));

    // Odd values fall back to the defaults.
    let odd = browser
        .get("/web/series?page=0&sort=nope&order=sideways&library=x&tag=y")
        .await;
    assert_eq!(odd.status, StatusCode::OK);
    assert_eq!(titles(&odd.text()).len(), 24);
    let past = browser.get("/web/series?page=9").await;
    assert_eq!(past.status, StatusCode::OK);
    assert!(titles(&past.text()).is_empty());
}

#[tokio::test]
async fn a_serie_hidden_by_age_rating_is_not_listed_and_has_no_page() {
    let server = Server::with_web().await;
    let open = server.add_serie("Open", Some("Everyone")).await;
    let adult = server.add_serie("Adult only", Some("Adult")).await;
    for serie in [open, adult] {
        server.add_chapter(serie, 1, &[("1.png", png(10, 10))]).await;
    }
    let (kid, _) = reader(&server, "kid", "Everyone").await;
    let (grown, _) = reader(&server, "grown", "Adult").await;

    assert_eq!(titles(&kid.get("/web/series").await.text()), ["Open"]);
    assert_eq!(titles(&sections(&kid).await), ["Open"]);
    assert_eq!(titles(&grown.get("/web/series").await.text()), ["Adult only", "Open"]);
    assert_eq!(kid.get(&format!("/web/series/{open}")).await.status, StatusCode::OK);
    for path in [
        format!("/web/series/{adult}"),
        format!("/web/series/{adult}/poster"),
        format!("/web/series/{adult}/banner"),
        "/web/series/9999".to_owned(),
    ] {
        let hidden = kid.get(&path).await;
        assert_eq!(hidden.status, StatusCode::NOT_FOUND, "{path}");
        // A picture is refused without a page.
        let picture = path.ends_with("er");
        assert_eq!(is_page(&hidden), !picture, "{path}");
        assert_eq!(hidden.body.is_empty(), picture, "{path}");
    }
    assert_eq!(grown.get(&format!("/web/series/{adult}")).await.status, StatusCode::OK);
    // The search cannot find it either.
    assert!(titles(&kid.get("/web/series?q=Adult").await.text()).is_empty());
}

#[tokio::test]
async fn the_serie_page_shows_its_parts_by_feature_and_permission() {
    let server = Server::with_web().await;
    let (browser, user) = reader(&server, "ada", "Adult").await;
    let serie = server.add_serie("Moon <b>Walk</b>", None).await;
    let other = server.add_serie("Sun", None).await;
    server
        .insert_returning_id(move |c| {
            diesel::update(series::table.find(serie))
                .set(series::description.eq("Line one\nLine two"))
                .execute(c)?;
            Ok(0)
        })
        .await;
    let shelf = server.add_shelf("Main shelf", &[serie]).await;
    let tag = server.add_tag("space", &[serie]).await;
    let (_, person) = server.add_credit("Lovelace", "Countess", "author", &[serie]).await;
    let first = server
        .add_chapter(serie, 1, &[("1.png", png(10, 10)), ("2.png", png(10, 10))])
        .await;
    let second = server
        .add_chapter(
            serie,
            2,
            &[("1.png", png(10, 10)), ("2.png", png(10, 10)), ("3.png", png(10, 10))],
        )
        .await;
    server.add_chapter(serie, 3, &[("1.png", png(10, 10))]).await;
    add_read(&server, user, first, 1).await;
    add_read(&server, user, second, 0).await;
    server
        .insert_returning_id(move |c| {
            diesel::insert_into(volumes::table)
                .values((
                    volumes::serie_id.eq(serie),
                    volumes::start_index.eq(1),
                    volumes::end_index.eq(2),
                    volumes::title.eq("Book one"),
                ))
                .returning(volumes::id)
                .get_result(c)
        })
        .await;

    let path = format!("/web/series/{serie}");
    let page = browser.get(&path).await;
    assert_eq!(page.status, StatusCode::OK);
    let text = page.text();
    assert!(is_page(&page));
    assert!(text.contains("<h1>Moon &#60;b&#62;Walk&#60;/b&#62;</h1>"), "{text}");
    assert!(text.contains("Line one\nLine two"));
    assert!(text.contains(&format!(r#"src="/web/series/{serie}/poster""#)));
    assert!(text.contains(&format!(r#"src="/web/series/{serie}/banner""#)));
    assert!(text.contains(&format!(r#"href="/web/series?library={shelf}">Main shelf"#)));
    assert!(text.contains(&format!(r#"href="/web/series?tag={tag}""#)) && text.contains("</svg>space</a>"));
    assert!(text.contains(&format!(r#"href="/web/persons/{person}">Countess"#)));
    assert!(text.contains("author"));
    assert!(text.contains("Book one"));
    assert!(text.contains("Chapters 1–2") && text.contains("1 of 2 read"));
    assert!(text.contains("No volume"), "chapter 3");
    assert!(text.contains("3 chapters · 1 volume"));
    assert!(text.contains(&format!(r#"class="button primary" href="/web/chapters/{second}""#)));
    assert!(text.contains("Continue · Ch. 2"));
    assert!(text.contains("Read</span>"), "chapter 1 reached its last page");
    assert!(text.contains("p. 1 / 3"), "chapter 2 is started");
    assert!(text.contains("Unread</span>"), "chapter 3");
    assert!(!text.contains("Related series"), "RelatedSeries is off");
    let people = browser.get(&format!("{path}?tab=people")).await.text();
    assert!(people.contains(&format!(r#"href="{path}?tab=people" aria-current="page">People"#)));
    assert!(people.contains("<span>author</span>") && !people.contains("Book one"));
    let unknown = browser.get(&format!("{path}?tab=related")).await.text();
    assert!(
        unknown.contains(&format!(r#"href="{path}?tab=chapters" aria-current="page">Chapters"#)),
        "nothing related: the first tab"
    );
    let fragment = browser
        .get_with(&path, &[("hx-request", "true"), ("hx-target", "content")])
        .await;
    assert!(
        fragment
            .text()
            .starts_with("<title>Moon &lt;b&gt;Walk&lt;/b&gt; · Manax</title>")
    );

    // Features off hide their parts.
    set_feature(&server, FeatureType::Persons, false);
    set_feature(&server, FeatureType::Volumes, false);
    set_feature(&server, FeatureType::Banners, false);
    let off = browser.get(&path).await.text();
    assert!(!off.contains("Countess") && !off.contains("Book one") && !off.contains("/banner"));
    assert!(off.contains("Ch. 1") && off.contains("space"));
    assert!(!off.contains("No volume"), "no headings without volumes");
    set_feature(&server, FeatureType::Persons, true);
    set_feature(&server, FeatureType::Volumes, true);
    set_feature(&server, FeatureType::Banners, true);

    // Related and similar series, when their feature is on.
    set_feature(&server, FeatureType::RelatedSeries, true);
    server
        .insert_returning_id(move |c| {
            use manax_server::schema::serie_relations;
            diesel::insert_into(serie_relations::table)
                .values((
                    serie_relations::serie_id.eq(serie),
                    serie_relations::related_serie_id.eq(other),
                    serie_relations::relation_type.eq(1),
                ))
                .execute(c)?;
            Ok(0)
        })
        .await;
    let related = browser.get(&format!("{path}?tab=related")).await.text();
    assert!(related.contains("Related series") && related.contains(&format!(r#"href="/web/series/{other}""#)));
    assert_eq!(titles(&related), ["Sun"]);
    assert!(related.contains("Sequel"));

    // Without the permission of a part, the part is left out and the page stays.
    let partial = server
        .add_user("partial", PASSWORD, "Adult", &[Permission::ReadSeries])
        .await;
    assert!(partial > 0);
    let bare = Browser::new(&server);
    bare.sign_in("partial", PASSWORD).await;
    let text = bare.get(&path).await.text();
    assert!(text.contains("<h1>Moon"));
    for left_out in ["Main shelf", "space", "Countess", "Book one", "?tab=chapters", "Unread"] {
        assert!(!text.contains(left_out), "{left_out}");
    }
    // Chapters without the read marks show no state.
    let marks = server
        .add_user(
            "nomarks",
            PASSWORD,
            "Adult",
            &[Permission::ReadSeries, Permission::ReadChapters],
        )
        .await;
    assert!(marks > 0);
    let browser = Browser::new(&server);
    browser.sign_in("nomarks", PASSWORD).await;
    let text = browser.get(&path).await.text();
    assert!(text.contains("Ch. 2") && !text.contains("Unread"));
    assert!(!text.contains("Continue"), "where the user is is not told");
}

#[tokio::test]
async fn posters_and_banners_are_the_apis_with_the_cookie() {
    let server = Server::with_web().await;
    let (browser, _) = reader(&server, "ada", "Adult").await;
    let serie = server.add_serie("With poster", None).await;
    let folder = server.save_point.join(serie.to_string());
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(folder.join("poster"), png(20, 30)).unwrap();

    let poster = browser.get(&format!("/web/series/{serie}/poster")).await;
    assert_eq!(poster.status, StatusCode::OK);
    assert_eq!(poster.header("content-type"), "image/png");
    assert_eq!(poster.header("cache-control"), "private, no-cache");
    assert!(poster.header("content-security-policy").contains("default-src 'none'"));
    let etag = poster.header("etag");
    let again = browser
        .get_with(
            &format!("/web/series/{serie}/poster"),
            &[("if-none-match", etag.as_str())],
        )
        .await;
    assert_eq!(again.status, StatusCode::NOT_MODIFIED);
    // No banner stored: an <img> asked, so the refusal has no page, nor the API's JSON.
    let missing = browser.get(&format!("/web/series/{serie}/banner")).await;
    assert_eq!(missing.status, StatusCode::NOT_FOUND);
    assert!(missing.body.is_empty(), "{}", missing.text());
    assert!(!missing.headers.contains_key("content-type"));
    assert_eq!(missing.header("x-content-type-options"), "nosniff");
    set_feature(&server, FeatureType::Banners, false);
    assert_eq!(
        browser.get(&format!("/web/series/{serie}/banner")).await.status,
        StatusCode::FORBIDDEN
    );

    let unsigned = Browser::new(&server).get(&format!("/web/series/{serie}/poster")).await;
    assert_eq!(unsigned.status, StatusCode::SEE_OTHER);
    let blind = server.add_user("blind", PASSWORD, "Adult", &[]).await;
    assert!(blind > 0);
    let blind = Browser::new(&server);
    blind.sign_in("blind", PASSWORD).await;
    assert_eq!(
        blind.get(&format!("/web/series/{serie}/poster")).await.status,
        StatusCode::FORBIDDEN
    );
    assert_eq!(blind.get("/web/series").await.status, StatusCode::FORBIDDEN);
    assert_eq!(
        blind.get(&format!("/web/series/{serie}")).await.status,
        StatusCode::FORBIDDEN
    );
}

#[tokio::test]
async fn the_row_of_new_chapters_loads_the_series_a_page_at_a_time() {
    let server = Server::with_web().await;
    server
        .add_user(
            "rows",
            PASSWORD,
            "Adult",
            &[Permission::ReadSeries, Permission::ReadChapters],
        )
        .await;
    server
        .add_user("bare", PASSWORD, "Adult", &[Permission::ReadSeries])
        .await;
    server.add_serie("Empty", None).await;
    for number in 0..25 {
        let serie = server.add_serie(&format!("Serie {number:02}"), None).await;
        server.add_chapter(serie, 1, &[("1.png", png(10, 10))]).await;
    }
    let browser = Browser::new(&server);
    browser.sign_in("rows", PASSWORD).await;
    let part = |target: &'static str, path: &'static str| {
        let browser = &browser;
        async move {
            browser
                .get_with(path, &[("hx-request", "true"), ("hx-target", target)])
                .await
                .text()
        }
    };

    let first = part("home-latest", "/web").await;
    assert_eq!(titles(&first).len(), 24);
    assert_eq!(titles(&first)[0], "Serie 24");
    assert!(first.contains(r#"hx-get="/web?page=2""#), "{first}");
    // The serie without a chapter is not in the row.
    let second = part("latest-2", "/web?page=2").await;
    assert_eq!(titles(&second), ["Serie 00"]);
    assert!(!second.contains("hx-get"), "{second}");
    // A refresh keeps the cards of both.
    let live = browser
        .get_with(
            "/web",
            &[("hx-request", "true"), ("hx-target", "content"), ("x-live", "25")],
        )
        .await
        .text();
    let row = live.split(r#"class="card-row""#).nth(1).unwrap();
    let row = row.split("</section>").next().unwrap();
    assert_eq!(titles(row).len(), 25, "{row}");

    let bare = Browser::new(&server);
    bare.sign_in("bare", PASSWORD).await;
    let none = bare
        .get_with("/web", &[("hx-request", "true"), ("hx-target", "home-latest")])
        .await
        .text();
    assert!(!none.contains("New chapters"), "{none}");
}

#[tokio::test]
async fn the_home_page_continues_reading_and_lists_the_latest_series() {
    let server = Server::with_web().await;
    let (browser, user) = reader(&server, "ada", "Adult").await;
    let old = server.add_serie("Old", None).await;
    let new = server.add_serie("New", None).await;
    let started = server.add_serie("Started", None).await;
    // By their last chapter, whatever else changed in them since.
    server.add_chapter(old, 1, &[("1.png", png(10, 10))]).await;
    server.add_chapter(new, 1, &[("1.png", png(10, 10))]).await;
    touch(&server, old, 0).await;
    let chapter = server
        .add_chapter(
            started,
            7,
            &[("1.png", png(10, 10)), ("2.png", png(10, 10)), ("3.png", png(10, 10))],
        )
        .await;
    add_read(&server, user, chapter, 1).await;

    let shell = browser.get("/web").await;
    assert_eq!(shell.status, StatusCode::OK);
    let shell = shell.text();
    for section in ["home-featured", "home-reading", "home-latest"] {
        assert!(shell.contains(&format!(r#"id="{section}""#)), "{shell}");
    }
    assert!(titles(&shell).is_empty(), "{shell}");
    assert!(shell.contains(r#"<template data-placeholder="/web/tags" data-at="tags">"#));
    // What `live.js` asks for comes whole.
    let live = browser
        .get_with(
            "/web",
            &[("hx-request", "true"), ("hx-target", "content"), ("x-live", "1")],
        )
        .await
        .text();
    assert!(!live.contains("skeleton"), "{live}");
    let (row, reading) = live
        .split("New chapters")
        .nth(1)
        .unwrap()
        .split_once("Continue reading")
        .unwrap();
    assert_eq!(titles(row), ["Started", "New", "Old"]);
    assert_eq!(titles(reading), ["Started"]);

    let text = sections(&browser).await;
    assert!(text.contains("Continue reading"), "{text}");
    let (before, reading) = text.split_once("Continue reading").unwrap();
    assert_eq!(titles(reading), ["Started"]);
    assert!(reading.contains("Ch. 7 · p. 2 / 3"), "{reading}");
    assert!(reading.contains(&format!(r#"class="reading-card" href="/web/chapters/{chapter}""#)));
    let featured = before.split("Newly added").nth(1).unwrap();
    let place = |serie: i64| featured.find(&format!(r#"<h3><a href="/web/series/{serie}""#)).unwrap();
    assert!(
        place(started) < place(new) && place(new) < place(old),
        "last added first"
    );
    let latest = before.split("New chapters").nth(1).unwrap();
    assert_eq!(titles(latest), ["Started", "New", "Old"]);
    let fragment = browser
        .get_with("/web", &[("hx-request", "true"), ("hx-target", "content")])
        .await;
    assert!(fragment.text().starts_with("<title>Home · Manax</title>"));

    // A user who cannot read series sees a line saying so, whatever else they hold.
    let blind = server
        .add_user("blind", PASSWORD, "Adult", &[Permission::ReadChapters])
        .await;
    assert!(blind > 0);
    let blind = Browser::new(&server);
    blind.sign_in("blind", PASSWORD).await;
    let empty = blind.get("/web").await;
    assert_eq!(empty.status, StatusCode::OK);
    assert!(empty.text().contains("You may not see any series."));
    assert!(titles(&empty.text()).is_empty());
    // No read marks: nothing to continue.
    let unmarked = server
        .add_user("unmarked", PASSWORD, "Adult", &[Permission::ReadSeries])
        .await;
    assert!(unmarked > 0);
    let unmarked = Browser::new(&server);
    unmarked.sign_in("unmarked", PASSWORD).await;
    assert!(!sections(&unmarked).await.contains("Continue reading"));
}

/// The covers tell how far the user is in a serie they started, as the client's.
#[tokio::test]
async fn the_covers_show_what_is_left_to_read() {
    let server = Server::with_web().await;
    let (browser, user) = reader(&server, "ada", "Adult").await;
    let going = server.add_serie("Going", None).await;
    let done = server.add_serie("Done", None).await;
    let untouched = server.add_serie("Untouched", None).await;
    let first = server.add_pages(going, 1, 1).await;
    server.add_pages(going, 2, 1).await;
    server.add_pages(going, 3, 1).await;
    let only = server.add_pages(done, 1, 1).await;
    server.add_pages(untouched, 1, 1).await;
    add_read(&server, user, first, 0).await;
    add_read(&server, user, only, 0).await;

    let page = browser.get("/web/series").await.text();
    let card = |serie: i64| {
        let start = format!(r#"<a class="poster-card preview" href="/web/series/{serie}" data-serie="{serie}">"#);
        page.split(&start).nth(1).unwrap().split("</a>").next().unwrap()
    };
    assert!(card(going).contains("</span>2</span>") && card(going).contains(r#"<progress max="3" value="1""#));
    assert!(card(done).contains("All read") && !card(done).contains("<progress"));
    for mark in ["badge", "All read", "<progress"] {
        assert!(!card(untouched).contains(mark), "{mark}");
    }

    // Without the read marks, none of it.
    let (blind, _) = own(&server, "blind", "Adult", &[Permission::ReadSeries]).await;
    let page = blind.get("/web/series").await.text();
    assert!(!page.contains("badge") && !page.contains("All read") && !page.contains("<progress"));
}

#[tokio::test]
async fn the_pages_are_in_french_for_a_french_browser() {
    let server = Server::with_web().await;
    let (browser, _) = reader(&server, "ada", "Adult").await;
    let browser = Browser {
        headers: vec![("accept-language", "fr")],
        ..browser
    };
    server.add_serie("Lune", None).await;
    let list = browser.get("/web/series").await.text();
    assert!(list.contains("Rechercher") && list.contains("Trier par"), "{list}");
    assert!(list.contains("0 chapitre<"), "{list}");
    assert!(sections(&browser).await.contains("Nouveaux chapitres"));
}

const WRITER_PERMISSIONS: [Permission; 4] = [
    Permission::ReadSeries,
    Permission::ReadChapters,
    Permission::ReadChapterRead,
    Permission::WriteChapterRead,
];

async fn writer<'a>(server: &'a Server, name: &str, rating: &str) -> (Browser<'a>, i64) {
    let id = server.add_user(name, PASSWORD, rating, &WRITER_PERMISSIONS).await;
    let browser = Browser::new(server);
    assert_eq!(browser.sign_in(name, PASSWORD).await.status, StatusCode::SEE_OTHER);
    (browser, id)
}

/// The history of a chapter for a user: seconds, or `None` when there is no row.
async fn history_seconds(server: &Server, user: i64, chapter: i64) -> Option<i64> {
    server
        .db
        .run(move |c| {
            history::table
                .find((chapter, user))
                .select(history::seconds)
                .first(c)
                .optional()
                .map_err(DbError::from)
        })
        .await
        .unwrap()
}

#[tokio::test]
async fn the_reader_opens_a_chapter_where_the_user_stopped_with_its_neighbours() {
    let server = Server::with_web().await;
    let (browser, user) = writer(&server, "ada", "Adult").await;
    let serie = server.add_serie("Moon", None).await;
    let first = server.add_pages(serie, 1, 3).await;
    let second = server.add_pages(serie, 2, 5).await;
    let third = server.add_pages(serie, 3, 2).await;
    add_read(&server, user, second, 3).await;

    let page = browser.get(&format!("/web/chapters/{second}")).await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(is_page(&page));
    let text = page.text();
    assert!(text.contains(&format!(r#"data-chapter="{second}""#)), "{text}");
    assert!(text.contains(&format!(r#"data-serie="{serie}""#)));
    assert!(text.contains(r#"data-pages="5""#));
    assert!(text.contains(r#"data-start="3""#), "{text}");
    assert!(text.contains(r#" data-report="1""#));
    assert!(text.contains(&format!(r#"data-previous href="/web/chapters/{first}""#)));
    assert!(text.contains(&format!(r#"data-next href="/web/chapters/{third}""#)));
    assert!(text.contains("data-slider"));
    assert!(text.contains("Long strip"));
    assert!(!text.contains("<select"), "{text}");
    assert!(text.contains(r#"name="mode" value="auto" checked>"#));
    assert!(text.contains("Moon · Chapter 2"), "the title says where");

    // The ends have one neighbour.
    let last = browser.get(&format!("/web/chapters/{third}")).await.text();
    assert!(!last.contains("data-next") && last.contains("data-previous"), "{last}");

    // Landing by htmx gives the content alone.
    let fragment = browser
        .get_with(
            &format!("/web/chapters/{second}"),
            &[("hx-request", "true"), ("hx-target", "content")],
        )
        .await;
    assert!(fragment.text().starts_with("<title>Moon · Chapter 2 · Manax</title>"));

    // The script is served from the page's own origin, which is all its security policy allows.
    let policy = page.header("content-security-policy");
    assert!(
        policy.contains("script-src 'self'") && policy.contains("blob:"),
        "{policy}"
    );
    assert!(text.contains("/web/static/") && text.contains("reader.js"));
}

#[tokio::test]
async fn a_hidden_or_missing_chapter_is_not_found_and_reading_needs_its_permission() {
    let server = Server::with_web().await;
    let (browser, _) = writer(&server, "kid", "Everyone").await;
    let hidden = server.add_serie("Adults only", Some("Adult")).await;
    let shown = server.add_serie("For all", Some("Everyone")).await;
    let secret = server.add_pages(hidden, 1, 2).await;
    let open = server.add_pages(shown, 1, 2).await;

    for path in [
        format!("/web/chapters/{secret}"),
        format!("/web/chapters/{secret}/layout"),
        format!("/web/chapters/{secret}/pages/0"),
        "/web/chapters/9999".to_owned(),
    ] {
        let answer = browser.get(&path).await;
        assert_eq!(answer.status, StatusCode::NOT_FOUND, "{path}");
    }
    for path in [
        format!("/web/chapters/{secret}/progress"),
        format!("/web/chapters/{secret}/mark-read"),
        format!("/web/chapters/{secret}/mark-unread"),
        format!("/web/chapters/{secret}/mark-before"),
    ] {
        let answer = browser.post(&path, &[("page", "1")]).await;
        assert_eq!(answer.status, StatusCode::NOT_FOUND, "{path}");
    }
    assert_eq!(
        browser.get(&format!("/web/chapters/{open}")).await.status,
        StatusCode::OK
    );

    // Without the permission to read chapters there is no reader, no page and no size.
    server
        .add_user(
            "shut",
            PASSWORD,
            "Adult",
            &[Permission::ReadSeries, Permission::WriteChapterRead],
        )
        .await;
    let shut = Browser::new(&server);
    shut.sign_in("shut", PASSWORD).await;
    for path in [
        format!("/web/chapters/{open}"),
        format!("/web/chapters/{open}/layout"),
        format!("/web/chapters/{open}/pages/0"),
    ] {
        assert_eq!(shut.get(&path).await.status, StatusCode::FORBIDDEN, "{path}");
    }
    // Nobody signed in is sent to sign in, never served a page.
    let nobody = Browser::new(&server);
    let answer = nobody.get(&format!("/web/chapters/{open}/pages/0")).await;
    assert_eq!(answer.status, StatusCode::SEE_OTHER);
}

#[tokio::test]
async fn the_reader_gets_the_pages_and_their_layout_through_the_cookie() {
    let server = Server::with_web().await;
    let (browser, _) = writer(&server, "ada", "Adult").await;
    let serie = server.add_serie("Moon", None).await;
    let chapter = server
        .add_chapter(serie, 1, &[("1.png", png(10, 20)), ("2.png", png(30, 15))])
        .await;

    let layout = browser.get(&format!("/web/chapters/{chapter}/layout")).await;
    assert_eq!(layout.status, StatusCode::OK);
    assert_eq!(
        layout.json::<serde_json::Value>(),
        serde_json::json!({
            "sizes": [{"width": 10, "height": 20}, {"width": 30, "height": 15}],
            "auto": "strip",
            "spreads": [[0], [1]],
        })
    );
    let page = browser.get(&format!("/web/chapters/{chapter}/pages/1")).await;
    assert_eq!(page.status, StatusCode::OK);
    assert_eq!(page.header("content-type"), "image/png");
    assert_eq!(page.body.as_ref(), png(30, 15).as_slice());
    assert_eq!(page.header("cache-control"), "private, no-cache");
    // The browser asks again and is told its copy is current.
    let again = browser
        .get_with(
            &format!("/web/chapters/{chapter}/pages/1"),
            &[("if-none-match", page.header("etag").as_str())],
        )
        .await;
    assert_eq!(again.status, StatusCode::NOT_MODIFIED);
    assert_eq!(
        browser.get(&format!("/web/chapters/{chapter}/pages/2")).await.status,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn the_reader_lays_a_chapter_out_as_the_client_does() {
    let server = Server::with_web().await;
    let (browser, _) = writer(&server, "ada", "Adult").await;
    let serie = server.add_serie("Moon", None).await;
    let layout = async |number: i64, width: u32, height: u32| {
        let page = png(width, height);
        let names = ["1.png", "2.png", "3.png", "4.png"];
        let chapter = server
            .add_chapter(serie, number, &names.map(|name| (name, page.clone())))
            .await;
        browser
            .get(&format!("/web/chapters/{chapter}/layout"))
            .await
            .json::<serde_json::Value>()
    };

    let book = layout(1, 20, 30).await;
    assert_eq!(book["auto"], "rtl", "a manga is read right to left");
    assert_eq!(book["spreads"], serde_json::json!([[0], [1, 2], [3]]));
    let tall = layout(2, 10, 40).await;
    assert_eq!(tall["auto"], "strip");
    let wide = layout(3, 30, 20).await;
    assert_eq!(wide["spreads"], serde_json::json!([[0], [1], [2], [3]]));
}

#[tokio::test]
async fn pages_are_rate_limited_and_the_reader_is_told_when_to_come_back() {
    let server = Server::start_with(Setup {
        pages: Some(manax_server::rate_limit::RateLimiter::new(
            2,
            std::time::Duration::from_millis(500),
            0,
        )),
        ..Setup::default()
    })
    .await;
    server.sign_in("owner", PASSWORD).await;
    server.set_web(true);
    let (browser, _) = writer(&server, "ada", "Adult").await;
    let serie = server.add_serie("Moon", None).await;
    let chapter = server.add_pages(serie, 1, 3).await;
    let path = format!("/web/chapters/{chapter}/pages/0");
    for _ in 0..2 {
        assert_eq!(browser.get(&path).await.status, StatusCode::OK);
    }
    let refused = browser.get(&path).await;
    assert_eq!(refused.status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(refused.header("retry-after"), "1");
    assert!(refused.body.is_empty(), "{}", refused.text());
    // The sizes and the page of the reader are not counted against the rate of the pages.
    assert_eq!(
        browser.get(&format!("/web/chapters/{chapter}/layout")).await.status,
        StatusCode::OK
    );
}

#[tokio::test]
async fn the_home_page_leaves_out_the_series_rated_above_the_maximum_of_the_browser() {
    let server = Server::with_web().await;
    let mut permissions = READER_PERMISSIONS.to_vec();
    permissions.extend([
        Permission::ReadAgeRatings,
        Permission::ReadMyCategories,
        Permission::WriteMyCategories,
    ]);
    let ada = server.add_user("ada", PASSWORD, "Adult", &permissions).await;
    let kim = server.add_user("kim", PASSWORD, "Teen", &permissions).await;
    let token = server.sign_in("ada", PASSWORD).await.access_token;
    let category: i64 = server
        .call(
            Method::POST,
            "/api/me/categories",
            Some(&token),
            Some(json!({ "name": "Mine" })),
        )
        .await
        .json();
    for (title, rating) in [
        ("Plain Moon", None),
        ("Kids Moon", Some("Everyone")),
        ("Teen Moon", Some("Teen")),
        ("Grown Moon", Some("Adult")),
    ] {
        let serie = server.add_serie(title, rating).await;
        let chapter = server.add_pages(serie, 1, 3).await;
        add_read(&server, ada, chapter, 0).await;
        add_read(&server, kim, chapter, 0).await;
        let added = server
            .call(
                Method::PUT,
                &format!("/api/me/categories/{category}/series/{serie}"),
                Some(&token),
                None,
            )
            .await;
        assert!(added.status.is_success(), "{}", added.status);
    }
    let library = server.add_library("Adult").await;
    let browser = Browser::new(&server);
    browser.sign_in("ada", PASSWORD).await;
    let teen = ("cookie", "manax_web_max_age_rating=12");
    let part = async |browser: &Browser, target: &str, cookie| {
        browser
            .get_with("/web", &[("hx-request", "true"), ("hx-target", target), cookie])
            .await
            .text()
    };
    let assert_narrowed = |page: &str| {
        for title in ["Plain Moon", "Kids Moon", "Teen Moon"] {
            assert!(page.contains(title), "{title}: {page}");
        }
        assert!(!page.contains("Grown Moon"), "{page}");
    };

    for section in ["home-featured", "home-latest", "home-reading"] {
        assert_narrowed(&part(&browser, section, teen).await);
    }
    // The libraries are not filtered.
    for path in ["/web/series", "/web/series?q=Moon"] {
        let shown = browser.get_with(path, &[teen]).await.text();
        assert!(shown.contains("Grown Moon"), "{shown}");
    }
    let ids: Vec<i64> = browser.get_with("/web/series/ids", &[teen]).await.json();
    assert_eq!(ids.len(), 4);
    // The tab of a library stays, whatever its rating.
    let home = browser.get_with("/web", &[teen]).await.text();
    assert!(home.contains(&format!("library={library}")), "{home}");
    // Nor are the categories.
    let categories = browser.get_with("/web/categories", &[teen]).await.text();
    assert!(categories.contains("Grown Moon"), "{categories}");
    let ids: Vec<i64> = browser.get_with("/web/categories/ids", &[teen]).await.json();
    assert_eq!(ids.len(), 4);

    // The limit of the account holds over a higher maximum, and its ratings alone are offered.
    let limited = Browser::new(&server);
    limited.sign_in("kim", PASSWORD).await;
    let grown = ("cookie", "manax_web_max_age_rating=18");
    assert_narrowed(&part(&limited, "home-latest", grown).await);
    let settings = limited.get("/web/settings").await.text();
    assert!(settings.contains(r#"value="" checked"#), "{settings}");
    assert!(
        settings.contains(r#"value="12""#) && !settings.contains(r#"value="18""#),
        "{settings}"
    );
    let settings = browser.get_with("/web/settings", &[teen]).await.text();
    assert!(settings.contains(r#"value="12" checked"#), "{settings}");

    let chosen = browser.post("/web/settings/max-age-rating", &[("max", "12")]).await;
    assert_eq!(
        (chosen.status, chosen.header("location").as_str()),
        (StatusCode::SEE_OTHER, "/web/settings")
    );
    let cookie = chosen.header("set-cookie");
    assert!(cookie.starts_with("manax_web_max_age_rating=12; "), "{cookie}");
    let unknown = browser.post("/web/settings/max-age-rating", &[("max", "teen")]).await;
    assert_eq!(unknown.status, StatusCode::BAD_REQUEST);

    // Without the permission to read the ratings there is no setting, and a maximum kept does nothing.
    let (bare, _) = reader(&server, "bare", "Adult").await;
    let shown = part(&bare, "home-latest", teen).await;
    assert!(shown.contains("Grown Moon"), "{shown}");
    assert!(!bare.get("/web/settings").await.text().contains("max-age-rating"));
    // Nor with the feature off.
    set_feature(&server, FeatureType::AgeRating, false);
    let shown = part(&browser, "home-latest", teen).await;
    assert!(shown.contains("Grown Moon"), "{shown}");
    assert!(!browser.get("/web/settings").await.text().contains("max-age-rating"));
}

#[tokio::test]
async fn progress_is_recorded_as_the_api_records_it() {
    let server = Server::with_web().await;
    let (browser, user) = writer(&server, "ada", "Adult").await;
    let serie = server.add_serie("Moon", None).await;
    let chapter = server.add_pages(serie, 1, 5).await;
    let path = format!("/web/chapters/{chapter}/progress");

    let answer = browser.post(&path, &[("page", "2"), ("seconds", "30")]).await;
    assert_eq!(answer.status, StatusCode::NO_CONTENT);
    assert_eq!(server.stored_read(chapter, user).await.map(|read| read.0), Some(2));
    assert_eq!(history_seconds(&server, user, chapter).await, Some(30));

    // The time adds up, and one report adds at most an hour.
    browser.post(&path, &[("page", "3"), ("seconds", "99999")]).await;
    assert_eq!(server.stored_read(chapter, user).await.map(|read| read.0), Some(3));
    assert_eq!(history_seconds(&server, user, chapter).await, Some(30 + 3600));

    // Past the last page is the last page, which finishes the chapter; a finished chapter stays finished.
    browser.post(&path, &[("page", "40"), ("seconds", "5")]).await;
    assert_eq!(server.stored_read(chapter, user).await.map(|read| read.0), Some(4));
    browser.post(&path, &[("page", "0"), ("seconds", "5")]).await;
    assert_eq!(server.stored_read(chapter, user).await.map(|read| read.0), Some(4));
    assert_eq!(history_seconds(&server, user, chapter).await, Some(30 + 3600 + 5 + 5));

    // What the reader's `sendBeacon` sends: a form without a seconds field, then no page at all.
    let beacon = browser.post(&path, &[("page", "1")]).await;
    assert_eq!(beacon.status, StatusCode::NO_CONTENT);
    for fields in [
        &[("seconds", "3")][..],
        &[("page", "x")],
        &[("page", "1"), ("seconds", "-3")],
    ] {
        assert_eq!(
            browser.post(&path, fields).await.status,
            StatusCode::BAD_REQUEST,
            "{fields:?}"
        );
    }

    // Only a page of the server may report.
    let foreign = browser
        .post_with(&path, &[("page", "1")], &[("origin", "http://evil.test")])
        .await;
    assert_eq!(foreign.status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn a_chapter_the_reader_leaves_on_its_first_page_is_not_started() {
    let server = Server::with_web().await;
    let (browser, user) = writer(&server, "ada", "Adult").await;
    let serie = server.add_serie("Moon", None).await;
    let chapter = server.add_pages(serie, 1, 5).await;
    let report = async |chapter: i64, page: &str| {
        let path = format!("/web/chapters/{chapter}/progress");
        let answer = browser.post(&path, &[("page", page), ("seconds", "30")]).await;
        assert_eq!(answer.status, StatusCode::NO_CONTENT);
    };
    let page_read = async |chapter: i64| server.stored_read(chapter, user).await.map(|read| read.0);

    // Never read: neither a read nor a history entry.
    report(chapter, "0").await;
    assert_eq!(page_read(chapter).await, None);
    assert_eq!(history_seconds(&server, user, chapter).await, None);

    // In progress and taken back there: the read goes, the history entry stays.
    report(chapter, "2").await;
    report(chapter, "0").await;
    assert_eq!(page_read(chapter).await, None);
    assert_eq!(history_seconds(&server, user, chapter).await, Some(30));

    // Opening a chapter of one page finishes it.
    let single = server.add_pages(serie, 2, 1).await;
    report(single, "0").await;
    assert_eq!(page_read(single).await, Some(0));
    assert_eq!(history_seconds(&server, user, single).await, Some(30));
}

#[tokio::test]
async fn without_the_permission_to_write_reads_the_reader_works_and_records_nothing() {
    let server = Server::with_web().await;
    let (browser, user) = reader(&server, "ada", "Adult").await;
    let serie = server.add_serie("Moon", None).await;
    let chapter = server.add_pages(serie, 1, 3).await;

    let page = browser.get(&format!("/web/chapters/{chapter}")).await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(!page.text().contains("data-report"), "{}", page.text());
    for path in ["progress", "mark-read", "mark-unread", "mark-before"] {
        let answer = browser
            .post(&format!("/web/chapters/{chapter}/{path}"), &[("page", "1")])
            .await;
        assert_eq!(answer.status, StatusCode::FORBIDDEN, "{path}");
    }
    assert_eq!(server.stored_read(chapter, user).await, None);
    assert_eq!(history_seconds(&server, user, chapter).await, None);
    // Nor are marks offered on the serie page.
    let list = browser.get(&format!("/web/series/{serie}")).await.text();
    assert!(!list.contains("mark-read"), "{list}");
}

#[tokio::test]
async fn chapters_are_marked_read_unread_and_read_up_to_here_in_place() {
    let server = Server::with_web().await;
    let (browser, user) = writer(&server, "ada", "Adult").await;
    let serie = server.add_serie("Moon", None).await;
    let one = server.add_pages(serie, 1, 3).await;
    let two = server.add_pages(serie, 2, 3).await;
    let three = server.add_pages(serie, 3, 3).await;
    add_read(&server, user, two, 0).await;

    let page = browser.get(&format!("/web/series/{serie}")).await.text();
    assert!(
        page.contains(&format!(r#"hx-post="/web/chapters/{one}/mark-read""#)),
        "{page}"
    );
    assert!(page.contains(&format!(r#"href="/web/chapters/{one}""#)));
    assert!(
        !page.contains(&format!("/web/chapters/{one}/mark-before")),
        "nothing comes before the first chapter"
    );
    assert!(page.contains(&format!("/web/chapters/{three}/mark-before")));

    // Marked, not read: the history stays empty. The answer is the chapter list alone.
    let marked = browser.post(&format!("/web/chapters/{three}/mark-read"), &[]).await;
    assert_eq!(marked.status, StatusCode::OK);
    let list = marked.text();
    assert!(list.starts_with(r#"<section id="chapters">"#), "{list}");
    assert!(!list.contains("<html"));
    assert_eq!(server.stored_read(three, user).await.map(|read| read.0), Some(2));
    assert_eq!(history_seconds(&server, user, three).await, None);
    assert_eq!(list.matches(r#"class="state finished""#).count(), 1);
    assert_eq!(list.matches("p. 1 / 3").count(), 1, "chapter 2 is started");

    // Read up to chapter 3: chapters 1 and 2 are finished, and 3 keeps its date.
    let before = server.stored_read(three, user).await.unwrap().1;
    let up = browser.post(&format!("/web/chapters/{three}/mark-before"), &[]).await;
    assert_eq!(up.text().matches(r#"class="state finished""#).count(), 3);
    assert_eq!(server.stored_read(one, user).await.map(|read| read.0), Some(2));
    assert_eq!(server.stored_read(two, user).await.map(|read| read.0), Some(2));
    assert_eq!(server.stored_read(three, user).await.unwrap().1, before);

    let unread = browser.post(&format!("/web/chapters/{two}/mark-unread"), &[]).await;
    assert_eq!(unread.text().matches(r#"class="state finished""#).count(), 2);
    assert_eq!(unread.text().matches(r#"class="state unread""#).count(), 1);
    assert_eq!(server.stored_read(two, user).await, None);
    // Nothing to forget is not an error.
    assert_eq!(
        browser
            .post(&format!("/web/chapters/{two}/mark-unread"), &[])
            .await
            .status,
        StatusCode::OK
    );

    // A mark comes from a page of the server only.
    let foreign = browser
        .post_with(
            &format!("/web/chapters/{two}/mark-read"),
            &[],
            &[("origin", "http://evil.test")],
        )
        .await;
    assert_eq!(foreign.status, StatusCode::FORBIDDEN);
    assert_eq!(server.stored_read(two, user).await, None);
}

#[tokio::test]
async fn an_issue_with_a_chapter_is_reported_from_its_menu() {
    let server = Server::with_web().await;
    let owner = server.sign_in("owner", PASSWORD).await.access_token;
    let permissions = [
        Permission::ReadSeries,
        Permission::ReadChapters,
        Permission::ReadAllIssues,
        Permission::WriteIssues,
    ];
    let (browser, user) = own(&server, "ada", "Everyone", &permissions).await;
    // May report by the API, but not list the problems: as in the client, nothing is offered.
    let (blind, _) = own(
        &server,
        "blind",
        "Everyone",
        &[
            Permission::ReadSeries,
            Permission::ReadChapters,
            Permission::WriteIssues,
        ],
    )
    .await;
    let serie = server.add_serie("Moon", None).await;
    let chapter = server.add_pages(serie, 1, 3).await;
    let hidden_serie = server.add_serie("Hidden", Some("Adult")).await;
    let hidden = server.add_pages(hidden_serie, 1, 3).await;
    let page = format!("/web/series/{serie}");
    let report = format!("/web/chapters/{chapter}/report");
    let offered = format!(r#"hx-get="{report}""#);

    set_feature(&server, FeatureType::ReportedIssues, false);
    assert!(!browser.get(&page).await.text().contains(&offered));
    assert_eq!(browser.get(&report).await.status, StatusCode::FORBIDDEN);
    assert_eq!(
        browser.post(&format!("{report}/1"), &[]).await.status,
        StatusCode::FORBIDDEN
    );

    set_feature(&server, FeatureType::ReportedIssues, true);
    assert!(!blind.get(&page).await.text().contains(&offered));
    assert_eq!(blind.get(&report).await.status, StatusCode::FORBIDDEN);
    assert_eq!(
        blind.post(&format!("{report}/1"), &[]).await.status,
        StatusCode::FORBIDDEN
    );
    let list = browser.get(&page).await.text();
    assert!(list.contains(&offered), "{list}");
    assert!(!list.contains("mark-read"), "the marks need their own permission");

    let types = server.issues(&owner, "chapters/reported/types").await;
    let problems = browser.get(&report).await.text();
    assert!(!problems.contains("<html"), "{problems}");
    for problem in &types {
        // As the template escapes it.
        let name = problem["name"].as_str().unwrap().replace('\'', "&#39;");
        assert!(problems.contains(&name), "{problems}");
        assert!(
            problems.contains(&format!(r#"hx-post="{report}/{}""#, problem["id"])),
            "{problems}"
        );
    }

    let problem = types[0]["id"].as_i64().unwrap();
    let sent = browser.post(&format!("{report}/{problem}"), &[]).await;
    assert_eq!(sent.status, StatusCode::OK);
    assert!(sent.text().contains("Issue reported."), "{}", sent.text());
    let again = browser.post(&format!("{report}/{problem}"), &[]).await;
    assert_eq!(again.status, StatusCode::OK);
    assert!(again.text().contains("You already reported this problem."));
    for missing in [
        format!("/web/chapters/{hidden}/report/{problem}"),
        format!("{report}/999"),
    ] {
        assert_eq!(
            browser.post(&missing, &[]).await.status,
            StatusCode::NOT_FOUND,
            "{missing}"
        );
    }

    let reported = server.issues(&owner, "chapters/reported").await;
    assert_eq!(reported.len(), 1);
    assert_eq!(reported[0]["chapterId"], chapter);
    assert_eq!(reported[0]["problemId"], problem);
    assert_eq!(reported[0]["userId"], user);
}

// Live updates: `/web/push`, the push channel of the pages. The script that turns the events into refreshes has no
// browser test harness here; what the server must give it is tested.

mod live {
    use axum::http::{StatusCode, header};
    use manax_library::dto::feature::FeatureType;
    use manax_library::dto::permission::Permission;
    use manax_library::notification::{Notification, NotificationType};
    use manax_server::hub::{Audience, MAX_CONNECTIONS_PER_USER};
    use serde_json::json;
    use std::net::SocketAddr;
    use tokio_tungstenite::tungstenite::Error;
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;

    use super::{reader, set_feature};
    use crate::common::{Browser, PASSWORD, Server, png};
    use crate::push::{Socket, connect as connect_client, next};

    /// A page opening its socket: the cookie and the `Origin` a browser sends from a page of the server.
    async fn connect_with(address: SocketAddr, cookie: Option<&str>, origin: Option<&str>) -> Result<Socket, Error> {
        let mut request = format!("ws://{address}/web/push").into_client_request().unwrap();
        if let Some(cookie) = cookie {
            let cookie = format!("manax_web_session={cookie}").parse().unwrap();
            request.headers_mut().insert(header::COOKIE, cookie);
        }
        if let Some(origin) = origin {
            request.headers_mut().insert(header::ORIGIN, origin.parse().unwrap());
        }
        let (mut socket, _) = tokio_tungstenite::connect_async(request).await?;
        assert_eq!(
            next(&mut socket).await.map(|n| n.kind()),
            Some(NotificationType::Connected)
        );
        Ok(socket)
    }

    async fn page(address: SocketAddr, browser: &Browser<'_>) -> Result<Socket, Error> {
        connect_with(address, browser.cookie().as_deref(), Some(&format!("http://{address}"))).await
    }

    fn refused(result: Result<Socket, Error>) -> StatusCode {
        match result {
            Err(Error::Http(response)) => response.status(),
            Err(error) => panic!("{error}"),
            Ok(_) => panic!("connected"),
        }
    }

    /// The events of a connection up to the marker `PersonDeleted(0)`; the connection's user must be sent one.
    async fn until_marker(socket: &mut Socket) -> Vec<NotificationType> {
        let mut kinds = Vec::new();
        loop {
            let event = next(socket).await.expect("closed before the marker");
            if matches!(event, Notification::PersonDeleted(0)) {
                return kinds;
            }
            kinds.push(event.kind());
        }
    }

    /// Whether the server closes the connection, whatever it sends before.
    async fn is_closed(socket: &mut Socket) -> bool {
        while let Some(_event) = next(socket).await {}
        true
    }

    async fn user<'a>(server: &'a Server, name: &str) -> (Browser<'a>, i64) {
        let id = server
            .add_user(name, PASSWORD, "Adult", &[Permission::ReadSeries])
            .await;
        let browser = Browser::new(server);
        assert_eq!(browser.sign_in(name, PASSWORD).await.status, StatusCode::SEE_OTHER);
        (browser, id)
    }

    #[tokio::test]
    async fn the_socket_of_a_page_takes_the_cookie_and_the_origin_of_the_server() {
        let server = Server::with_web().await;
        let address = server.listen().await;
        let browser = Browser::new(&server);
        browser.sign_in("reader", PASSWORD).await;
        let cookie = browser.cookie().unwrap();
        let own = format!("http://{address}");

        assert!(connect_with(address, Some(&cookie), Some(&own)).await.is_ok());
        // No cookie: the sign-in page, which a socket does not follow.
        assert_eq!(
            refused(connect_with(address, None, Some(&own)).await),
            StatusCode::SEE_OTHER
        );
        assert_eq!(
            refused(connect_with(address, Some("nonsense"), Some(&own)).await),
            StatusCode::SEE_OTHER
        );
        // A page of another site gets no socket with the user's cookie, nor does a client sending no origin.
        for origin in [Some("http://evil.test"), Some("http://127.0.0.1:1"), None] {
            assert_eq!(
                refused(connect_with(address, Some(&cookie), origin).await),
                StatusCode::FORBIDDEN,
                "{origin:?}"
            );
        }

        // The channels are kept apart: a token is no use here, and the cookie is none on the API's.
        let token = server.sign_in("reader", PASSWORD).await.access_token;
        let mut request = format!("ws://{address}/web/push").into_client_request().unwrap();
        request
            .headers_mut()
            .insert(header::AUTHORIZATION, format!("Bearer {token}").parse().unwrap());
        request.headers_mut().insert(header::ORIGIN, own.parse().unwrap());
        let Err(Error::Http(response)) = tokio_tungstenite::connect_async(request).await else {
            panic!("a token opened a page's socket")
        };
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        let mut request = format!("ws://{address}{}", manax_library::notification::PATH)
            .into_client_request()
            .unwrap();
        request
            .headers_mut()
            .insert(header::COOKIE, format!("manax_web_session={cookie}").parse().unwrap());
        let Err(Error::Http(response)) = tokio_tungstenite::connect_async(request).await else {
            panic!("the cookie opened the API's socket")
        };
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

        // Off, the path is 404 as every other of the web UI.
        set_feature(&server, FeatureType::WebUi, false);
        assert_eq!(
            refused(connect_with(address, Some(&cookie), Some(&own)).await),
            StatusCode::NOT_FOUND
        );
    }

    #[tokio::test]
    async fn a_page_is_pushed_what_its_user_is_and_signing_out_closes_its_socket() {
        let server = Server::with_web().await;
        let serie = server.add_serie("Serie", None).await;
        let address = server.listen().await;
        let (browser, id) = user(&server, "someone").await;
        let mut socket = page(address, &browser).await.unwrap();

        server.hub.series_updated(vec![serie]);
        server.hub.notify(Audience::User(id), Notification::ReadDeleted(7));
        server.hub.notify(
            Audience::User(id),
            Notification::PermissionModified(vec![Permission::ReadSeries]),
        );
        server.hub.notify(Audience::User(id), Notification::PersonDeleted(0));
        assert_eq!(
            until_marker(&mut socket).await,
            [
                NotificationType::SerieUpdated,
                NotificationType::ReadDeleted,
                NotificationType::PermissionModified
            ]
        );

        // A hidden serie is a deletion, as for every reader.
        let hidden = server.add_serie("Hidden", Some("Adult")).await;
        let kid = server
            .add_user("kid", PASSWORD, "Everyone", &[Permission::ReadSeries])
            .await;
        let child = Browser::new(&server);
        child.sign_in("kid", PASSWORD).await;
        let mut kid_socket = page(address, &child).await.unwrap();
        server.hub.series_updated(vec![hidden]);
        server.hub.notify(Audience::User(kid), Notification::PersonDeleted(0));
        let first = next(&mut kid_socket).await.unwrap();
        assert!(
            matches!(first, Notification::SerieDeleted(gone) if gone == hidden),
            "{first:?}"
        );

        // Another session of the same user keeps its socket.
        let other = Browser::new(&server);
        other.sign_in("someone", PASSWORD).await;
        let mut other_socket = page(address, &other).await.unwrap();
        let out = browser.post("/web/logout", &[]).await;
        assert_eq!(out.status, StatusCode::SEE_OTHER);
        assert!(is_closed(&mut socket).await);
        server.hub.notify(Audience::User(id), Notification::PersonDeleted(0));
        assert!(until_marker(&mut other_socket).await.is_empty());
    }

    #[tokio::test]
    async fn what_ends_the_session_ends_the_socket() {
        let server = Server::with_web().await;
        let address = server.listen().await;
        let (browser, _id) = user(&server, "someone").await;
        let mut socket = page(address, &browser).await.unwrap();
        let token = server.sign_in("someone", PASSWORD).await;
        let out = server
            .call(
                axum::http::Method::POST,
                "/api/auth/logout-everywhere",
                Some(&token.access_token),
                None,
            )
            .await;
        assert!(out.status.is_success(), "{}", out.text());
        assert!(is_closed(&mut socket).await);
    }

    #[tokio::test]
    async fn a_user_has_eight_connections_whichever_kind_and_a_ninth_page_is_told_429() {
        let server = Server::with_web().await;
        let address = server.listen().await;
        let (browser, _id) = user(&server, "someone").await;
        let token = server.sign_in("someone", PASSWORD).await.access_token;
        let client = connect_client(address, &token).await;
        let mut pages = Vec::new();
        for _ in 1..MAX_CONNECTIONS_PER_USER {
            pages.push(page(address, &browser).await.unwrap());
        }
        assert_eq!(refused(page(address, &browser).await), StatusCode::TOO_MANY_REQUESTS);
        // A client past it is refused the same.
        let mut request = format!("ws://{address}{}", manax_library::notification::PATH)
            .into_client_request()
            .unwrap();
        request
            .headers_mut()
            .insert(header::AUTHORIZATION, format!("Bearer {token}").parse().unwrap());
        let Err(Error::Http(response)) = tokio_tungstenite::connect_async(request).await else {
            panic!("a ninth connection")
        };
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
        drop(client);
        // Another user is not counted.
        let (other, _) = user(&server, "another").await;
        assert!(page(address, &other).await.is_ok());
    }

    #[tokio::test]
    async fn a_feature_changing_is_told_to_every_page_and_the_web_ui_off_closes_them() {
        let server = Server::with_web().await;
        let address = server.listen().await;
        let (browser, _) = user(&server, "someone").await;
        let mut socket = page(address, &browser).await.unwrap();
        // The same user's client does not read features: it is not told.
        let token = server.sign_in("someone", PASSWORD).await.access_token;
        let mut client = connect_client(address, &token).await;
        // The owner reads them: told on every connection, once.
        let owner = Browser::new(&server);
        owner.sign_in("owner", PASSWORD).await;
        let mut owner_page = page(address, &owner).await.unwrap();
        let owner_token = server.sign_in("owner", PASSWORD).await.access_token;
        let mut owner_client = connect_client(address, &owner_token).await;
        let marker = || {
            server.hub.notify(
                Audience::Permission(Permission::ReadSeries),
                Notification::PersonDeleted(0),
            )
        };
        let set = async |feature: &str, on: bool| {
            let answer = server
                .call(
                    axum::http::Method::PUT,
                    &format!("/api/features/{feature}"),
                    Some(&owner_token),
                    Some(json!(on)),
                )
                .await;
            assert!(answer.status.is_success(), "{}", answer.text());
        };

        set("Ranks", true).await;
        marker();
        let told = [NotificationType::FeatureModified];
        assert_eq!(until_marker(&mut socket).await, told);
        assert_eq!(until_marker(&mut owner_page).await, told);
        assert_eq!(until_marker(&mut owner_client).await, told);
        assert!(until_marker(&mut client).await.is_empty());

        // Turned off, the pages have nothing to ask: their sockets are closed, the clients' are not.
        set("WebUi", false).await;
        assert!(is_closed(&mut socket).await);
        assert!(is_closed(&mut owner_page).await);
        marker();
        assert_eq!(
            until_marker(&mut owner_client).await,
            [NotificationType::FeatureModified]
        );
        assert!(until_marker(&mut client).await.is_empty());
    }

    #[tokio::test]
    async fn the_pages_say_where_they_are_live_and_load_the_script() {
        let server = Server::with_web().await;
        let serie = server.add_serie("Serie", None).await;
        let (browser, _) = user(&server, "someone").await;

        let login = Browser::new(&server).get("/web/login").await.text();
        assert!(!login.contains("data-push"), "nobody to push to before signing in");
        let home = browser.get("/web").await.text();
        assert!(home.contains(r#"data-push="/web/push""#), "{home}");
        assert!(home.contains(r#"<span id="live" hidden"#));
        assert!(
            home.contains("data-events=\"{&#34;"),
            "the script is told what each event changes"
        );
        assert!(!login.contains("data-events"));
        let script = home
            .split(r#"<script src=""#)
            .map(|rest| rest.split('"').next().unwrap())
            .find(|source| source.ends_with("/live.js"))
            .expect("live.js is loaded")
            .to_owned();
        let asset = browser.get(&script).await;
        assert_eq!(asset.status, StatusCode::OK);
        assert!(asset.header("content-type").starts_with("text/javascript"));
        assert!(asset.text().contains("dataset.push"));

        // What each page shows, and so what changes it.
        assert!(home.contains(r#"data-live="series images chapters reads libraries tags persons""#));
        let list = browser.get("/web/series").await.text();
        assert!(
            list.contains(r#"data-live="series images chapters reads libraries tags persons""#),
            "the covers show what is left to read"
        );
        let page = browser.get(&format!("/web/series/{serie}")).await.text();
        assert!(page.contains(r#"data-live="series images chapters volumes reads libraries tags persons ranks""#));
        assert!(page.contains(&format!(r#"data-live-serie="{serie}""#)), "{page}");
        // The reader is no page to refresh under the reader's hands.
        let chapter = server.add_chapter(serie, 1, &[("0.png", png(1, 1))]).await;
        let (writer, _) = reader(&server, "reading", "Adult").await;
        let reading = writer.get(&format!("/web/chapters/{chapter}")).await.text();
        assert!(!reading.contains("data-live="), "{reading}");
        // A fragment is the content alone, with the region in it for the script to find after a swap.
        let fragment = browser
            .get_with(
                &format!("/web/series/{serie}"),
                &[("hx-request", "true"), ("hx-target", "content")],
            )
            .await
            .text();
        assert!(
            fragment.contains("data-live=") && !fragment.contains("<html"),
            "{fragment}"
        );
    }
}

const OWN_PERMISSIONS: [Permission; 5] = [
    Permission::ReadSeries,
    Permission::ReadMyCategories,
    Permission::ReadRanks,
    Permission::ReadSelfStats,
    Permission::ReadChapterRead,
];

async fn add_category(server: &Server, user: i64, name: &'static str, order: i32, series: &[i64]) {
    let series = series.to_vec();
    server
        .insert_returning_id(move |c| {
            let id: i64 = diesel::insert_into(user_categories::table)
                .values((
                    user_categories::user_id.eq(user),
                    user_categories::name.eq(name),
                    user_categories::order.eq(order),
                ))
                .returning(user_categories::id)
                .get_result(c)?;
            for serie in series {
                diesel::insert_into(user_category_series::table)
                    .values((
                        user_category_series::user_category_id.eq(id),
                        user_category_series::serie_id.eq(serie),
                        user_category_series::added.eq(Utc::now()),
                    ))
                    .execute(c)?;
            }
            Ok(id)
        })
        .await;
}

/// A rank of the scale the database starts with: S 12, A 10, B 8 ... E 2.
async fn rank(server: &Server, name: &'static str) -> i64 {
    server
        .insert_returning_id(move |c| ranks::table.filter(ranks::name.eq(name)).select(ranks::id).first(c))
        .await
}

async fn give_rank(server: &Server, user: i64, serie: i64, rank: i64) {
    server
        .insert_returning_id(move |c| {
            diesel::insert_into(user_ranks::table)
                .values((
                    user_ranks::user_id.eq(user),
                    user_ranks::serie_id.eq(serie),
                    user_ranks::rank_id.eq(rank),
                ))
                .execute(c)?;
            Ok(0)
        })
        .await;
}

async fn own<'a>(server: &'a Server, name: &str, rating: &str, permissions: &[Permission]) -> (Browser<'a>, i64) {
    let id = server.add_user(name, PASSWORD, rating, permissions).await;
    let browser = Browser::new(server);
    assert_eq!(browser.sign_in(name, PASSWORD).await.status, StatusCode::SEE_OTHER);
    (browser, id)
}

#[tokio::test]
async fn the_bottom_bar_and_the_more_page_offer_what_the_user_may_open() {
    let server = Server::with_web().await;
    let extra = [Permission::ReadTags, Permission::ReadChapters];
    let with_extra = [&OWN_PERMISSIONS[..], &extra].concat();
    let (all, _) = own(&server, "all", "Adult", &with_extra).await;
    let (bare, _) = own(&server, "bare", "Adult", &[Permission::ReadSeries]).await;
    let bar = |text: &str| {
        let from = text.find(r#"<nav class="bottom-bar""#).expect("a bottom bar");
        let length = text[from..].find("</nav>").unwrap();
        text[from..from + length].to_owned()
    };
    let more = |text: &str| {
        let from = text.find(r#"<main id="content">"#).unwrap();
        text[from..].to_owned()
    };
    let marked = |bar: &str| {
        let link = bar.split("<a ").find(|link| link.contains("aria-current")).unwrap();
        link.split('"').nth(1).unwrap().to_owned()
    };

    let home = bar(&all.get("/web").await.text());
    assert!(home.contains(r#"href="/web/categories""#), "{home}");
    assert_eq!(marked(&home), "/web");
    assert_eq!(
        marked(&bar(&all.get("/web/categories").await.text())),
        "/web/categories"
    );
    for path in [
        "/web/more",
        "/web/history",
        "/web/tags",
        "/web/persons",
        "/web/stats",
        "/web/settings",
    ] {
        let text = all.get(path).await.text();
        assert_eq!(marked(&bar(&text)), "/web/more", "{path}");
    }

    let page = all.get("/web/more").await;
    assert_eq!(page.status, StatusCode::OK);
    let page = more(&page.text());
    for expected in [
        r#"href="/web/history""#,
        r#"href="/web/tags""#,
        r#"href="/web/stats""#,
        r#"href="/web/settings""#,
        r#"action="/web/language""#,
        "data-theme-toggle",
        r#"action="/web/logout""#,
        r#"<span class="who-name">all</span>"#,
    ] {
        assert!(page.contains(expected), "{expected}: {page}");
    }

    let text = bare.get("/web/more").await.text();
    assert!(!bar(&text).contains("/web/categories"), "{text}");
    let page = more(&text);
    assert!(page.contains(r#"href="/web/settings""#), "{page}");
    for hidden in ["history", "tags", "persons", "ranks", "stats"] {
        assert!(!page.contains(&format!(r#"href="/web/{hidden}""#)), "{hidden}: {page}");
    }
}

#[tokio::test]
async fn the_navigation_offers_the_pages_of_the_user_their_feature_and_permission_allow() {
    let server = Server::with_web().await;
    let (all, _) = own(&server, "all", "Adult", &OWN_PERMISSIONS).await;
    let (bare, _) = own(&server, "bare", "Adult", &[Permission::ReadSeries]).await;
    let links = ["/web/categories", "/web/ranks", "/web/stats"];

    // The tests start with categories on and ranks off.
    set_feature(&server, FeatureType::UserCategories, false);
    let home = all.get("/web").await.text();
    assert!(
        home.contains(r#"href="/web/stats""#) && !home.contains(r#"href="/web/categories""#),
        "{home}"
    );
    assert!(!home.contains(r#"href="/web/ranks""#));
    set_feature(&server, FeatureType::UserCategories, true);
    set_feature(&server, FeatureType::Ranks, true);
    let home = all.get("/web").await.text();
    for link in links {
        assert!(home.contains(&format!(r#"href="{link}""#)), "{link}");
    }
    // Without the permission, no link, on any page.
    for path in ["/web", "/web/series"] {
        let text = bare.get(path).await.text();
        for link in links {
            assert!(!text.contains(&format!(r#"href="{link}""#)), "{path} {link}");
        }
    }
    // The page the user is on is marked.
    assert!(home.contains(r#"data-section="home" aria-current="page""#));
    let ranks = all.get("/web/ranks").await.text();
    assert!(ranks.contains(r#"data-section="ranks" aria-current="page""#));
    // The sidebar's entries and the three of the bottom bar.
    assert_eq!(ranks.matches("data-section=").count(), 8);
    // Refusals carry the navigation too.
    let missing = all.get("/web/nowhere").await;
    assert_eq!(missing.status, StatusCode::NOT_FOUND);
    assert!(missing.text().contains(r#"href="/web/ranks""#));
    // A feature going off takes its link away.
    set_feature(&server, FeatureType::Ranks, false);
    assert!(!all.get("/web").await.text().contains(r#"href="/web/ranks""#));
}

#[tokio::test]
async fn the_categories_page_lists_the_users_own_in_order_without_the_hidden_series() {
    let server = Server::with_web().await;
    set_feature(&server, FeatureType::UserCategories, true);
    let (browser, user) = own(&server, "kid", "Everyone", &OWN_PERMISSIONS).await;
    let (_, other) = own(&server, "other", "Adult", &OWN_PERMISSIONS).await;
    let first = server.add_serie("First", Some("Everyone")).await;
    let second = server.add_serie("Second", Some("Everyone")).await;
    let adult = server.add_serie("Adult only", Some("Adult")).await;
    add_category(&server, user, "Later", 2, &[second]).await;
    add_category(&server, user, "Favourites", 1, &[second, adult, first]).await;
    add_category(&server, user, "Empty", 3, &[adult]).await;
    add_category(&server, other, "Not yours", 0, &[first]).await;

    let page = browser.get("/web/categories").await;
    assert!(
        page.text().contains(r#"data-live="series images chapters reads tags""#),
        "live for its series and the tags to filter on"
    );
    assert_eq!(page.status, StatusCode::OK);
    let text = page.text();
    assert!(is_page(&page));
    // A tab per category, the first one shown.
    let tabs: Vec<(&str, &str)> = text
        .split(r#"<a href=""#)
        .skip(1)
        .filter(|part| part.starts_with("/web/categories?category="))
        .map(|part| {
            let (href, rest) = part.split_once('"').unwrap();
            (href, rest.split(['>', '<']).nth(1).unwrap())
        })
        .collect();
    let names: Vec<&str> = tabs.iter().map(|tab| tab.1).collect();
    assert_eq!(names, ["Favourites", "Later", "Empty"], "{text}");
    assert!(text.contains(r#" aria-current="page">Favourites</a>"#));
    assert_eq!(titles(&text), ["First", "Second"]);
    assert!(!text.contains("Adult only") && !text.contains("Not yours"));
    let later = browser.get(tabs[1].0).await.text();
    assert!(later.contains(r#" aria-current="page">Later</a>"#));
    assert_eq!(titles(&later), ["Second"]);
    assert!(
        browser
            .get(tabs[2].0)
            .await
            .text()
            .contains("No series in this category.")
    );
    let fragment = browser
        .get_with("/web/categories", &[("hx-request", "true"), ("hx-target", "content")])
        .await;
    assert!(fragment.text().starts_with("<title>Categories · Manax</title>"));

    // No categories: a line says so.
    let (empty, _) = own(&server, "empty", "Adult", &OWN_PERMISSIONS).await;
    assert!(empty.get("/web/categories").await.text().contains("No categories yet."));
}

#[tokio::test]
async fn a_category_is_searched_sorted_and_filtered_within_itself() {
    let server = Server::with_web().await;
    set_feature(&server, FeatureType::UserCategories, true);
    let permissions = [
        Permission::ReadSeries,
        Permission::ReadMyCategories,
        Permission::ReadTags,
    ];
    let (browser, user) = own(&server, "kid", "Everyone", &permissions).await;
    let (_, other) = own(&server, "other", "Everyone", &permissions).await;
    let alpha = server.add_serie("Alpha", None).await;
    let beta = server.add_serie("Beta", None).await;
    let outside = server.add_serie("Alpha outside", None).await;
    let adult = server.add_serie("Alpha adult", Some("Adult")).await;
    touch(&server, alpha, 3).await;
    touch(&server, beta, 1).await;
    let tag = server.add_tag("fun", &[beta, outside]).await;
    add_category(&server, user, "First", 1, &[outside]).await;
    add_category(&server, user, "Later", 2, &[alpha, beta, adult]).await;
    add_category(&server, other, "Not yours", 1, &[alpha]).await;
    let id_of = async |name: &'static str| {
        server
            .insert_returning_id(move |c| {
                user_categories::table
                    .filter(user_categories::name.eq(name))
                    .select(user_categories::id)
                    .first(c)
            })
            .await
    };
    let later = format!("/web/categories?category={}", id_of("Later").await);

    let page = browser.get(&later).await.text();
    assert_eq!(titles(&page), ["Alpha", "Beta"]);
    assert!(page.contains(r#"hx-get="/web/categories""#), "{page}");
    assert!(
        page.contains(r#"<input type="hidden" name="category""#),
        "searching stays in it"
    );
    let found = async |filter: &str| titles(&browser.get(&format!("{later}{filter}")).await.text());
    assert_eq!(found("&q=alpha").await, ["Alpha"]);
    assert_eq!(found("&sort=updated").await, ["Beta", "Alpha"]);
    assert_eq!(found("&order=desc").await, ["Beta", "Alpha"]);
    assert_eq!(found(&format!("&tag={tag}")).await, ["Beta"]);
    let none = browser.get(&format!("{later}&q=zzz")).await.text();
    assert!(none.contains("No series found.") && none.contains(r#"name="q" value="zzz""#));

    // The chips and the results alone stay in the category.
    let results = browser
        .get_with(
            &format!("{later}&tag={tag}"),
            &[("hx-request", "true"), ("hx-target", "results")],
        )
        .await
        .text();
    assert!(!results.contains("<form") && results.contains("1 series"), "{results}");
    assert!(
        results.contains(r#"class="chip" href="/web/categories?sort=name&#38;order=asc&#38;category="#),
        "{results}"
    );

    // No category named: the first one. Someone else's is not found either.
    assert_eq!(
        titles(&browser.get("/web/categories?q=alpha").await.text()),
        ["Alpha outside"]
    );
    let theirs = format!("/web/categories?category={}", id_of("Not yours").await);
    assert_eq!(titles(&browser.get(&theirs).await.text()), ["Alpha outside"]);

    let ids = async |path: String| browser.get(&path).await.json::<Vec<i64>>();
    let query = later.split_once('?').unwrap().1;
    assert_eq!(ids(format!("/web/categories/ids?{query}")).await, [alpha, beta]);
    assert_eq!(ids(format!("/web/categories/ids?{query}&q=alpha")).await, [alpha]);
    assert_eq!(ids("/web/categories/ids".to_owned()).await, [outside]);
}

#[tokio::test]
async fn a_long_category_is_paged() {
    let server = Server::with_web().await;
    set_feature(&server, FeatureType::UserCategories, true);
    let (browser, user) = own(&server, "kid", "Everyone", &OWN_PERMISSIONS).await;
    let mut series = Vec::new();
    for number in 0..30 {
        series.push(server.add_serie(&format!("serie {number:02}"), None).await);
    }
    add_category(&server, user, "Long", 1, &series).await;
    let first = browser.get("/web/categories").await.text();
    assert_eq!(titles(&first).len(), 24);
    let next = "/web/categories?sort=name&order=asc&page=2";
    assert!(first.contains(&next.replace('&', "&#38;")), "{first}");
    let more = browser
        .get_with(next, &[("hx-request", "true"), ("hx-target", "more-1")])
        .await
        .text();
    assert_eq!(titles(&more).len(), 6);
    assert!(!more.contains("<title>") && !more.contains("<form"));
    let ids: Vec<i64> = browser.get("/web/categories/ids").await.json();
    assert_eq!(ids.len(), 30);
}

/// The ids of the cards, in order.
fn card_ids(html: &str) -> Vec<i64> {
    html.split("data-serie=\"")
        .skip(1)
        .map(|rest| rest.split('"').next().unwrap().parse().unwrap())
        .collect()
}

#[tokio::test]
async fn select_all_takes_the_series_of_every_page_of_the_list() {
    let server = Server::with_web().await;
    set_feature(&server, FeatureType::UserCategories, true);
    let (browser, user) = own(&server, "kid", "Everyone", &OWN_PERMISSIONS).await;
    let mut series = Vec::new();
    for number in 0..30 {
        series.push(server.add_serie(&format!("serie {number:02}"), None).await);
    }
    server.add_serie("serie hidden", Some("Adult")).await;
    server.add_serie("other", None).await;
    add_category(&server, user, "Long", 1, &series[..28]).await;

    for (path, count) in [("/web/series", 30), ("/web/categories", 28)] {
        // A tag that is gone filters nothing, on either.
        let filter = "q=serie&tag=999&sort=name&order=desc";
        let mut listed = Vec::new();
        for page in 1..=2 {
            let target = format!("more-{page}");
            let cards = browser
                .get_with(
                    &format!("{path}?{filter}&page={page}"),
                    &[("hx-request", "true"), ("hx-target", &target)],
                )
                .await
                .text();
            listed.extend(card_ids(&cards));
        }
        assert_eq!(listed.len(), count, "{path}");
        let ids: Vec<i64> = browser.get(&format!("{path}/ids?{filter}")).await.json();
        assert_eq!(ids, listed, "{path}");
    }
}

#[tokio::test]
async fn the_categories_page_is_refused_as_the_api_is() {
    let server = Server::with_web().await;
    let (browser, _) = own(&server, "ada", "Adult", &OWN_PERMISSIONS).await;
    let (bare, _) = own(&server, "bare", "Adult", &[Permission::ReadSeries]).await;
    // Feature off.
    set_feature(&server, FeatureType::UserCategories, false);
    let off = browser.get("/web/categories").await;
    assert_eq!(off.status, StatusCode::FORBIDDEN);
    assert!(is_page(&off));
    set_feature(&server, FeatureType::UserCategories, true);
    assert_eq!(browser.get("/web/categories").await.status, StatusCode::OK);
    // No permission.
    assert_eq!(bare.get("/web/categories").await.status, StatusCode::FORBIDDEN);
    assert_eq!(bare.get("/web/categories/ids").await.status, StatusCode::FORBIDDEN);
    // Signed out: the sign-in page.
    assert_eq!(
        Browser::new(&server).get("/web/categories").await.status,
        StatusCode::SEE_OTHER
    );
}

/// The rows of the tier list: the name of each and the titles of its series.
fn tiers(page: &str) -> Vec<(String, Vec<String>)> {
    page.split("data-tier=\"")
        .skip(1)
        .map(|row| {
            let row = row.split("</section>").next().unwrap();
            let name = row.split("<h2>").nth(1).unwrap().split("</h2>").next().unwrap();
            (
                name.to_owned(),
                titles(row).iter().map(|title| title.to_string()).collect(),
            )
        })
        .collect()
}

#[tokio::test]
async fn the_tier_list_puts_every_serie_under_its_rank_and_the_serie_page_shows_the_rank() {
    let server = Server::with_web().await;
    set_feature(&server, FeatureType::Ranks, true);
    let (browser, user) = own(&server, "kid", "Everyone", &OWN_PERMISSIONS).await;
    let (_, other) = own(&server, "other", "Adult", &OWN_PERMISSIONS).await;
    let good = rank(&server, "A").await;
    let best = rank(&server, "S").await;
    let a = server.add_serie("Alpha", Some("Everyone")).await;
    let b = server.add_serie("Beta", Some("Everyone")).await;
    let c = server.add_serie("Gamma", Some("Everyone")).await;
    let adult = server.add_serie("Adult only", Some("Adult")).await;
    give_rank(&server, user, a, good).await;
    give_rank(&server, user, b, best).await;
    give_rank(&server, user, adult, best).await;
    give_rank(&server, other, c, best).await;

    let page = browser.get("/web/ranks").await;
    assert_eq!(page.status, StatusCode::OK);
    let text = page.text();
    let tiers = tiers(&text);
    let names: Vec<&str> = tiers.iter().map(|(name, _)| name.as_str()).collect();
    assert_eq!(names.first(), Some(&"SSS"), "highest value first, empty ones too");
    assert_eq!(names.last(), Some(&"Unranked"));
    let filled: Vec<(&str, Vec<&str>)> = tiers
        .iter()
        .filter(|(_, series)| !series.is_empty())
        .map(|(name, series)| (name.as_str(), series.iter().map(String::as_str).collect()))
        .collect();
    assert_eq!(
        filled,
        [("S", vec!["Beta"]), ("A", vec!["Alpha"]), ("Unranked", vec!["Gamma"])],
        "not the hidden serie, not another user's rank"
    );
    assert!(!text.contains("data-can-rank"), "read only without the permission");
    assert!(!text.contains("data-rank-dialog"));
    assert!(text.contains(r#"data-live="series images ranks""#));

    let ranked = browser.get(&format!("/web/series/{a}")).await.text();
    assert!(
        ranked.contains(r#"href="/web/ranks" aria-label="Your rank: A""#),
        "{ranked}"
    );
    assert!(
        !browser
            .get(&format!("/web/series/{c}"))
            .await
            .text()
            .contains("Your rank")
    );

    // Feature off: no page, no rank on the serie page. Without the permission, the same.
    let (bare, _) = own(&server, "bare", "Adult", &[Permission::ReadSeries]).await;
    assert_eq!(bare.get("/web/ranks").await.status, StatusCode::FORBIDDEN);
    assert!(!bare.get(&format!("/web/series/{a}")).await.text().contains("Your rank"));
    set_feature(&server, FeatureType::Ranks, false);
    let off = browser.get("/web/ranks").await;
    assert_eq!(off.status, StatusCode::FORBIDDEN);
    assert!(is_page(&off));
    assert!(
        !browser
            .get(&format!("/web/series/{a}"))
            .await
            .text()
            .contains("Your rank")
    );
}

#[tokio::test]
async fn a_serie_is_rated_from_its_page_and_the_tier_list() {
    let server = Server::with_web().await;
    set_feature(&server, FeatureType::Ranks, true);
    let permissions = [&OWN_PERMISSIONS[..], &[Permission::SetMyRank]].concat();
    let (browser, user) = own(&server, "kid", "Everyone", &permissions).await;
    let serie = server.add_serie("Alpha", Some("Everyone")).await;
    let path = format!("/web/series/{serie}");

    let page = browser.get(&path).await.text();
    assert!(
        page.contains(&format!(r#"data-rate="{serie}" data-rank="">"#)),
        "{page}"
    );
    assert!(page.contains("</svg>Rate</button>"));
    let dialog = page.split("data-rank-dialog").nth(1).unwrap();
    assert!(
        dialog.find("<span>SSS</span>") < dialog.find("<span>S</span>"),
        "best first"
    );

    let best = rank(&server, "S").await;
    give_rank(&server, user, serie, best).await;
    let page = browser.get(&path).await.text();
    assert!(
        page.contains(&format!(
            r#"data-rate="{serie}" data-rank="{best}" aria-label="Your rank: S""#
        )),
        "{page}"
    );

    let list = browser.get("/web/ranks").await.text();
    assert!(list.contains("data-can-rank") && list.contains("data-rank-dialog"));
}

/// A title is part of the serie, wherever a page names it: `ReadSeries`, as `api/series/{id}`.
#[tokio::test]
async fn without_the_permission_to_read_series_no_page_names_one() {
    let server = Server::with_web().await;
    set_feature(&server, FeatureType::UserCategories, true);
    set_feature(&server, FeatureType::Ranks, true);
    let (blind, user) = own(
        &server,
        "blind",
        "Adult",
        &[
            Permission::ReadChapters,
            Permission::ReadMyCategories,
            Permission::ReadRanks,
        ],
    )
    .await;
    let serie = server.add_serie("Moon", None).await;
    let chapter = server.add_pages(serie, 1, 2).await;
    add_category(&server, user, "Later", 1, &[serie]).await;
    let best = rank(&server, "S").await;
    give_rank(&server, user, serie, best).await;

    for path in [
        "/web".to_owned(),
        "/web/categories".to_owned(),
        "/web/ranks".to_owned(),
        format!("/web/chapters/{chapter}"),
    ] {
        let page = blind.get(&path).await;
        assert_eq!(page.status, StatusCode::OK, "{path}");
        assert!(!page.text().contains("Moon"), "{path}: {}", page.text());
    }
    let reader = blind.get(&format!("/web/chapters/{chapter}")).await.text();
    assert!(reader.contains("<title>Chapter 1 · Manax</title>"), "{reader}");
}

/// The answer to a mark is the chapters of the serie, which are only for who may read them.
#[tokio::test]
async fn a_mark_without_the_permission_to_read_chapters_is_made_and_tells_nothing() {
    let server = Server::with_web().await;
    let (blind, user) = own(
        &server,
        "blind",
        "Adult",
        &[Permission::ReadSeries, Permission::WriteChapterRead],
    )
    .await;
    let serie = server.add_serie("Moon", None).await;
    let chapter = server.add_pages(serie, 1, 3).await;
    let after = server.add_pages(serie, 2, 3).await;

    for (marked, mark, page) in [
        (chapter, "mark-read", Some(2)),
        (chapter, "mark-unread", None),
        (after, "mark-before", Some(2)),
    ] {
        let answer = blind.post(&format!("/web/chapters/{marked}/{mark}"), &[]).await;
        assert_eq!(answer.status, StatusCode::NO_CONTENT, "{mark}");
        assert_eq!(answer.text(), "", "{mark}");
        assert_eq!(
            server.stored_read(chapter, user).await.map(|read| read.0),
            page,
            "{mark}"
        );
    }
}

#[tokio::test]
async fn the_stats_page_shows_the_figures_of_the_api() {
    let server = Server::with_web().await;
    set_feature(&server, FeatureType::Ranks, true);
    let (browser, user) = own(&server, "ada", "Everyone", &OWN_PERMISSIONS).await;
    let done = server.add_serie("Done", Some("Everyone")).await;
    let going = server.add_serie("Going", Some("Everyone")).await;
    server.add_serie("Untouched", Some("Everyone")).await;
    server.add_serie("Adult only", Some("Adult")).await;
    let only = server
        .add_chapter(done, 1, &[("1.png", png(1, 1)), ("2.png", png(1, 1))])
        .await;
    let first = server.add_chapter(going, 1, &[("1.png", png(1, 1))]).await;
    server.add_chapter(going, 2, &[("1.png", png(1, 1))]).await;
    add_read(&server, user, only, 1).await;
    add_read(&server, user, first, 0).await;
    let good = rank(&server, "A").await;
    give_rank(&server, user, done, good).await;
    server
        .insert_returning_id(move |c| {
            diesel::insert_into(history::table)
                .values((
                    history::user_id.eq(user),
                    history::chapter_id.eq(only),
                    history::date.eq(Utc::now()),
                    history::seconds.eq(3725),
                    history::listed.eq(true),
                ))
                .execute(c)?;
            Ok(0)
        })
        .await;

    let page = browser.get("/web/stats").await;
    assert_eq!(page.status, StatusCode::OK);
    let text = page.text();
    assert!(is_page(&page));
    // The same numbers as `api/me/stats`.
    let token = server.sign_in("ada", PASSWORD).await.access_token;
    let stats: manax_library::dto::stats::UserStatsDto = server
        .call(Method::GET, "/api/me/stats", Some(&token), None)
        .await
        .json();
    assert_eq!(stats.series_total, 3);
    let row = |label: &str, value: i64| format!("<dt>{label}</dt><dd>{value}</dd>");
    assert!(text.contains(&row("Total", stats.series_total)), "{text}");
    assert!(text.contains(&row("Completed", stats.series_completed)));
    assert!(text.contains(&row("In progress", stats.series_in_progress)));
    assert!(text.contains(&row("Remaining", stats.series_remaining())));
    assert!(text.contains(&row("Read", stats.chapters_read)));
    assert!(text.contains(&format!(">{}<", stats.reading_time)), "{text}");
    assert_eq!(stats.reading_time, "01:02:05");
    assert!(text.contains("<dt>A</dt><dd>1</dd>"));

    // Without the permission: refused, as the API is.
    let (bare, _) = own(&server, "bare", "Adult", &[Permission::ReadSeries]).await;
    let refused = bare.get("/web/stats").await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN);
    assert!(is_page(&refused));
}

#[tokio::test]
async fn the_settings_page_is_open_to_every_signed_in_user() {
    let server = Server::with_web().await;
    let unsigned = Browser::new(&server).get("/web/settings").await;
    assert_eq!(unsigned.status, StatusCode::SEE_OTHER);
    assert_eq!(unsigned.header("location"), "/web/login?next=%2Fweb%2Fsettings");

    // No permission is asked: the browser keeps the choices.
    let (bare, _) = own(&server, "bare", "Everyone", &[]).await;
    let page = bare.get("/web/settings").await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(is_page(&page));
    let text = page.text();
    assert!(
        text.contains(r#"data-section="settings" aria-current="page""#),
        "{text}"
    );
    assert_eq!(text.matches("data-accent=\"#").count(), 8);
    for setting in [
        "previewWidth",
        "previewTitleLines",
        "previewChapterCount",
        "previewTitleOverCover",
        "sharedFilters",
    ] {
        assert!(text.contains(&format!(r#"data-setting="{setting}""#)), "{setting}");
    }
    // The policy lets no `style` attribute through.
    assert!(!text.contains("style=\""));
}

#[tokio::test]
async fn the_account_tab_changes_the_password_and_keeps_this_browser_signed_in() {
    const NEW: &str = "Another-horse-2";
    const TAB: &str = "/web/settings?tab=account";
    let server = Server::with_web().await;
    let browser = signed_in_with(&server, PASSWORD).await;
    let other = signed_in_with(&server, PASSWORD).await;

    let settings = browser.get("/web/settings").await.text();
    assert!(settings.contains(&format!(r#"href="{TAB}""#)), "{settings}");
    let tab = browser.get(TAB).await;
    assert_eq!(tab.status, StatusCode::OK);
    let text = tab.text();
    assert!(text.contains("data-password-form") && !text.contains("data-appearance"));
    assert!(!text.contains("Password changed."));

    let change = async |current: &str, password: &str, confirmation: &str| {
        let fields = [
            ("current", current),
            ("password", password),
            ("confirmation", confirmation),
        ];
        browser.post(TAB, &fields).await
    };
    let before = browser.cookie();
    for (fields, status, message) in [
        (
            (PASSWORD, NEW, "Another-horse-3"),
            StatusCode::BAD_REQUEST,
            r#"<p class="error" role="alert">The passwords do not match."#,
        ),
        (
            (PASSWORD, "short", "short"),
            StatusCode::BAD_REQUEST,
            "The new password does not meet the rules.",
        ),
        (("wrong", NEW, NEW), StatusCode::UNAUTHORIZED, "Wrong current password."),
    ] {
        let refused = change(fields.0, fields.1, fields.2).await;
        assert_eq!(refused.status, status, "{message}");
        assert!(is_page(&refused));
        assert!(refused.text().contains(message), "{}", refused.text());
    }
    assert_eq!(browser.cookie(), before);
    assert_eq!(other.get("/web").await.status, StatusCode::OK, "nothing changed yet");

    let changed = change(PASSWORD, NEW, NEW).await;
    assert_eq!(changed.status, StatusCode::SEE_OTHER, "{}", changed.text());
    assert_ne!(browser.cookie(), before);
    let after = browser.get(&changed.header("location")).await;
    assert_eq!(after.status, StatusCode::OK);
    assert!(after.text().contains("Password changed."));
    assert_ended(&other).await;
    signed_in_with(&server, NEW).await;
}

#[tokio::test]
async fn guessing_the_current_password_on_the_account_tab_is_locked_out() {
    let server = Server::with_web().await;
    let browser = signed_in_with(&server, PASSWORD).await;
    let fields = [
        ("current", "wrong"),
        ("password", "Another-horse-2"),
        ("confirmation", "Another-horse-2"),
    ];
    for _ in 0..6 {
        let refused = browser.post("/web/settings?tab=account", &fields).await;
        assert_eq!(refused.status, StatusCode::UNAUTHORIZED);
    }
    let locked = browser.post("/web/settings?tab=account", &fields).await;
    assert_eq!(locked.status, StatusCode::TOO_MANY_REQUESTS);
    assert!(!locked.header("retry-after").is_empty());
    assert!(locked.text().contains("Too many attempts. Try again later."));
}

/// The user read the chapter last this many minutes ago.
async fn add_history(server: &Server, user: i64, chapter: i64, minutes_ago: i64) {
    server
        .insert_returning_id(move |c| {
            diesel::insert_into(history::table)
                .values((
                    history::chapter_id.eq(chapter),
                    history::user_id.eq(user),
                    history::date.eq(Utc::now() - Duration::minutes(minutes_ago)),
                    history::seconds.eq(60),
                    history::listed.eq(true),
                ))
                .execute(c)?;
            Ok(0)
        })
        .await;
}

#[tokio::test]
async fn the_history_lists_the_series_read_last_and_forgets_them_when_asked() {
    let server = Server::with_web().await;
    let (browser, user) = writer(&server, "ada", "Teen").await;
    let (other, other_user) = writer(&server, "bob", "Adult").await;
    let hidden = server.add_serie("Hidden", Some("Adult")).await;
    let hidden = server.add_pages(hidden, 1, 1).await;
    add_history(&server, user, hidden, 1).await;
    let mut series = Vec::new();
    for index in 0..60 {
        let serie = server.add_serie(&format!("S{index:02}"), None).await;
        let chapter = server.add_pages(serie, 4, 1).await;
        // A day and a half between two of them.
        add_history(&server, user, chapter, 10 + index * 36 * 60).await;
        series.push((serie, chapter));
    }
    add_history(&server, other_user, series[0].1, 5).await;

    let text = browser.get("/web/history").await.text();
    assert!(text.contains(r#"data-section="history" aria-current="page""#), "{text}");
    let shown = titles(&text);
    assert_eq!((shown.len(), shown[0].as_str(), shown[49].as_str()), (50, "S00", "S49"));
    assert!(text.contains(&format!(r#"href="/web/chapters/{}""#, series[0].1)) && text.contains("Chapter 4"));
    assert_eq!(text.matches(r#"<h2 class="day">"#).count(), 50, "a day each");
    assert!(!text.contains("Hidden"));

    // The older ones alone, when they are added to the page.
    let older = text
        .split(r#"hx-get=""#)
        .nth(1)
        .unwrap()
        .split('"')
        .next()
        .unwrap()
        .to_owned();
    let rest = browser
        .get_with(&older, &[("hx-request", "true"), ("hx-target", "older")])
        .await
        .text();
    assert!(!rest.contains("<html") && !rest.contains("<header"), "{rest}");
    assert_eq!((titles(&rest).len(), titles(&rest)[0].as_str()), (10, "S50"));
    assert!(!rest.contains("Show older"));

    // One removed: the page comes back as far as it was shown, all of it here.
    let until = |page: &str| {
        let value = page.split(r#"name="until" value=""#).nth(1).unwrap();
        value.split('"').next().unwrap().to_owned()
    };
    let removed = browser
        .post(
            &format!("/web/history/{}/remove", series[1].0),
            &[("until", &until(&text)), ("until", &until(&rest))],
        )
        .await;
    assert_eq!(removed.status, StatusCode::OK);
    let left = titles(&removed.text());
    assert_eq!(left.len(), 59);
    assert!(!left.contains(&"S01".to_owned()));
    // The time spent is kept.
    assert_eq!(history_seconds(&server, user, series[1].1).await, Some(60));

    let cleared = browser.post("/web/history/clear", &[]).await.text();
    assert!(
        cleared.contains("Nothing read yet.") && !cleared.contains("Clear history"),
        "{cleared}"
    );
    assert_eq!(titles(&other.get("/web/history").await.text()), ["S00"], "theirs stays");
}

#[tokio::test]
async fn the_history_needs_the_permissions_of_the_api() {
    let server = Server::with_web().await;
    let serie = server.add_serie("Moon", None).await;
    let chapter = server.add_pages(serie, 1, 1).await;
    let (blind, _) = own(
        &server,
        "blind",
        "Adult",
        &[Permission::ReadSeries, Permission::ReadChapters],
    )
    .await;
    assert_eq!(blind.get("/web/history").await.status, StatusCode::FORBIDDEN);
    assert!(!blind.get("/web").await.text().contains(r#"href="/web/history""#));
    // Read, not written: nothing to remove with.
    let (reader, user) = reader(&server, "ada", "Adult").await;
    add_history(&server, user, chapter, 1).await;
    let text = reader.get("/web/history").await.text();
    assert_eq!(titles(&text), ["Moon"]);
    assert!(!text.contains("hx-post="), "{text}");
    for path in [format!("/web/history/{serie}/remove"), "/web/history/clear".to_owned()] {
        assert_eq!(reader.post(&path, &[]).await.status, StatusCode::FORBIDDEN, "{path}");
    }
    assert_eq!(titles(&reader.get("/web/history").await.text()), ["Moon"]);
}

#[tokio::test]
async fn the_tags_page_lists_the_tags_searched_and_sorted_with_their_series() {
    let server = Server::with_web().await;
    let moon = server.add_serie("Moon", None).await;
    let sun = server.add_serie("Sun", None).await;
    let hidden = server.add_serie("Hidden", Some("Adult")).await;
    let space = server.add_tag("Space <3", &[moon]).await;
    let action = server.add_tag("action", &[moon, sun, hidden]).await;
    server.add_tag("Unused", &[]).await;
    let (browser, _) = reader(&server, "ada", "Teen").await;
    let names = |page: &str| -> Vec<String> {
        page.split(r#"<span class="tag-name">"#)
            .skip(1)
            .map(|part| part.split("</span>").next().unwrap().to_owned())
            .collect()
    };

    let text = browser.get("/web/tags").await.text();
    assert!(text.contains(r#"data-section="tags" aria-current="page""#), "{text}");
    assert!(text.contains("<h1>Tags (3)</h1>"));
    assert_eq!(names(&text), ["action", "Space &#60;3", "Unused"]);
    let card = |tag: i64| {
        let start = format!(r#"<a class="tag-card" href="/web/series?tag={tag}">"#);
        text.split(&start).nth(1).unwrap().split("</a>").next().unwrap()
    };
    assert!(card(action).contains("2 series"), "the hidden serie is not counted");
    assert!(card(space).contains("1 series") && card(space).contains(r##"fill="#000000""##));
    assert_eq!(
        text.matches(r#"<a class="tag-card""#).count(),
        2,
        "nothing to open for the unused one"
    );

    let sorted = browser.get("/web/tags?sort=series").await.text();
    assert_eq!(names(&sorted), ["action", "Space &#60;3", "Unused"]);
    server.add_tag("Zoo", &[moon, sun]).await;
    let chosen = browser.get("/web/tags?sort=series").await.text();
    assert!(!chosen.contains("<select"), "{chosen}");
    assert!(chosen.contains(r#"name="sort" value="series" checked>"#));
    let sorted = browser.get("/web/tags?sort=series").await.text();
    assert_eq!(names(&sorted), ["action", "Zoo", "Space &#60;3", "Unused"]);
    // Searched, the cards come alone.
    let found = browser
        .get_with("/web/tags?q=SPA", &[("hx-request", "true"), ("hx-target", "results")])
        .await
        .text();
    assert!(!found.contains("<form"), "{found}");
    assert_eq!(names(&found), ["Space &#60;3"]);
    assert!(browser.get("/web/tags?q=nope").await.text().contains("No tags found."));

    let (blind, _) = own(&server, "blind", "Adult", &[Permission::ReadSeries]).await;
    assert_eq!(blind.get("/web/tags").await.status, StatusCode::FORBIDDEN);
    // Without the series, neither how many there are nor a way to them.
    let (tagger, _) = own(&server, "tagger", "Adult", &[Permission::ReadTags]).await;
    let text = tagger.get("/web/tags").await.text();
    assert_eq!(names(&text).len(), 4);
    assert!(
        !text.contains("card-meta") && !text.contains("/web/series?tag="),
        "{text}"
    );
}

#[tokio::test]
async fn the_people_have_a_page_each_with_their_series_by_role() {
    let server = Server::with_web().await;
    let moon = server.add_serie("Moon", None).await;
    let sun = server.add_serie("Sun", None).await;
    let hidden = server.add_serie("Hidden", Some("Adult")).await;
    let (author, countess) = server
        .add_credit("Lovelace", "Countess", "author", &[sun, moon, hidden])
        .await;
    let (_, idle) = server.add_credit("Byron", "", "author", &[]).await;
    let artist = server
        .insert_returning_id(move |c| {
            use manax_server::schema::{person_roles, serie_persons};
            let role = diesel::insert_into(person_roles::table)
                .values(person_roles::name.eq("Inker"))
                .returning(person_roles::id)
                .get_result::<i64>(c)?;
            diesel::insert_into(serie_persons::table)
                .values((
                    serie_persons::serie_id.eq(sun),
                    serie_persons::person_id.eq(countess),
                    serie_persons::person_role_id.eq(role),
                ))
                .execute(c)?;
            Ok(role)
        })
        .await;
    let (browser, _) = reader(&server, "ada", "Teen").await;

    let text = browser.get("/web/persons").await.text();
    assert!(text.contains(r#"data-section="persons" aria-current="page""#), "{text}");
    assert!(text.contains("<h1>People (2)</h1>"));
    assert_eq!(titles(&text), ["Ada Byron", "Countess"]);
    assert!(text.contains(&format!(r#"href="/web/persons/{countess}""#)));

    let path = format!("/web/persons/{countess}");
    let text = browser.get(&path).await.text();
    assert!(text.contains(r#"data-section="persons" aria-current="page""#));
    assert!(
        text.contains("<h1>Countess</h1>") && text.contains("No description."),
        "{text}"
    );
    assert_eq!(titles(&text), ["Moon", "Sun"], "by title, without the hidden one");
    assert!(text.contains(&format!(r#"href="{path}" aria-current="page">All roles"#)));
    assert!(text.contains(&format!(r#"href="{path}?role={author}""#)));
    let inked = browser.get(&format!("{path}?role={artist}")).await.text();
    assert_eq!(titles(&inked), ["Sun"]);
    assert!(inked.contains(&format!(r#"href="{path}?role={artist}" aria-current="page">Inker"#)));
    // A role they do not have filters nothing.
    assert_eq!(titles(&browser.get(&format!("{path}?role=9999")).await.text()).len(), 2);
    let text = browser.get(&format!("/web/persons/{idle}")).await.text();
    assert!(text.contains("No related series.") && !text.contains("All roles"));
    assert_eq!(browser.get("/web/persons/9999").await.status, StatusCode::NOT_FOUND);

    // The poster, with the cookie; without one, a bare refusal.
    let poster = format!("{path}/poster");
    let missing = browser.get(&poster).await;
    assert_eq!((missing.status, missing.body.len()), (StatusCode::NOT_FOUND, 0));
    let folder = server.state.config.data_dir.join("persons");
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(folder.join(countess.to_string()), png(15, 20)).unwrap();
    let found = browser.get(&poster).await;
    assert_eq!(found.status, StatusCode::OK);
    assert_eq!(found.header("content-type"), "image/png");
    assert_eq!(found.header("cache-control"), "private, no-cache");

    // Without the series, none is named, nor what they did.
    let (blind, _) = own(&server, "blind", "Adult", &[Permission::ReadPersons]).await;
    let text = blind.get(&path).await.text();
    assert!(text.contains("<h1>Countess</h1>"));
    assert!(
        titles(&text).is_empty() && !text.contains("Inker") && !text.contains("Related series"),
        "{text}"
    );
    let (bare, _) = own(&server, "bare", "Adult", &[Permission::ReadSeries]).await;
    for path in ["/web/persons", path.as_str(), poster.as_str()] {
        assert_eq!(bare.get(path).await.status, StatusCode::FORBIDDEN, "{path}");
    }
    set_feature(&server, FeatureType::Persons, false);
    assert_eq!(browser.get("/web/persons").await.status, StatusCode::FORBIDDEN);
    assert!(!browser.get("/web").await.text().contains(r#"href="/web/persons""#));
}

#[tokio::test]
async fn the_people_of_the_newly_added_series_lead_to_their_page() {
    let server = Server::with_web().await;
    let serie = server.add_serie("Moon", None).await;
    let (author, countess) = server.add_credit("Lovelace", "Countess", "author", &[serie]).await;
    let (_, byron) = server.add_credit("Byron", "", "author", &[serie]).await;
    // A second role names them once.
    server
        .insert_returning_id(move |c| {
            use manax_server::schema::{person_roles, serie_persons};
            let other: i64 = person_roles::table
                .filter(person_roles::id.ne(author))
                .select(person_roles::id)
                .first(c)?;
            diesel::insert_into(serie_persons::table)
                .values((
                    serie_persons::serie_id.eq(serie),
                    serie_persons::person_id.eq(countess),
                    serie_persons::person_role_id.eq(other),
                ))
                .execute(c)?;
            Ok(0)
        })
        .await;
    let (browser, _) = reader(&server, "ada", "Adult").await;
    let line = |page: &str| {
        let line = page.split(r#"<p class="slide-persons">"#).nth(1).unwrap();
        line.split("</p>").next().unwrap().to_owned()
    };
    assert_eq!(
        line(&sections(&browser).await),
        format!(r#"<a href="/web/persons/{countess}">Countess</a>, <a href="/web/persons/{byron}">Ada Byron</a>"#)
    );
    let (bare, _) = own(&server, "bare", "Adult", &[Permission::ReadSeries]).await;
    assert_eq!(line(&sections(&bare).await), "");
}

#[tokio::test]
async fn the_chapters_come_newest_first_unless_the_user_chose_otherwise() {
    let server = Server::with_web().await;
    let (browser, _) = own(
        &server,
        "ada",
        "Adult",
        &[
            Permission::ReadSeries,
            Permission::ReadChapters,
            Permission::ReadChapterRead,
            Permission::WriteChapterRead,
            Permission::ReadVolumes,
        ],
    )
    .await;
    let serie = server.add_serie("Moon", None).await;
    let first = server.add_pages(serie, 1, 1).await;
    for number in 2..=4 {
        server.add_pages(serie, number, 1).await;
    }
    server
        .insert_returning_id(move |c| {
            diesel::insert_into(volumes::table)
                .values((
                    volumes::serie_id.eq(serie),
                    volumes::start_index.eq(1),
                    volumes::end_index.eq(2),
                    volumes::title.eq("Book one"),
                ))
                .returning(volumes::id)
                .get_result(c)
        })
        .await;
    let numbers = |page: &str| -> Vec<String> {
        page.split(r#"<span class="chapter-number">Ch. "#)
            .skip(1)
            .map(|part| part.split("</span>").next().unwrap().to_owned())
            .collect()
    };
    let path = format!("/web/series/{serie}");
    let page = browser.get(&path).await.text();
    assert_eq!(numbers(&page), ["4", "3", "2", "1"]);
    assert!(
        page.find("No volume").unwrap() < page.find("Book one").unwrap(),
        "the volumes too"
    );
    assert!(page.contains("Start · Ch. 1"), "read from the first all the same");
    let settings = browser.get("/web/settings").await.text();
    assert!(settings.contains(r#"value="newest" aria-current="true""#), "{settings}");

    let chosen = browser
        .post("/web/settings/chapter-order", &[("order", "oldest")])
        .await;
    assert_eq!(
        (chosen.status, chosen.header("location").as_str()),
        (StatusCode::SEE_OTHER, "/web/settings")
    );
    let cookie = chosen.header("set-cookie");
    assert!(
        cookie.starts_with("manax_web_chapter_order=oldest; ") && cookie.contains("Path=/web"),
        "{cookie}"
    );
    let cookies = format!(
        "manax_web_session={}; manax_web_chapter_order=oldest",
        browser.cookie().unwrap()
    );
    let nobody = Browser::new(&server);
    let oldest = [("cookie", cookies.as_str())];
    let page = nobody.get_with(&path, &oldest).await.text();
    assert_eq!(numbers(&page), ["1", "2", "3", "4"]);
    let settings = nobody.get_with("/web/settings", &oldest).await.text();
    assert!(settings.contains(r#"value="oldest" aria-current="true""#), "{settings}");
    // What a mark swaps in place keeps the order.
    let origin = format!("http://{WEB_HOST}");
    let headers = [("cookie", cookies.as_str()), ("origin", origin.as_str())];
    let mark = format!("/web/chapters/{first}/mark-read");
    assert_eq!(
        numbers(&nobody.post_with(&mark, &[], &headers).await.text()),
        ["1", "2", "3", "4"]
    );
    assert_eq!(numbers(&browser.post(&mark, &[]).await.text()), ["4", "3", "2", "1"]);

    let unknown = browser
        .post("/web/settings/chapter-order", &[("order", "random")])
        .await;
    assert_eq!(unknown.status, StatusCode::BAD_REQUEST);
    assert!(!unknown.headers.contains_key("set-cookie"));
}

#[tokio::test]
async fn selected_series_are_marked_categorized_and_ranked() {
    let server = Server::with_web().await;
    set_feature(&server, FeatureType::UserCategories, true);
    set_feature(&server, FeatureType::Ranks, true);
    let permissions = [
        Permission::ReadSeries,
        Permission::ReadRanks,
        Permission::SetMyRank,
        Permission::ReadMyCategories,
        Permission::WriteMyCategories,
        Permission::WriteChapterRead,
    ];
    let (browser, user) = own(&server, "kid", "Everyone", &permissions).await;
    let first = server.add_serie("First", Some("Everyone")).await;
    let second = server.add_serie("Second", Some("Everyone")).await;
    let adult = server.add_serie("Adult only", Some("Adult")).await;
    let chapter = server.add_pages(first, 1, 2).await;
    add_category(&server, user, "Later", 1, &[first]).await;

    for path in ["/web/series", "/web/categories"] {
        let page = browser.get(path).await.text();
        assert!(page.contains("data-select-start"), "{path}");
        assert!(page.contains(&format!(r#"data-serie="{first}""#)), "{path}");
        assert!(page.contains("Later</label>"), "{path}");
        assert!(!page.contains("<select"), "{path}");
        // The best rank is the one chosen at first.
        assert!(page.contains("<span data-shown>SSS</span>"), "{path}");
        assert!(page.contains(r#"name="rank" value="">No rank</label>"#), "{path}");
    }
    let ids: Vec<i64> = browser.get("/web/series/ids?q=fir").await.json();
    assert_eq!(ids, [first]);
    let ids: Vec<i64> = browser.get("/web/series/ids?sort=name").await.json();
    assert_eq!(ids, [first, second]);

    let (serie, hidden) = (first.to_string(), adult.to_string());
    let both = [("serie", serie.as_str()), ("serie", hidden.as_str())];
    let answer = browser
        .post("/web/series/batch/read", &[both[0], both[1], ("read", "true")])
        .await;
    assert_eq!(answer.json::<Value>(), json!({"failed": 1}));
    assert_eq!(server.stored_read(chapter, user).await.unwrap().0, 1);
    browser
        .post("/web/series/batch/read", &[both[0], ("read", "false")])
        .await;
    assert_eq!(server.stored_read(chapter, user).await, None);

    let category = server
        .insert_returning_id(|c| {
            user_categories::table
                .filter(user_categories::name.eq("Later"))
                .select(user_categories::id)
                .first(c)
        })
        .await
        .to_string();
    let second = second.to_string();
    let answer = browser
        .post(
            "/web/series/batch/categories",
            &[("serie", &second), ("add", &category)],
        )
        .await;
    assert_eq!(answer.json::<Value>(), json!({"failed": 0}));
    assert!(
        browser
            .get("/web/categories")
            .await
            .text()
            .contains(&format!(r#"data-serie="{second}""#))
    );

    let best = rank(&server, "S").await.to_string();
    let answer = browser
        .post("/web/series/batch/rank", &[("serie", &serie), ("rank", &best)])
        .await;
    assert_eq!(answer.json::<Value>(), json!({"failed": 0}));
    let under_best = async || {
        let rows = tiers(&browser.get("/web/ranks").await.text());
        rows.into_iter().find(|(name, _)| name == "S").unwrap().1
    };
    assert_eq!(under_best().await, ["First"]);
    browser
        .post("/web/series/batch/rank", &[("serie", &serie), ("rank", "")])
        .await;
    assert!(under_best().await.is_empty());
}

#[tokio::test]
async fn a_category_is_created_and_filled_from_the_serie_page_and_the_selection() {
    let server = Server::with_web().await;
    set_feature(&server, FeatureType::UserCategories, true);
    let permissions = [
        Permission::ReadSeries,
        Permission::ReadMyCategories,
        Permission::WriteMyCategories,
    ];
    let (browser, _) = own(&server, "kid", "Everyone", &permissions).await;
    let serie = server.add_serie("First", Some("Everyone")).await.to_string();
    let page = format!("/web/series/{serie}");

    // Both are offered before the user has any category.
    let shown = browser.get(&page).await.text();
    assert!(shown.contains("data-serie-categories-open"));
    assert!(shown.contains("You have no categories yet."));
    assert!(shown.contains("data-new-category"));
    let list = browser.get("/web/series").await.text();
    assert!(list.contains(r#"data-open="categories""#));
    assert!(list.contains("data-new-category"));

    let new = [("serie", serie.as_str()), ("new", " Later ")];
    let answer = browser.post("/web/series/batch/categories", &new).await;
    assert_eq!(answer.json::<Value>(), json!({"failed": 0}));
    let shown = browser.get(&page).await.text();
    assert!(shown.contains(" checked>Later</label>"), "{shown}");

    let answer = browser.post("/web/series/batch/categories", &new).await;
    assert_eq!(answer.status, StatusCode::CONFLICT);
    let long = "a".repeat(51);
    let answer = browser
        .post("/web/series/batch/categories", &[("serie", &serie), ("new", &long)])
        .await;
    assert_eq!(answer.status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn categories_are_not_offered_without_the_permission_to_change_them() {
    let server = Server::with_web().await;
    set_feature(&server, FeatureType::UserCategories, true);
    let permissions = [Permission::ReadSeries, Permission::ReadMyCategories];
    let (browser, _) = own(&server, "kid", "Everyone", &permissions).await;
    let serie = server.add_serie("First", Some("Everyone")).await.to_string();

    let page = browser.get(&format!("/web/series/{serie}")).await.text();
    assert!(!page.contains("data-serie-categories"));
    let answer = browser
        .post("/web/series/batch/categories", &[("serie", &serie), ("new", "Later")])
        .await;
    assert_eq!(answer.status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn selecting_is_offered_only_for_what_the_user_may_change() {
    let server = Server::with_web().await;
    let serie = server.add_serie("Serie", None).await.to_string();
    let browser = Browser::new(&server);
    browser.sign_in("reader", PASSWORD).await;
    assert!(!browser.get("/web/series").await.text().contains("data-select-start"));
    let answer = browser
        .post("/web/series/batch/read", &[("serie", &serie), ("read", "true")])
        .await;
    assert_eq!(answer.status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn special_chapters_are_listed_read_and_named_by_their_title() {
    let server = Server::with_web().await;
    server.set_specials(true);
    let owner = server.sign_in("owner", PASSWORD).await.access_token;
    let permissions = [
        &WRITER_PERMISSIONS[..],
        &[Permission::ReadAllIssues, Permission::WriteIssues],
    ]
    .concat();
    let (browser, _) = own(&server, "ada", "Everyone", &permissions).await;
    set_feature(&server, FeatureType::ReportedIssues, true);
    let serie = server.add_serie("Moon", None).await;
    let one = server.add_pages(serie, 1, 3).await;
    let two = server.add_pages(serie, 2, 3).await;
    let bonus = server.add_special(&owner, serie, Some(1), "Beach <day>").await;

    let marked = browser.post(&format!("/web/chapters/{one}/mark-read"), &[]).await;
    assert_eq!(marked.status, StatusCode::OK);
    let page = browser.get(&format!("/web/series/{serie}")).await.text();
    let place = |id: i64| {
        page.find(&format!(r#"class="chapter-name" href="/web/chapters/{id}""#))
            .unwrap()
    };
    // The newest first.
    assert!(place(two) < place(bonus) && place(bonus) < place(one));
    assert!(page.contains("Continue · Beach &#60;day&#62;"), "{page}");
    assert!(page.contains(r#"<span class="chapter-number">Special</span> <span class="chapter-title">Beach"#));
    assert!(page.contains(&format!("/web/chapters/{one}/report")));
    assert!(!page.contains(&format!("/web/chapters/{bonus}/report")));

    let reader = browser.get(&format!("/web/chapters/{bonus}")).await.text();
    assert!(reader.contains("Moon — Beach &#60;day&#62;</h1>"), "{reader}");
    assert!(reader.contains(&format!(r#"data-next href="/web/chapters/{two}""#)));
    assert!(reader.contains(&format!(r#"data-previous href="/web/chapters/{one}""#)));
    let report = [("page", "1"), ("seconds", "5")];
    let told = browser.post(&format!("/web/chapters/{bonus}/progress"), &report).await;
    assert_eq!(told.status, StatusCode::NO_CONTENT);
    let home = sections(&browser).await;
    assert!(home.contains("Beach &#60;day&#62; · p. 2 / 3"), "{home}");
    let history = browser.get("/web/history").await.text();
    assert!(
        history.contains(r#"<span class="card-meta">Beach &#60;day&#62;</span>"#),
        "{history}"
    );

    server.set_specials(false);
    let page = browser.get(&format!("/web/series/{serie}")).await.text();
    assert!(!page.contains("Beach") && page.contains("Continue · Ch. 2"));
    let reader = browser.get(&format!("/web/chapters/{bonus}")).await;
    assert_eq!(reader.status, StatusCode::NOT_FOUND);
}
