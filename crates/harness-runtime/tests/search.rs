use harness_runtime::search::{self, Hit, SearchConfig, check_query, render};
use std::sync::{Arc, Mutex};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
};

/// A Brave-compatible endpoint that records each request head and answers `body`.
async fn brave_server(status: u16, body: &'static str) -> (String, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = seen.clone();
    tokio::spawn(async move {
        loop {
            let (mut socket, _) = listener.accept().await.unwrap();
            let log = log.clone();
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                while !String::from_utf8_lossy(&buf).contains("\r\n\r\n") {
                    let n = socket.read(&mut chunk).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                }
                log.lock()
                    .unwrap()
                    .push(String::from_utf8_lossy(&buf).into_owned());
                let response = format!(
                    "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\
                     Connection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(response.as_bytes()).await;
            });
        }
    });
    (format!("http://127.0.0.1:{port}/res/v1/web/search"), seen)
}

const RESULTS: &str = r#"{"web":{"results":[
  {"title":"Rust <strong>async</strong> book","url":"https://rust-lang.github.io/async-book/","description":"Learn &amp; build","age":"2 days ago"},
  {"title":"Bad","url":"javascript:alert(1)","description":"x"},
  {"title":"Tokio","url":"https://tokio.rs/","description":"A runtime"}
]}}"#;

#[tokio::test]
async fn brave_sends_the_key_header_and_parses_results() {
    let (endpoint, seen) = brave_server(200, RESULTS).await;
    let hits = search::brave("test-key-123", Some(&endpoint), "rust async", 5)
        .await
        .unwrap();
    assert_eq!(
        hits,
        [
            Hit {
                title: "Rust async book".into(),
                url: "https://rust-lang.github.io/async-book/".into(),
                snippet: "Learn & build".into(),
                age: Some("2 days ago".into()),
            },
            Hit {
                title: "Tokio".into(),
                url: "https://tokio.rs/".into(),
                snippet: "A runtime".into(),
                age: None,
            },
        ],
        "non-http result URLs are dropped"
    );
    let head = seen.lock().unwrap()[0].to_ascii_lowercase();
    assert!(
        head.starts_with("get /res/v1/web/search?q=rust+async&count=5 "),
        "{head}"
    );
    assert!(
        head.contains("x-subscription-token: test-key-123"),
        "{head}"
    );
}

#[tokio::test]
async fn rejected_keys_and_rate_limits_are_explained() {
    let (endpoint, _) = brave_server(401, "{}").await;
    let error = search::brave("k", Some(&endpoint), "q", 3)
        .await
        .unwrap_err();
    assert!(error.contains("nova search set brave"), "{error}");
    let (endpoint, _) = brave_server(429, "{}").await;
    let error = search::brave("k", Some(&endpoint), "q", 3)
        .await
        .unwrap_err();
    assert!(error.contains("rate limit"), "{error}");
}

#[test]
fn queries_with_secrets_or_private_terms_are_refused() {
    harness_core::redaction::register_secret("sk-search-secret-0000");
    assert!(check_query("rust async runtimes", &[]).is_ok());
    assert!(check_query("", &[]).is_err());
    assert!(check_query(&"x".repeat(401), &[]).is_err());
    let error = check_query("why does sk-search-secret-0000 fail", &[]).unwrap_err();
    assert!(error.contains("secret"), "{error}");
    let private = vec!["Jane Q. Doe".to_owned(), "ab".to_owned()];
    let error = check_query("jobs for jane q. doe in Ottawa", &private).unwrap_err();
    assert!(error.contains("personal profile data"), "{error}");
    assert!(
        check_query("tabs vs spaces", &private).is_ok(),
        "terms shorter than 3 characters are ignored"
    );
}

#[test]
fn results_render_as_untrusted_numbered_leads() {
    let shown = render(
        "rust",
        &[Hit {
            title: "Rust".into(),
            url: "https://www.rust-lang.org/".into(),
            snippet: "A language".into(),
            age: None,
        }],
    );
    assert!(
        shown.starts_with(
            "<search-results query=\"rust\">\n1. Rust\n   https://www.rust-lang.org/\n"
        )
    );
    assert!(shown.contains("untrusted") && shown.contains("WebFetch a page before relying on it"));
    assert!(render("q", &[]).contains("No results."));
}

#[test]
fn setup_round_trips_and_the_configured_variable_supplies_the_key() {
    let dir = tempfile::tempdir().unwrap();
    assert_eq!(
        search::load(dir.path()).filter(|c| c.key_env.is_some()),
        None
    );
    let config = SearchConfig {
        backend: "brave".into(),
        endpoint: None,
        key_env: Some("NOVA_TEST_SEARCH_KEY_ROUNDTRIP".into()),
        engine: None,
    };
    search::save(dir.path(), &config).unwrap();
    assert_eq!(search::load(dir.path()), Some(config.clone()));
    // SAFETY: test-only variable, unique to this test.
    unsafe { std::env::set_var("NOVA_TEST_SEARCH_KEY_ROUNDTRIP", " from-env ") };
    struct NoVault;
    impl harness_runtime::vault::CredentialVault for NoVault {
        fn put(&self, _: &str, _: &str) -> Result<(), String> {
            Err("no".into())
        }
        fn get(&self, _: &str) -> Result<String, String> {
            Err("no".into())
        }
        fn delete(&self, _: &str) -> Result<(), String> {
            Ok(())
        }
    }
    assert_eq!(search::key(&config, &NoVault).unwrap(), "from-env");
    search::remove(dir.path()).unwrap();
    search::remove(dir.path()).unwrap();
}

#[test]
fn results_pages_are_built_per_engine() {
    assert_eq!(
        search::results_url(None, "rust async").unwrap(),
        "https://html.duckduckgo.com/html/?q=rust+async"
    );
    assert_eq!(
        search::results_url(Some("brave"), "a&b").unwrap(),
        "https://search.brave.com/search?q=a%26b"
    );
    assert!(
        search::results_url(Some("google"), "x")
            .unwrap()
            .starts_with("https://www.google.com/search?q=x")
    );
    assert!(search::results_url(Some("bing"), "x").is_err());
    let shown = search::render_browser("q", None, "URL: https://x\n- link \"A\"");
    assert!(
        shown.contains("engine=\"duckduckgo\" via=\"Ego Lite\"")
            && shown.contains("WebFetch a page")
    );
}

#[test]
fn a_real_duckduckgo_snapshot_condenses_to_numbered_results() {
    let page = include_str!("fixtures/ddg_snapshot.txt");
    let shown = search::condense_results(page).unwrap();
    let first: Vec<&str> = shown.lines().take(6).collect();
    assert_eq!(first[0], "1. Rust (programming language)", "{shown}");
    assert_eq!(
        first[1],
        "   https://en.wikipedia.org/wiki/Rust_(programming_language)"
    );
    assert!(
        first[2].contains("general-purpose programming language"),
        "{shown}"
    );
    assert_eq!(first[3], "2. Rust Programming Language");
    assert_eq!(first[4], "   https://rust-lang.org/");
    assert!(
        first[5].contains("fast, reliable, and productive"),
        "{shown}"
    );
    assert!(
        !shown.contains("duckduckgo.com"),
        "engine links are dropped: {shown}"
    );
    assert!(!shown.contains("Next"), "{shown}");
    assert!(shown.lines().count() < page.lines().count() / 3, "{shown}");
    assert!(search::condense_results("URL: x\nroot\n  text \"nothing\"").is_none());
}
