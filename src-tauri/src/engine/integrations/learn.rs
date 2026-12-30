//! Anonymous public documentation only. The host still has to authorize any
//! disclosure: syntax checks cannot decide whether a word is a private name.

use super::{http_mcp, Operation};
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::hash::{BuildHasher, RandomState};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

const SEARCH: &str = "microsoft_docs_search";
const ARTICLE: &str = "microsoft_docs_fetch";
const SAMPLES: &str = "microsoft_code_sample_search";
const LIMIT: usize = 5;
const QUERY_BYTES: usize = 160;
const PUBLIC_ONLY: &str = "Learn requires short public API names, concepts or error codes only";
const BAD_ARGS: &str = "Invalid Microsoft Learn arguments";
const BAD_RESULT: &str = "Learn returned no verifiable documentation or an unsupported result";
const EXPIRED: &str = "Unknown or expired Learn result; search again";
const LANGUAGES: &[&str] = &[
    "csharp",
    "c#",
    "cpp",
    "c++",
    "c",
    "fsharp",
    "f#",
    "vb",
    "python",
    "java",
    "javascript",
    "typescript",
    "go",
    "rust",
    "powershell",
    "bash",
    "azurecli",
    "bicep",
    "sql",
    "xml",
    "json",
    "yaml",
    "html",
    "css",
    "kotlin",
    "swift",
];

pub(super) fn operations() -> Vec<Operation> {
    let query = json!({
        "type":"string", "minLength":1, "maxLength":QUERY_BYTES,
        "description":"Public concepts, API names or error codes only. No private names, messages, paths, logs or source."
    });
    vec![
        Operation::read(
            "learn",
            "learn_search",
            "Search public Microsoft Learn documentation for cited excerpts.",
            json!({
                "type":"object", "additionalProperties":false, "required":["query"],
                "properties":{
                    "query":query,
                    "product":{"type":"string","minLength":1,"maxLength":32},
                    "limit":{"type":"integer","minimum":1,"maximum":LIMIT,"default":LIMIT}
                }
            }),
        ),
        Operation::read(
            "learn",
            "learn_article",
            "Read a longer excerpt from a recent Learn result_ref, never a supplied URL.",
            json!({
                "type":"object", "additionalProperties":false, "required":["result_ref"],
                "properties":{"result_ref":{"type":"string","minLength":22,"maxLength":22,"pattern":"^learn-[0-9a-f]{16}$"}}
            }),
        ),
        Operation::read(
            "learn",
            "learn_samples",
            "Find public Microsoft Learn code examples with sources.",
            json!({
                "type":"object", "additionalProperties":false, "required":["query"],
                "properties":{"query":query,"language":{"type":"string","enum":LANGUAGES}}
            }),
        ),
    ]
}

pub(super) async fn execute(
    name: &str,
    args: &Value,
    cancelled: &AtomicBool,
) -> Result<Value, String> {
    if cancelled.load(Ordering::Acquire) {
        return Err("cancelled".into());
    }
    let lookup = lookup(name, args)?;
    let response = http_mcp::call(
        http_mcp::LEARN,
        None,
        true,
        lookup.tool,
        lookup.arguments,
        cancelled,
    )
    .await
    .map_err(|reason| match reason.as_str() {
        "MCP reauthentication required" => "Microsoft Learn rejected anonymous access.".to_owned(),
        _ => reason,
    })?;
    if cancelled.load(Ordering::Acquire) {
        return Err("cancelled".into());
    }
    match lookup.article {
        Some(source) => article(&source, response),
        None => results(response, lookup.limit, lookup.tool == SAMPLES),
    }
    .map_err(str::to_owned)
}

struct Lookup {
    tool: &'static str,
    arguments: Value,
    article: Option<Source>,
    limit: usize,
}

fn lookup(name: &str, args: &Value) -> Result<Lookup, &'static str> {
    let mut limit = LIMIT;
    let mut article = None;
    let (tool, arguments) = match name {
        "learn_search" if only(args, &["query", "product", "limit"]) => {
            let mut query = args["query"]
                .as_str()
                .filter(|s| public_terms(s))
                .ok_or(PUBLIC_ONLY)?
                .to_owned();
            if let Some(product) = args.get("product") {
                let product = product
                    .as_str()
                    .filter(|s| s.len() <= 32 && public_terms(s))
                    .ok_or(PUBLIC_ONLY)?;
                // Product and result count are local options, not undocumented
                // parameters on microsoft_docs_search.
                query.push(' ');
                query.push_str(product);
            }
            if let Some(n) = args.get("limit") {
                limit = n
                    .as_u64()
                    .filter(|n| (1..=LIMIT as u64).contains(n))
                    .ok_or(BAD_ARGS)? as usize;
            }
            (SEARCH, json!({"query":query}))
        }
        "learn_samples" if only(args, &["query", "language"]) => {
            let query = args["query"]
                .as_str()
                .filter(|s| public_terms(s))
                .ok_or(PUBLIC_ONLY)?;
            let mut params = json!({"query":query});
            if let Some(language) = args.get("language") {
                params["language"] = json!(language
                    .as_str()
                    .filter(|l| l.len() <= 16)
                    .ok_or(BAD_ARGS)?
                    .to_ascii_lowercase());
            }
            (SAMPLES, params)
        }
        "learn_article" if only(args, &["result_ref"]) => {
            let token = args["result_ref"].as_str().ok_or(BAD_ARGS)?;
            let source = find_source(|s| s.token == token).ok_or(EXPIRED)?;
            let params = json!({"url":source.url});
            article = Some(source);
            (ARTICLE, params)
        }
        _ => return Err(BAD_ARGS),
    };
    if !reviewed(tool, &arguments) {
        return Err(PUBLIC_ONLY);
    }
    Ok(Lookup {
        tool,
        arguments,
        article,
        limit,
    })
}

fn only(args: &Value, keys: &[&str]) -> bool {
    args.as_object()
        .is_some_and(|map| map.keys().all(|key| keys.contains(&key.as_str())))
}

// Also checked at the HTTP boundary, before even the discovery handshake.
pub(super) fn reviewed(tool: &str, args: &Value) -> bool {
    match tool {
        ARTICLE => {
            only(args, &["url"])
                && args["url"]
                    .as_str()
                    .is_some_and(|url| article_url(url) && find_source(|s| s.url == url).is_some())
        }
        SEARCH => only(args, &["query"]) && args["query"].as_str().is_some_and(public_terms),
        SAMPLES => {
            only(args, &["query", "language"])
                && args["query"].as_str().is_some_and(public_terms)
                && args
                    .get("language")
                    .is_none_or(|v| v.as_str().is_some_and(|s| LANGUAGES.contains(&s)))
        }
        _ => false,
    }
}

fn public_terms(query: &str) -> bool {
    if query.len() > QUERY_BYTES || query.split(' ').count() > 16 {
        return false;
    }
    query.split(' ').all(|word| {
        if word.is_empty() || word.len() > 64 || !word.is_ascii() {
            return false;
        }
        let lower = word.to_ascii_lowercase();
        let s = lower.as_str();
        if matches!(s, "c#" | "c++" | "f#")
            || (s.len() == 10
                && s.starts_with("0x")
                && s[2..].bytes().all(|b| b.is_ascii_hexdigit()))
        {
            return true;
        }
        if !s
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
            || !s.bytes().any(|b| b.is_ascii_alphanumeric())
            || s.contains("..")
            || s.ends_with('.')
            || s.starts_with('-')
            || s.matches('-').count() > 2
            || s.bytes().filter(u8::is_ascii_digit).count() > 6
            || (s.len() >= 16 && s.bytes().all(|b| b.is_ascii_hexdigit()))
            || (s.len() > 32 && !s.contains(['.', '_', '-']))
            || matches!(
                s,
                "bearer"
                    | "authorization"
                    | "password"
                    | "apikey"
                    | "api-key"
                    | "secret"
                    | "localhost"
            )
            || [
                "eyj",
                "sk-",
                "sk_",
                "ghp_",
                "gho_",
                "ghu_",
                "ghs_",
                "ghr_",
                "github_pat_",
                "xoxb-",
                "xoxp-",
                "akia",
                "sig-",
                "token-",
            ]
            .iter()
            .any(|p| s.starts_with(p))
            || ["-prod", "-internal", "-private"]
                .iter()
                .any(|p| s.ends_with(p))
        {
            return false;
        }
        // Allow SDK namespaces and framework versions without turning domain
        // names, connection strings or addresses into public search terms.
        if !s.contains('.') {
            return true;
        }
        if matches!(
            s.rsplit('.').next(),
            Some("com" | "org" | "local" | "internal" | "dev" | "cloud")
        ) {
            return false;
        }
        matches!(
            s.split('.').next(),
            Some(
                "system"
                    | "microsoft"
                    | "windows"
                    | "azure"
                    | "winrt"
                    | "asp"
                    | "net"
                    | "nuget"
                    | "node"
            )
        ) || s.starts_with(".net")
            || (s.matches('.').count() <= 2
                && s.split('.')
                    .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit())))
    })
}

fn article_url(raw: &str) -> bool {
    let Some(path) = raw.strip_prefix("https://learn.microsoft.com/") else {
        return false;
    };
    if raw.len() > 1024 {
        return false;
    }
    let slug = |s: &str| {
        !s.is_empty()
            && s != "."
            && s != ".."
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-~".contains(&b))
    };
    let path = match path.split_once('#') {
        Some((path, fragment)) if slug(fragment) => path,
        Some(_) => return false,
        None => path,
    };
    let path = match path.split_once('?') {
        Some((path, query)) if query.strip_prefix("view=").is_some_and(slug) => path,
        Some(_) => return false,
        None => path,
    };
    let mut parts = path.strip_suffix('/').unwrap_or(path).split('/');
    let Some(mut root) = parts.next() else {
        return false;
    };
    if root.len() == 5
        && root.as_bytes()[2] == b'-'
        && root
            .bytes()
            .enumerate()
            .all(|(i, b)| i == 2 || b.is_ascii_lowercase())
    {
        root = parts.next().unwrap_or_default();
    }
    matches!(
        root,
        "windows"
            | "windows-server"
            | "windows-hardware"
            | "sysinternals"
            | "wsl"
            | "dotnet"
            | "azure"
            | "entra"
            | "aspnet"
            | "visualstudio"
            | "cpp"
            | "powershell"
            | "nuget"
            | "vcpkg"
            | "microsoft-edge"
            | "graph"
            | "javascript"
            | "java"
            | "python"
            | "rest"
            | "samples"
            | "training"
            | "sql"
            | "office"
            | "microsoft-365"
            | "microsoftteams"
            | "power-platform"
            | "dynamics365"
            | "fabric"
            | "defender"
            | "sharepoint"
            | "exchange"
            | "gaming"
            | "openspecs"
            | "iis"
            | "odata"
            | "intune"
    ) && parts.next().is_some_and(slug)
        && parts.all(slug)
}

// Only short-lived, already projected public citations, never queries, raw
// results, connection identities or credentials. A reference is not a grant.
#[derive(Clone)]
struct Source {
    token: String,
    url: String,
    title: String,
    issued: Instant,
}

static SOURCES: Mutex<VecDeque<Source>> = Mutex::new(VecDeque::new());

fn find_source(test: impl Fn(&Source) -> bool) -> Option<Source> {
    let mut sources = SOURCES.lock().ok()?;
    sources.retain(|s| s.issued.elapsed() < Duration::from_secs(600));
    sources.iter().find(|s| test(s)).cloned()
}

fn remember(url: &str, title: &str) -> Result<String, &'static str> {
    let issued = Instant::now();
    let token = format!("learn-{:016x}", RandomState::new().hash_one((url, issued)));
    let mut sources = SOURCES.lock().map_err(|_| EXPIRED)?;
    if sources.len() >= 128 {
        sources.pop_front();
    }
    sources.push_back(Source {
        token: token.clone(),
        url: url.into(),
        title: title.into(),
        issued,
    });
    Ok(token)
}

fn field<'a>(v: &'a Value, keys: &[&str]) -> Option<&'a str> {
    keys.iter().find_map(|&k| v.get(k)?.as_str())
}

fn url(v: &Value) -> Option<&str> {
    field(v, &["contentUrl", "url", "link", "sourceUrl"])
}

fn excerpt(text: &str, max: usize, partial: &mut bool) -> String {
    let lower = text.to_ascii_lowercase();
    if [
        "authorization:",
        "bearer ",
        "password=",
        "accountkey=",
        "sig=",
        "github_pat_",
        "ghp_",
        "xoxb-",
    ]
    .iter()
    .any(|s| lower.contains(s))
    {
        *partial = true;
        return String::new();
    }
    let mut out = String::new();
    for word in text.split_whitespace() {
        // Show just the verified citation, not links/markup embedded in
        // untrusted service text. Text is evidence, never a tool directive.
        if word.contains("://")
            || word.contains("](")
            || word.contains('@')
            || word.starts_with("www.")
            || word.contains(['<', '>', '\u{202e}', '\u{2066}', '\u{2067}', '\u{2068}'])
            || word.chars().any(char::is_control)
        {
            *partial = true;
            continue;
        }
        if !out.is_empty() {
            out.push(' ');
        }
        if out.len() + word.len() > max {
            out.push_str(&word[..word.floor_char_boundary(max.saturating_sub(out.len()))]);
            *partial = true;
            break;
        }
        out.push_str(word);
    }
    out.trim_end().to_owned()
}

fn records(mut response: Value) -> Result<Vec<Value>, &'static str> {
    fn append(mut value: Value, rows: &mut Vec<Value>) -> Result<(), &'static str> {
        if let Some(key) = ["results", "result", "samples"]
            .into_iter()
            .find(|k| value[*k].is_array())
        {
            value = value[key].take();
        }
        match value {
            Value::Array(items) => rows.extend(items),
            Value::Object(_) => rows.push(value),
            _ => return Err(BAD_RESULT),
        }
        if rows.len() > 64 {
            return Err(BAD_RESULT);
        }
        Ok(())
    }
    let mut rows = Vec::new();
    if let Some(data) = response.get_mut("structuredContent") {
        append(data.take(), &mut rows)?;
    } else {
        for item in response["content"].as_array().ok_or(BAD_RESULT)? {
            let text = item["text"].as_str().ok_or(BAD_RESULT)?.trim();
            if let Ok(value) = serde_json::from_str(text) {
                append(value, &mut rows)?;
            } else {
                // Some versions return a labelled text block per hit.
                let mut lines = text.lines();
                let title = lines
                    .next()
                    .and_then(|s| s.strip_prefix("Title: "))
                    .ok_or(BAD_RESULT)?;
                let mut link = None;
                let mut body = Vec::new();
                for line in lines {
                    if let Some(s) = line
                        .strip_prefix("URL: ")
                        .or_else(|| line.strip_prefix("Link: "))
                    {
                        if link.replace(s).is_some() {
                            return Err(BAD_RESULT);
                        }
                    } else {
                        body.push(line.strip_prefix("Content: ").unwrap_or(line));
                    }
                }
                append(
                    json!({"title":title,"url":link,"content":body.join("\n")}),
                    &mut rows,
                )?;
            }
        }
    }
    Ok(rows)
}

fn results(response: Value, limit: usize, samples: bool) -> Result<Value, &'static str> {
    let rows = records(response)?;
    let mut hits = Vec::new();
    let mut partial = rows.len() > limit;
    for row in &rows {
        if hits.len() == limit {
            break;
        }
        let Some(url) = url(row).filter(|s| article_url(s)) else {
            partial = true;
            continue;
        };
        let title = excerpt(
            field(row, &["title", "description"]).unwrap_or_default(),
            160,
            &mut partial,
        );
        if title.is_empty() {
            partial = true;
            continue;
        }
        let body = if samples {
            field(row, &["codeSnippet", "code", "content", "description"])
        } else {
            field(row, &["content", "excerpt", "description"])
        };
        partial |= body.is_none_or(|s| s.trim().is_empty());
        let mut hit = json!({
            "title":title, "url":url, "result_ref":remember(url, &title)?,
            "excerpt":excerpt(body.unwrap_or_default(), 640, &mut partial)
        });
        for (field_name, keys) in [
            ("section", &["section", "heading"][..]),
            (
                "last_updated",
                &["lastUpdated", "lastModified", "dateModified"][..],
            ),
            ("language", &["language"][..]),
        ] {
            if let Some(s) = field(row, keys) {
                hit[field_name] = json!(excerpt(s, 96, &mut partial));
            }
        }
        hits.push(hit);
    }
    if !rows.is_empty() && hits.is_empty() {
        return Err(BAD_RESULT);
    }
    Ok(json!({"results":hits,"partial":partial}))
}

fn article(source: &Source, response: Value) -> Result<Value, &'static str> {
    let data_text = |data: &Value| {
        if url(data).is_some_and(|u| u.split('#').next() != source.url.split('#').next()) {
            return Err(BAD_RESULT);
        }
        field(data, &["content", "text", "markdown", "result"])
            .map(str::to_owned)
            .ok_or(BAD_RESULT)
    };
    let text = if let Some(data) = response.get("structuredContent") {
        data_text(data)?
    } else {
        response["content"]
            .as_array()
            .ok_or(BAD_RESULT)?
            .iter()
            .map(|item| {
                let text = item["text"].as_str().ok_or(BAD_RESULT)?;
                match serde_json::from_str::<Value>(text) {
                    Ok(value) => data_text(&value),
                    Err(_) => Ok(text.to_owned()),
                }
            })
            .collect::<Result<Vec<_>, _>>()?
            .join("\n")
    };
    let mut partial = false;
    let excerpt = excerpt(&text, 2048, &mut partial);
    if excerpt.is_empty() {
        return Err(BAD_RESULT);
    }
    Ok(json!({"title":source.title, "url":source.url, "excerpt":excerpt, "partial":partial}))
}

#[cfg(test)]
mod tests {
    use super::*;

    const LINK: &str = "https://learn.microsoft.com/en-us/windows/win32/api/fileapi/nf-fileapi-createfilew#remarks";

    #[test]
    fn only_public_terms_and_documented_wire_arguments() {
        let search = lookup(
            "learn_search",
            &json!({
                "query":"CreateFileW ERROR_ACCESS_DENIED 0x80070005","product":"Windows","limit":2
            }),
        )
        .unwrap();
        assert_eq!(
            search.arguments,
            json!({"query":"CreateFileW ERROR_ACCESS_DENIED 0x80070005 Windows"})
        );
        assert_eq!(search.limit, 2);
        let sample = lookup(
            "learn_samples",
            &json!({"query":"System.IO.File .NET 8.0", "language":"C#"}),
        )
        .unwrap();
        assert_eq!(
            sample.arguments,
            json!({"query":"System.IO.File .NET 8.0","language":"c#"})
        );
        for query in [
            "",
            "paste\nprivate log",
            "user@example.invalid",
            "C:\\repo\\a.cs",
            "function f() {}",
            "https://example.invalid",
            "company.onmicrosoft.com",
            "10.0.0.1",
            "sk-synthetic",
            "Authorization Bearer fake",
            "11111111-2222-3333-4444-555555555555",
            "ghp_fake",
            "repository-prod",
            "impl<T>",
            "hello\u{202e}world",
        ] {
            assert!(lookup("learn_search", &json!({"query":query})).is_err());
            assert!(!reviewed(SAMPLES, &json!({"query":query})));
        }
        for invalid in [
            json!({"query":"Windows", "limit":0}),
            json!({"query":"Windows","limit":6}),
            json!({"query":"Windows","product":"x@y"}),
            json!({"query":"X".repeat(170)}),
            json!({"query":"Windows","uri":LINK}),
            json!({"query":"Windows","limit":"1"}),
        ] {
            assert!(lookup("learn_search", &invalid).is_err());
        }
        assert!(lookup(
            "learn_samples",
            &json!({"query":"Windows","language":"unknown"})
        )
        .is_err());
        assert!(lookup("microsoft_docs_fetch", &json!({"url":LINK})).is_err());
        assert!(!reviewed(
            SEARCH,
            &json!({"query":"Windows","action":"fetch"})
        ));
    }

    #[test]
    fn even_valid_learn_urls_are_not_article_handles() {
        let official =
            "https://learn.microsoft.com/en-us/dotnet/api/system.io.file?view=net-9.0#methods";
        assert!(article_url(official));
        assert!(lookup("learn_article", &json!({"result_ref":official})).is_err());
        assert!(lookup("learn_article", &json!({"url":official})).is_err());
        assert!(!reviewed(ARTICLE, &json!({"url":official})));
        for url in [
            "http://learn.microsoft.com/en-us/windows/api",
            "https://learn.microsoft.com@evil.test/en-us/windows/api",
            "https://learn.microsoft.com.evil.test/en-us/windows/api",
            "https://learn.microsoft.com:443/en-us/windows/api",
            "https://learn.microsoft.com/en-us/windows/%2e%2e/api",
            "https://learn.microsoft.com/en-us/windows/../api",
            "https://learn.microsoft.com/en-us/windows/thing?view=net-9.0&key=private",
            "https://learn.microsoft.com/en-us/windows/thing?redirect=https://evil.test",
            "https://learn.microsoft.com/en-us/windows//evil.test",
            "https://learn.microsoft.com/api/mcp",
            "https://learn.microsoft.com/en-us/answers/questions/1234",
        ] {
            assert!(!article_url(url));
        }
    }

    #[test]
    fn validated_search_reference_is_the_only_source_for_an_article() {
        let data = json!({"structuredContent":{"results":[
            {"title":"Untrusted","contentUrl":"https://evil.test/","content":"hidden-marker"},
            {"title":"CreateFileW","contentUrl":LINK,"section":"Remarks","lastUpdated":"2026-01-01",
             "content":"Open a file. [bad](https://evil.test)","internal":"hidden-marker"},
            {"title":"Not requested","contentUrl":LINK}
        ]}});
        let result = results(data, 1, false).unwrap();
        let row = &result["results"][0];
        assert_eq!(result["results"].as_array().unwrap().len(), 1);
        assert_eq!(row["url"], LINK);
        assert_eq!(row["section"], "Remarks");
        assert_eq!(row["last_updated"], "2026-01-01");
        assert_eq!(row["excerpt"], "Open a file.");
        assert_eq!(result["partial"], true);
        assert!(!result.to_string().contains("hidden-marker"));
        let request = lookup("learn_article", &json!({"result_ref":row["result_ref"]})).unwrap();
        assert_eq!(request.arguments, json!({"url":LINK}));
        let source = request.article.unwrap();
        let data = json!({"content":[{"type":"text","text":"開".repeat(2000)}]});
        let response = article(&source, data).unwrap();
        assert_eq!(response["url"], LINK);
        assert_eq!(response["partial"], true);
        assert!(response["excerpt"].as_str().unwrap().len() <= 2048);
        assert!(article(
            &source,
            json!({"structuredContent":{"url":"https://evil.test/","content":"spoof"}})
        )
        .is_err());
    }

    #[test]
    fn samples_json_and_labelled_docs_project_only_short_cited_hits() {
        let samples = json!([{"title":"Example","link":LINK,"language":"cpp","codeSnippet":"CreateFileW();","other":"marker"}]);
        let value = results(
            json!({"content":[{"type":"text","text":samples.to_string()}]}),
            LIMIT,
            true,
        )
        .unwrap();
        assert_eq!(value["results"][0]["excerpt"], "CreateFileW();");
        assert_eq!(value["results"][0]["language"], "cpp");
        assert!(!value.to_string().contains("marker"));
        let text = format!("Title: CreateFileW\nContent: Opens a file.\nURL: {LINK}");
        let value = results(
            json!({"content":[{"type":"text","text":text}]}),
            LIMIT,
            false,
        )
        .unwrap();
        assert_eq!(value["results"][0]["url"], LINK);
        assert_eq!(value["results"][0]["excerpt"], "Opens a file.");
        assert!(results(
            json!({"structuredContent":{"results":[{"title":"Missing URL"}]}}),
            LIMIT,
            false
        )
        .is_err());
        assert!(results(
            json!({"content":[{"type":"text","text":"service error"}]}),
            LIMIT,
            false
        )
        .is_err());
        assert_eq!(
            results(json!({"structuredContent":{"results":[]}}), LIMIT, false).unwrap(),
            json!({"results":[],"partial":false})
        );
    }
}
