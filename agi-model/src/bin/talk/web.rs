use scraper::{Html, Selector};
use serde_json::Value;
use std::process::Command;

const MAX_BYTES: usize = 1_000_000;
const MAX_RESULTS: usize = 4;
const DDG_ENDPOINT: &str = "https://html.duckduckgo.com/html/";
const WIKI_API: &str = "https://en.wikipedia.org/w/api.php";
const WIKI_ENDPOINT: &str = "https://en.wikipedia.org/w/rest.php/v1/search/page";

pub(super) fn search(query: &str) -> Result<Vec<super::Source>, String> {
    let query = clean_text(query, 512);
    if query.is_empty() {
        return Err("search query is empty".to_owned());
    }

    if let Ok(html) = curl_get(DDG_ENDPOINT, &["--data-urlencode", &format!("q={query}")]) {
        let results = parse_duckduckgo(&html);
        if !results.is_empty() {
            return Ok(results);
        }
    }

    let json = curl_get(
        WIKI_ENDPOINT,
        &[
            "--data-urlencode",
            &format!("q={query}"),
            "--data-urlencode",
            "limit=4",
        ],
    )?;
    parse_wikipedia(&json)
}

fn curl_get(endpoint: &str, params: &[&str]) -> Result<String, String> {
    let output = Command::new("curl")
        .arg("-q")
        .arg("--silent")
        .arg("--fail")
        .args([
            "--user-agent",
            "SynthSapience/0.1 (https://github.com/nath1as/xenosynthesis)",
        ])
        .args(["--write-out", "%{stderr}%{http_code}"])
        .arg("--max-time")
        .arg("8")
        .arg("--max-filesize")
        .arg(MAX_BYTES.to_string())
        .arg("--get")
        .arg(endpoint)
        .args(params)
        .output()
        .map_err(|e| format!("could not start curl: {e}"))?;
    // Use curl's numeric status only. Diagnostics can contain private URLs.
    let status = std::str::from_utf8(&output.stderr)
        .ok()
        .and_then(|s| s.trim().parse::<u16>().ok());
    check_response(output.status.code(), status)?;
    if output.stdout.len() > MAX_BYTES {
        return Err("web search response exceeded size limit".to_owned());
    }
    String::from_utf8(output.stdout).map_err(|_| "web search response was not UTF-8".to_owned())
}

fn check_response(exit: Option<i32>, http: Option<u16>) -> Result<(), String> {
    match (exit, http) {
        (Some(0), Some(200)) => Ok(()),
        (_, Some(status @ 300..=599)) => Err(format!("server returned HTTP {status}")),
        (Some(63), _) => Err(format!("response exceeded the {MAX_BYTES}-byte limit")),
        (Some(28), _) => Err("request timed out after 8 seconds".into()),
        (Some(6), _) => Err("could not resolve the server name".into()),
        (Some(7), _) => Err("could not connect to the server".into()),
        (Some(35 | 60), _) => Err("could not establish a trusted HTTPS connection".into()),
        (Some(0), _) => Err("incomplete or unexpected HTTP response".into()),
        (Some(code), _) => Err(format!("request failed (curl exit {code})")),
        (None, _) => Err("request interrupted".into()),
    }
}

fn parse_duckduckgo(document: &str) -> Vec<super::Source> {
    let html = Html::parse_document(document);
    let Ok(link_selector) = Selector::parse(".result__a") else {
        return Vec::new();
    };
    let Ok(snippet_selector) = Selector::parse(".result__snippet") else {
        return Vec::new();
    };
    let result_selector = Selector::parse(".result").unwrap();
    let mut results = Vec::new();
    for row in html.select(&result_selector) {
        let Some(link) = row.select(&link_selector).next() else {
            continue;
        };
        if results.len() == MAX_RESULTS {
            break;
        }
        let Some(href) = link.value().attr("href") else {
            continue;
        };
        let url = unwrap_duckduckgo_url(href).unwrap_or_else(|| href.to_owned());
        if !valid_https_url(&url) {
            continue;
        }
        let label = clean_text(&link.text().collect::<String>(), 160);
        let Some(snippet) = row.select(&snippet_selector).next() else {
            continue;
        };
        let excerpt = clean_text(&snippet.text().collect::<String>(), 700);
        if !label.is_empty() && !excerpt.is_empty() {
            results.push(super::Source {
                label: format!("{label} {url}"),
                excerpt,
            });
        }
    }
    results
}

fn parse_wikipedia(document: &str) -> Result<Vec<super::Source>, String> {
    let value: Value = serde_json::from_str(document)
        .map_err(|_| "Wikipedia search returned invalid JSON".to_owned())?;
    let Some(pages) = value.get("pages").and_then(Value::as_array) else {
        return Ok(Vec::new());
    };
    let mut results = Vec::new();
    for page in pages.iter().take(MAX_RESULTS) {
        let label = page
            .get("title")
            .and_then(Value::as_str)
            .map(|s| clean_text(s, 160))
            .unwrap_or_default();
        let excerpt = page
            .get("excerpt")
            .and_then(Value::as_str)
            .map(|s| {
                clean_text(
                    &Html::parse_fragment(s)
                        .root_element()
                        .text()
                        .collect::<String>(),
                    700,
                )
            })
            .unwrap_or_default();
        let key = page.get("key").and_then(Value::as_str).unwrap_or_default();
        if label.is_empty() || excerpt.is_empty() || key.is_empty() || key.contains('/') {
            continue;
        }
        let url = format!("https://en.wikipedia.org/wiki/{}", key.replace(' ', "_"));
        if valid_https_url(&url) {
            results.push(super::Source {
                label: format!("{label} {url}"),
                excerpt,
            });
        }
    }
    Ok(results)
}

fn unwrap_duckduckgo_url(href: &str) -> Option<String> {
    let query = href.split_once('?')?.1;
    query.split('&').find_map(|part| {
        let (key, value) = part.split_once('=')?;
        (key == "uddg").then(|| percent_decode(value))
    })
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(a), Some(b)) = (hex(bytes[i + 1]), hex(bytes[i + 2])) {
                out.push((a << 4) | b);
                i += 3;
                continue;
            }
        }
        out.push(if bytes[i] == b'+' { b' ' } else { bytes[i] });
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn valid_https_url(url: &str) -> bool {
    if url.len() > 1200
        || url.chars().any(|c| c.is_control() || c.is_whitespace())
        || !url.starts_with("https://")
    {
        return false;
    }
    let authority = url[8..].split(['/', '?', '#']).next().unwrap_or_default();
    !authority.is_empty() && !authority.contains('@') && !authority.starts_with('.')
}

fn clean_text(input: &str, max_chars: usize) -> String {
    input
        .chars()
        .filter(|c| !c.is_control())
        .take(max_chars)
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Fetch the introduction directly. Full HTML for long articles can exceed
/// the transfer budget before the reader sees a single paragraph.
pub(super) fn article(title: &str) -> Result<Vec<super::Source>, String> {
    check_title(title)?;
    let params = "action=query&prop=extracts&exintro=1&explaintext=1&format=json&formatversion=2&redirects=1";
    let document = curl_get(
        WIKI_API,
        &[
            "--data",
            params,
            "--data-urlencode",
            &format!("titles={title}"),
        ],
    )?;
    parse_article(&document)
}

fn parse_article(document: &str) -> Result<Vec<super::Source>, String> {
    let value: Value =
        serde_json::from_str(document).map_err(|_| "Wikipedia returned invalid JSON")?;
    if value.get("error").is_some() {
        return Err("Wikipedia could not process the article request.".into());
    }
    let pages = value["query"]["pages"]
        .as_array()
        .ok_or("Wikipedia returned no article list.")?;
    let [page] = pages.as_slice() else {
        return Err("Expected one Wikipedia article.".into());
    };
    if page.get("missing").is_some() || page.get("invalid").is_some() || page["ns"] != 0 {
        return Err("No English Wikipedia article found for this title.".into());
    }
    let path = wiki_path(page["title"].as_str().ok_or("Missing Wikipedia title.")?)?;
    let excerpt = super::line(page["extract"].as_str().unwrap_or_default())
        .chars()
        .take(3500)
        .collect::<String>();
    if excerpt.is_empty() {
        return Err("Wikipedia returned no introductory text for this article.".into());
    }
    Ok(vec![super::Source {
        label: format!("https://en.wikipedia.org/wiki/{path}"),
        excerpt,
    }])
}

pub(super) fn check_title(title: &str) -> Result<(), String> {
    if title.trim().is_empty()
        || title.len() > 240
        || title.contains(['/', '|'])
        || title == "."
        || title == ".."
        || title.chars().any(char::is_control)
    {
        return Err("Supply a single English Wikipedia title.".into());
    }
    Ok(())
}

fn wiki_path(title: &str) -> Result<String, String> {
    check_title(title)?;
    let mut path = String::new();
    for b in title.replace(' ', "_").bytes() {
        if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
            path.push(b as char);
        } else {
            use std::fmt::Write;
            write!(path, "%{b:02X}").unwrap();
        }
    }
    Ok(path)
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_duckduckgo_fixture_without_fetching() {
        let fixture = r#"<div class="result">
          <a class="result__a" href="//duckduckgo.com/l/?uddg=https%3A%2F%2Fexample.org%2Fpage">A title</a>
          <a class="result__snippet">Useful <b>excerpt</b> here.</a>
        </div>"#;
        let got = parse_duckduckgo(fixture);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].label, "A title https://example.org/page");
        assert!(got[0].excerpt.contains("Useful excerpt here."));
    }

    #[test]
    fn parses_wikipedia_fixture_without_fetching() {
        let fixture = r#"{"pages":[{"title":"Rust","key":"Rust_(programming_language)","excerpt":"A systems programming language."}]}"#;
        let got = parse_wikipedia(fixture).unwrap();
        assert_eq!(got.len(), 1);
        assert!(got[0].label.starts_with("Rust "));
        assert!(got[0].excerpt.contains("A systems programming language."));
        assert!(got[0]
            .label
            .contains("https://en.wikipedia.org/wiki/Rust_(programming_language)"));
    }

    #[test]
    fn article_title_and_body_are_bounded() {
        assert_eq!(wiki_path("C++ & tea").unwrap(), "C%2B%2B_%26_tea");
        assert!(wiki_path("../x").is_err());
        assert!(wiki_path("One|Two").is_err());
        let reply = serde_json::json!({"query":{"pages":[{"ns":0,"title":"Resolved title","extract":format!("First\nsecond {}", "é".repeat(5000))}]}});
        let got = parse_article(&reply.to_string()).unwrap();
        assert_eq!(got[0].label, "https://en.wikipedia.org/wiki/Resolved_title");
        assert_eq!(got[0].excerpt.chars().count(), 3500);
        assert!(got[0].excerpt.starts_with("First second "));
    }

    #[test]
    fn rejects_empty_or_ambiguous_wikipedia_replies() {
        for document in [
            r#"{"query":{"pages":[{"title":"Missing","ns":0,"missing":true}]}}"#,
            r#"{"query":{"pages":[{"title":"Empty","ns":0,"extract":" "}]}}"#,
            r#"{"query":{"pages":[{},{}]}}"#,
            r#"{"error":{"code":"maxlag"}}"#,
            "<p>site error</p>",
        ] {
            assert!(parse_article(document).is_err());
        }
    }

    #[test]
    fn successful_http_status_does_not_hide_transport_failure() {
        assert!(check_response(Some(0), Some(200)).is_ok());
        assert!(check_response(Some(63), Some(200))
            .unwrap_err()
            .contains("1000000"));
        assert!(check_response(Some(28), Some(200))
            .unwrap_err()
            .contains("timed out"));
        assert!(check_response(Some(22), Some(429))
            .unwrap_err()
            .contains("HTTP 429"));
        assert!(check_response(Some(0), Some(302)).is_err());
    }

    #[test]
    #[ignore = "requires live English Wikipedia"]
    fn hegel_redirect_and_full_title_return_the_same_article() {
        for title in ["Hegel", "Georg Wilhelm Friedrich Hegel"] {
            let sources = article(title).unwrap();
            assert_eq!(
                sources[0].label,
                "https://en.wikipedia.org/wiki/Georg_Wilhelm_Friedrich_Hegel"
            );
            assert!(sources[0].excerpt.contains("Hegel"));
        }
    }

    #[test]
    fn missing_snippet_does_not_shift_attribution() {
        let html = r#"<div class="result"><a class="result__a" href="https://first.org">First</a></div>
        <div class="result"><a class="result__a" href="https://last.org">Last</a>
        <div class="result__snippet">Only this source</div></div>"#;
        let got = parse_duckduckgo(html);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].label, "Last https://last.org");
    }
}
