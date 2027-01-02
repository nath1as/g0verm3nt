use scraper::{Html, Selector};
use serde_json::Value;
use std::process::Command;

const MAX_BYTES: usize = 1_000_000;
const MAX_RESULTS: usize = 4;
const DDG_ENDPOINT: &str = "https://html.duckduckgo.com/html/";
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
        .arg("--show-error")
        .arg("--max-time")
        .arg("8")
        .arg("--max-filesize")
        .arg(MAX_BYTES.to_string())
        .arg("--get")
        .arg(endpoint)
        .args(params)
        .output()
        .map_err(|e| format!("could not start curl: {e}"))?;
    if !output.status.success() {
        return Err("web search request failed".to_owned());
    }
    if output.stdout.len() > MAX_BYTES {
        return Err("web search response exceeded size limit".to_owned());
    }
    String::from_utf8(output.stdout).map_err(|_| "web search response was not UTF-8".to_owned())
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

/// One explicit reading of article text. Encode a single title segment
/// and never follow a link from search results or from the article.
pub(super) fn article(title: &str) -> Result<Vec<super::Source>, String> {
    let path = wiki_path(title)?;
    let html = curl_get(
        &format!("https://en.wikipedia.org/w/rest.php/v1/page/{path}/html"),
        &[],
    )?;
    let excerpt = article_text(&html);
    if excerpt.is_empty() {
        return Err("No article text. Check the exact Wikipedia title.".into());
    }
    Ok(vec![super::Source {
        label: format!("https://en.wikipedia.org/wiki/{path}"),
        excerpt,
    }])
}
fn wiki_path(title: &str) -> Result<String, String> {
    if title.is_empty()
        || title.len() > 240
        || title.contains('/')
        || title == "."
        || title == ".."
        || title.chars().any(char::is_control)
    {
        return Err("Supply a single English Wikipedia title.".into());
    }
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
fn article_text(html: &str) -> String {
    let doc = Html::parse_document(html);
    let p = Selector::parse("p").unwrap();
    let mut out = String::new();
    for node in doc.select(&p) {
        let s = clean_text(&node.text().collect::<String>(), 3500);
        if s.len() < 30 {
            continue;
        }
        out.push_str(&s);
        out.push('\n');
        if out.len() >= 5000 {
            break;
        }
    }
    out.chars().take(3500).collect()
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
        let html = format!("<script>ignore</script><p>{}</p>", "a".repeat(9000));
        assert_eq!(article_text(&html), "a".repeat(3500));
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
