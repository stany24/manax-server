//! What a web request tells before its handler: the language, whether the answer is a fragment, how the client
//! reached the server (for the cookie's `Secure` and the CSRF check), and the cookie.

use std::net::{IpAddr, SocketAddr};

use axum::extract::{ConnectInfo, FromRequestParts};
use axum::http::header::{ACCEPT_LANGUAGE, COOKIE, HOST, ORIGIN, REFERER};
use axum::http::request::Parts;
use axum::http::{HeaderMap, StatusCode};

use super::lang::Lang;
use crate::address::{Network, is_proxy};
use crate::state::AppState;

pub const COOKIE_NAME: &str = "manax_web_session";
/// The code of the language the user chose.
pub const LANGUAGE_COOKIE: &str = "manax_web_language";
/// `oldest` when the user chose the chapters oldest first.
pub const CHAPTER_ORDER_COOKIE: &str = "manax_web_chapter_order";
pub const OLDEST_FIRST: &str = "oldest";
/// The value of the maximum age rating the user chose for the home page.
pub const MAX_AGE_RATING_COOKIE: &str = "manax_web_max_age_rating";

const FORWARDED_HOST: &str = "x-forwarded-host";
const FORWARDED_PROTO: &str = "x-forwarded-proto";
const HX_REQUEST: &str = "hx-request";
const HX_TARGET: &str = "hx-target";
const HX_HISTORY_RESTORE: &str = "hx-history-restore-request";

/// The cards on the page `live.js` asks for again: its answer has as many, or those of the pages loaded since would go
/// and come back at each refresh.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OnScreen(usize);

impl OnScreen {
    /// The most a refresh gives back; the rest is loaded again as the list is scrolled.
    const MOST: usize = 2400;

    /// None on screen when the header is no number.
    fn of(header: &str) -> Self {
        Self(header.parse().unwrap_or(0).min(Self::MOST))
    }

    /// How many pages of `size` hold them, at least one.
    pub fn pages(self, size: usize) -> usize {
        self.0.div_ceil(size).max(1)
    }
}

/// How a request came in.
#[derive(Debug, Clone)]
pub struct Ctx {
    pub lang: Lang,
    /// Whether the serie page lists the last chapter first, as the client does by default.
    pub newest_first: bool,
    /// The maximum age rating of the home page, when one was chosen.
    pub max_age_rating: Option<i64>,
    /// An htmx request that wants the content alone. A history restore wants the whole page: the cache is off, so
    /// going back never shows a bare fragment.
    pub fragment: bool,
    /// The `id` of the element an htmx request swaps into, when it has one: a page asks for less than the whole
    /// content when it is swapping into one of its own parts.
    pub target: Option<String>,
    /// Set when `live.js` asks for the page on screen again, to swap it in place.
    pub live: Option<OnScreen>,
    /// Whether the client reached the server over HTTPS, as told by a trusted proxy.
    pub secure: bool,
    /// The host the client used, as told by a trusted proxy or the `Host` header.
    pub host: Option<String>,
    /// The path asked for: the layout marks its page in the navigation.
    pub path: String,
}

impl Ctx {
    pub fn of(peer: IpAddr, path: &str, headers: &HeaderMap, trusted: &[Network]) -> Self {
        let proxied = is_proxy(peer, trusted);
        let forwarded = |name: &str| proxied.then(|| last_hop(headers, name)).flatten();
        Self {
            lang: cookie(headers, LANGUAGE_COOKIE)
                .and_then(Lang::of_code)
                .unwrap_or_else(|| Lang::negotiate(header(headers, ACCEPT_LANGUAGE.as_str()))),
            newest_first: cookie(headers, CHAPTER_ORDER_COOKIE) != Some(OLDEST_FIRST),
            max_age_rating: cookie(headers, MAX_AGE_RATING_COOKIE).and_then(|value| value.parse().ok()),
            fragment: header(headers, HX_REQUEST) == Some("true") && header(headers, HX_HISTORY_RESTORE).is_none(),
            target: header(headers, HX_TARGET).map(str::to_owned),
            live: header(headers, "x-live").map(OnScreen::of),
            secure: forwarded(FORWARDED_PROTO).is_some_and(|proto| proto.eq_ignore_ascii_case("https")),
            host: forwarded(FORWARDED_HOST)
                .or_else(|| header(headers, HOST.as_str()).map(str::to_owned))
                .map(|host| host.to_ascii_lowercase()),
            path: path.to_owned(),
        }
    }

    /// Whether a request that changes something comes from a page of this server: its `Origin`, or else its
    /// `Referer`, names the host the client used. Neither: refused.
    pub fn same_origin(&self, headers: &HeaderMap) -> bool {
        let named = match header(headers, ORIGIN.as_str()) {
            Some(origin) => origin,
            None => match header(headers, REFERER.as_str()) {
                Some(referer) => referer,
                None => return false,
            },
        };
        let Some(host) = self.host.as_deref() else {
            return false;
        };
        authority(named).is_some_and(|authority| authority.eq_ignore_ascii_case(host))
    }
}

/// As the guard read it.
impl FromRequestParts<AppState> for Ctx {
    type Rejection = StatusCode;

    async fn from_request_parts(parts: &mut Parts, _: &AppState) -> Result<Self, Self::Rejection> {
        parts.extensions.get().cloned().ok_or(StatusCode::INTERNAL_SERVER_ERROR)
    }
}

/// The address of the peer; none that counts as a proxy when there is none to read.
pub async fn peer(parts: &mut Parts) -> IpAddr {
    match ConnectInfo::<SocketAddr>::from_request_parts(parts, &()).await {
        Ok(ConnectInfo(peer)) => peer.ip(),
        Err(_) => IpAddr::from([0, 0, 0, 0]),
    }
}

fn header<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name).and_then(|value| value.to_str().ok())
}

/// The last hop of a forwarded header: the one the trusted proxy added.
fn last_hop(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get_all(name)
        .iter()
        .next_back()
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.rsplit(',').next())
        .map(|hop| hop.trim().to_owned())
        .filter(|hop| !hop.is_empty())
}

/// The host (and port) of an `Origin` or a `Referer`; `null` and anything but http(s) have none.
fn authority(url: &str) -> Option<&str> {
    let rest = url.strip_prefix("https://").or_else(|| url.strip_prefix("http://"))?;
    let authority = rest.split(['/', '?', '#']).next()?;
    // A `user@` part is no host.
    (!authority.is_empty() && !authority.contains('@')).then_some(authority)
}

/// The path of a `Referer`, with its query.
pub fn path_of(url: &str) -> Option<&str> {
    let (_, rest) = url.split_once("://")?;
    let path = &rest[rest.find('/')?..];
    path.split('#').next()
}

/// The value of the session cookie, if sent.
pub fn session_cookie(headers: &HeaderMap) -> Option<String> {
    cookie(headers, COOKIE_NAME).map(str::to_owned)
}

/// The value of a cookie, if sent and not empty.
fn cookie<'a>(headers: &'a HeaderMap, wanted: &str) -> Option<&'a str> {
    headers
        .get_all(COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(';'))
        .filter_map(|pair| pair.trim().split_once('='))
        .find_map(|(name, value)| (name == wanted).then_some(value))
        .filter(|value| !value.is_empty())
}

#[cfg(test)]
mod tests {
    use axum::http::HeaderValue;

    use super::*;

    fn headers(pairs: &[(&'static str, &str)]) -> HeaderMap {
        let mut headers = HeaderMap::new();
        for (name, value) in pairs {
            headers.append(*name, HeaderValue::from_str(value).unwrap());
        }
        headers
    }

    const LOCAL: IpAddr = IpAddr::V4(std::net::Ipv4Addr::LOCALHOST);
    const OUTSIDE: IpAddr = IpAddr::V4(std::net::Ipv4Addr::new(8, 8, 8, 8));

    #[test]
    fn origin_or_referer_must_name_the_host() {
        let ctx = Ctx::of(OUTSIDE, "/web", &headers(&[("host", "Manax.test:5246")]), &[]);
        assert!(ctx.same_origin(&headers(&[("origin", "http://manax.test:5246")])));
        assert!(ctx.same_origin(&headers(&[("referer", "http://manax.test:5246/web/login?x=1")])));
        assert!(!ctx.same_origin(&headers(&[("origin", "http://evil.test")])));
        assert!(!ctx.same_origin(&headers(&[("origin", "null")])));
        assert!(!ctx.same_origin(&headers(&[("origin", "http://manax.test:5246@evil.test")])));
        assert!(!ctx.same_origin(&headers(&[("origin", "http://manax.test:5247")])));
        assert!(!ctx.same_origin(&HeaderMap::new()));
        // A wrong Origin is not saved by a right Referer.
        let both = headers(&[
            ("origin", "http://evil.test"),
            ("referer", "http://manax.test:5246/web"),
        ]);
        assert!(!ctx.same_origin(&both));
    }

    #[test]
    fn forwarded_headers_count_from_trusted_proxies_only() {
        let forwarded = [
            ("host", "inner:5246"),
            ("x-forwarded-host", "manax.test"),
            ("x-forwarded-proto", "https"),
        ];
        let direct = Ctx::of(OUTSIDE, "/web", &headers(&forwarded), &[]);
        assert_eq!((direct.secure, direct.host.as_deref()), (false, Some("inner:5246")));
        let proxied = Ctx::of(LOCAL, "/web", &headers(&forwarded), &[]);
        assert_eq!((proxied.secure, proxied.host.as_deref()), (true, Some("manax.test")));
        let listed = Ctx::of(OUTSIDE, "/web", &headers(&forwarded), &["8.8.8.0/24".parse().unwrap()]);
        assert!(listed.secure);
        // Only the last hop is the proxy's.
        let chain = Ctx::of(LOCAL, "/web", &headers(&[("x-forwarded-proto", "https, http")]), &[]);
        assert!(!chain.secure);
    }

    #[test]
    fn a_fragment_is_an_htmx_request_that_is_not_a_history_restore() {
        let fragment = |pairs: &[(&'static str, &str)]| Ctx::of(OUTSIDE, "/web", &headers(pairs), &[]).fragment;
        assert!(!fragment(&[]));
        assert!(fragment(&[("hx-request", "true")]));
        assert!(!fragment(&[
            ("hx-request", "true"),
            ("hx-history-restore-request", "true")
        ]));
    }

    #[test]
    fn a_refresh_covers_the_pages_shown() {
        let pages = |shown: &str| {
            let live = Ctx::of(OUTSIDE, "/web", &headers(&[("x-live", shown)]), &[]).live;
            live.unwrap().pages(24)
        };
        assert_eq!(["0", "24", "25", "x"].map(pages), [1, 1, 2, 1]);
        assert_eq!(pages("1000000"), 100);
        assert_eq!(Ctx::of(OUTSIDE, "/web", &headers(&[]), &[]).live, None);
    }

    #[test]
    fn a_language_chosen_comes_before_accept_language() {
        let lang = |cookie: &str| {
            let sent = headers(&[("accept-language", "fr"), ("cookie", cookie)]);
            Ctx::of(OUTSIDE, "/web", &sent, &[]).lang.code()
        };
        assert_eq!(lang("a=b; manax_web_language=en"), "en");
        assert_eq!(lang("manax_web_language=xx"), "fr");
        assert_eq!(lang("a=b"), "fr");
    }

    #[test]
    fn the_path_of_a_referer_keeps_its_query() {
        assert_eq!(
            path_of("http://manax.test:5246/web/series?q=a#x"),
            Some("/web/series?q=a")
        );
        assert_eq!(path_of("http://manax.test"), None);
        assert_eq!(path_of("nothing"), None);
    }

    #[test]
    fn the_session_cookie_is_found_among_others() {
        assert_eq!(
            session_cookie(&headers(&[("cookie", "a=b; manax_web_session=tok; c=d")])),
            Some("tok".into())
        );
        assert_eq!(
            session_cookie(&headers(&[("cookie", "other_manax_web_session=tok")])),
            None
        );
        assert_eq!(session_cookie(&headers(&[("cookie", "manax_web_session=")])), None);
        assert_eq!(session_cookie(&HeaderMap::new()), None);
    }
}
