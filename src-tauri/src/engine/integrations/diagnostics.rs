//! Fixed-scope, read-only public Azure diagnostics. Only the binding supplies identifiers.

use super::{client, request_json, Binding, Operation};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

mod graph;
mod monitor;

const GRAPH_URL: &str =
    "https://management.azure.com/providers/Microsoft.ResourceGraph/resources?api-version=2024-04-01";
const BAD_ARGS: &str = "Invalid diagnostics arguments; use only the advertised parameters.";
const BAD_SCOPE: &str =
    "Configure one matching Azure subscription, resource group and resource ID.";
const BAD_WINDOW: &str =
    "Use a valid UTC window within the last 14 days, at most 24 hours including any baseline.";
const DAY: u64 = 86_400;

pub(super) fn operations() -> Vec<Operation> {
    let timed = |max: u64, extra: Option<(&str, Value)>| {
        let mut schema = json!({
            "type":"object", "additionalProperties":false, "required":[],
            "properties":{
                "minutes":{"type":"integer","minimum":1,"maximum":max,"default":30,
                    "description":"Minutes per interval. Default 30."},
                "end_utc":{"type":"string","minLength":20,"maxLength":20,
                    "pattern":"^[0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9]{2}:[0-9]{2}:[0-9]{2}Z$",
                    "description":"Exclusive UTC end YYYY-MM-DDTHH:MM:SSZ, default now. Entire query must lie within the last 14 days."}
            }
        });
        if let Some((key, property)) = extra {
            schema["properties"][key] = property;
            schema["required"] = json!([key]);
        }
        schema
    };
    let empty = json!({"type":"object","properties":{},"required":[],"additionalProperties":false});
    let rank = json!({
        "type":"integer","minimum":1,"maximum":5,
        "description":"Rank among recent distinct failed operations (1 newest). Pin end_utc for repeat queries; late ingestion can change ranks."
    });
    let template = json!({
        "type":"string","enum":["latency","dependency_failures","exceptions","error_volume"]
    });
    vec![
        Operation::read("monitor", "monitor_failures",
            "Request failures, HTTP 500/5xx counts and rate for the bound Application Insights resource.",
            timed(1440, None)),
        Operation::read("monitor", "monitor_trace",
            "Correlate one recent failed operation with dependencies and exceptions in the bound resource. No raw IDs or messages.",
            timed(1440, Some(("operation_ref", rank)))),
        Operation::read("monitor", "monitor_compare",
            "Compare failure counts and rates in two adjacent equal intervals for the bound Application Insights resource. Minutes per interval.",
            timed(720, None)),
        Operation::read("monitor", "monitor_query_template",
            "Bound Application Insights: request latency percentiles, dependency failure rates, exception families or five error-volume intervals.",
            timed(1440, Some(("template", template)))),
        Operation::read("graph", "azure_find_resources",
            "Find only the project's approved resource in Azure Resource Graph. No account-wide inventory.",
            empty.clone()),
        Operation::read("graph", "azure_resource_summary",
            "Read the bound resource's type, region and reviewed provisioning and runtime states.",
            empty),
        Operation::read("graph", "azure_resource_changes",
            "Recent Azure Resource Graph control-plane changes to the bound resource, newest first. No settings or identities.",
            timed(1440, None)),
    ]
}

pub(super) async fn execute(
    name: &str,
    args: &Value,
    b: &Binding,
    token: &str,
    cancelled: &AtomicBool,
) -> Result<Value, String> {
    if cancelled.load(Ordering::Acquire) {
        return Err("Cancelled.".into());
    }
    if token.trim().is_empty() {
        return Err("Azure sign-in required.".into());
    }
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| BAD_WINDOW)?
        .as_secs();
    let logs = name.starts_with("monitor_");
    validate_scope(b, logs)?;
    let result = if logs {
        let query = monitor::Query::parse(name, args, now)?;
        let url = format!(
            "https://api.loganalytics.azure.com/v1/workspaces/{}/query",
            b.logs_workspace
        );
        let request = client()?
            .post(url)
            .bearer_auth(token)
            .header("Prefer", "wait=15")
            .json(&query.body(b));
        query.project(&request_json(request, cancelled).await?)?
    } else {
        let query = graph::Query::parse(name, args, now)?;
        let request = client()?
            .post(GRAPH_URL)
            .bearer_auth(token)
            .json(&query.body(b));
        query.project(&request_json(request, cancelled).await?, b)?
    };
    if cancelled.load(Ordering::Acquire) {
        return Err("Cancelled.".into());
    }
    if result.to_string().len() > 8192 {
        return Err("Diagnostics projection too large; narrow the time window.".into());
    }
    Ok(result)
}

fn guid(s: &str) -> bool {
    s.len() == 36
        && s != "00000000-0000-0000-0000-000000000000"
        && s.bytes().enumerate().all(|(i, c)| match i {
            8 | 13 | 18 | 23 => c == b'-',
            _ => c.is_ascii_hexdigit(),
        })
}

// A narrow subset of ARM names, safe as literal KQL data (no escapes, quotes or URL syntax).
fn segment(s: &str) -> bool {
    (1..=260).contains(&s.len())
        && !s.ends_with('.')
        && s.bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"_.-()".contains(&c))
}

pub(super) fn validate_scope(b: &Binding, logs: bool) -> Result<(), String> {
    if !guid(&b.subscription)
        || b.resource_group.len() > 90
        || !segment(&b.resource_group)
        || b.resource_id.len() > 1024
    {
        return Err(BAD_SCOPE.into());
    }
    let path: Vec<_> = b
        .resource_id
        .strip_prefix('/')
        .ok_or(BAD_SCOPE)?
        .split('/')
        .collect();
    if path.len() < 8
        || path.len() % 2 != 0
        || !path[0].eq_ignore_ascii_case("subscriptions")
        || !path[1].eq_ignore_ascii_case(&b.subscription)
        || !path[2].eq_ignore_ascii_case("resourceGroups")
        || !path[3].eq_ignore_ascii_case(&b.resource_group)
        || !path[4].eq_ignore_ascii_case("providers")
        || !path[5].contains('.')
        || !path[5..].iter().all(|s| segment(s))
    {
        return Err(BAD_SCOPE.into());
    }
    if logs
        && (!guid(&b.logs_workspace)
            || path.len() != 8
            || !path[5].eq_ignore_ascii_case("Microsoft.Insights")
            || !path[6].eq_ignore_ascii_case("components"))
    {
        return Err(
            "Configure a Logs workspace GUID and an Application Insights component ID.".into(),
        );
    }
    Ok(())
}

#[derive(Clone, Copy)]
struct Window {
    start: u64,
    end: u64,
}

impl Window {
    fn parse(args: &Value, now: u64, compare: bool, extra: Option<&str>) -> Result<Self, String> {
        if args
            .as_object()
            .ok_or(BAD_ARGS)?
            .keys()
            .any(|k| !matches!(k.as_str(), "minutes" | "end_utc") && Some(k.as_str()) != extra)
        {
            return Err(BAD_ARGS.into());
        }
        let minutes = match args.get("minutes") {
            None => 30,
            Some(v) => v.as_u64().ok_or(BAD_WINDOW)?,
        };
        if !(1..=if compare { 720 } else { 1440 }).contains(&minutes) {
            return Err(BAD_WINDOW.into());
        }
        let end = match args.get("end_utc") {
            None => now,
            Some(v) => v.as_str().and_then(parse_utc).ok_or(BAD_WINDOW)?,
        };
        let start = end
            .checked_sub(minutes * if compare { 120 } else { 60 })
            .ok_or(BAD_WINDOW)?;
        if end > now || start < now.saturating_sub(14 * DAY) {
            return Err(BAD_WINDOW.into());
        }
        Ok(Self { start, end })
    }

    fn bounds(self) -> Value {
        json!({"start_utc":utc(self.start),"end_utc":utc(self.end)})
    }
}

// UTC at whole-second precision, without relying on the machine's local time zone.
fn month_lengths(year: u64) -> [u64; 12] {
    let leap = year.is_multiple_of(4) && (!year.is_multiple_of(100) || year.is_multiple_of(400));
    [
        31,
        28 + u64::from(leap),
        31,
        30,
        31,
        30,
        31,
        31,
        30,
        31,
        30,
        31,
    ]
}

fn utc(seconds: u64) -> String {
    let mut days = seconds / DAY;
    let mut year = 1970;
    loop {
        let length = month_lengths(year).iter().sum::<u64>();
        if days < length {
            break;
        }
        days -= length;
        year += 1;
    }
    let mut month = 1;
    for length in month_lengths(year) {
        if days < length {
            break;
        }
        days -= length;
        month += 1;
    }
    format!(
        "{year:04}-{month:02}-{:02}T{:02}:{:02}:{:02}Z",
        days + 1,
        seconds / 3600 % 24,
        seconds / 60 % 60,
        seconds % 60
    )
}

fn parse_utc(s: &str) -> Option<u64> {
    if s.len() != 20 || !s.is_ascii() {
        return None;
    }
    let year = s[..4].parse::<u64>().ok()?;
    let month = s[5..7].parse::<usize>().ok()?;
    let day = s[8..10].parse::<u64>().ok()?;
    if year < 1970 || !(1..=12).contains(&month) || day == 0 {
        return None;
    }
    let days = (1970..year).flat_map(month_lengths).sum::<u64>()
        + month_lengths(year)[..month - 1].iter().sum::<u64>()
        + day
        - 1;
    let seconds = days * DAY
        + s[11..13].parse::<u64>().ok()? * 3600
        + s[14..16].parse::<u64>().ok()? * 60
        + s[17..19].parse::<u64>().ok()?;
    (utc(seconds) == s).then_some(seconds)
}

#[cfg(test)]
fn fixture() -> Binding {
    let subscription = "11111111-2222-3333-4444-555555555555";
    Binding {
        subscription: subscription.into(),
        resource_group: "demo-rg".into(),
        resource_id: format!("/subscriptions/{subscription}/resourceGroups/DEMO-rg/providers/Microsoft.Insights/components/demo"),
        logs_workspace: "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee".into(),
        ..Binding::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requires_exact_arm_scope_and_a_safe_workspace_path() {
        let b = fixture();
        assert!(validate_scope(&b, true).is_ok());
        for bad in [
            Binding {
                resource_group: "demo".into(),
                ..b.clone()
            },
            Binding {
                subscription: b.logs_workspace.clone(),
                ..b.clone()
            },
            Binding {
                resource_id: format!("{}' | take 1", b.resource_id),
                ..b.clone()
            },
            Binding {
                resource_id: format!("{}/extra", b.resource_id),
                ..b.clone()
            },
            Binding {
                resource_id: format!("{}/../other", b.resource_id),
                ..b.clone()
            },
        ] {
            assert!(validate_scope(&bad, false).is_err());
        }
        let bad = Binding {
            logs_workspace: "not-a-guid/../../query".into(),
            ..b
        };
        assert!(validate_scope(&bad, true).is_err());
        assert!(validate_scope(&bad, false).is_ok());
    }

    #[test]
    fn time_limits_are_for_the_total_query_and_end_is_utc_only() {
        let now = 1_709_251_200; // 2024-03-01T00:00:00Z
        let parse = |args| Window::parse(&args, now, true, None);
        let w = parse(json!({"minutes":720})).unwrap();
        assert_eq!(utc(w.start), "2024-02-29T00:00:00Z");
        assert_eq!(utc(w.end), "2024-03-01T00:00:00Z");
        let w = parse(json!({"end_utc":"2024-02-29T00:30:00Z"})).unwrap();
        assert_eq!(utc(w.start), "2024-02-28T23:30:00Z");
        for bad in [
            json!({"minutes":721}),
            json!({"minutes":0}),
            json!({"minutes":"30"}),
            json!({"end_utc":"2024-02-30T00:00:00Z"}),
            json!({"end_utc":"2024-03-01T00:00:01Z"}),
            json!({"end_utc":"2024-02-16T00:00:00Z"}),
            json!({"end_utc":"2024-02-29T00:00:00'"}),
            json!({"resource":"other"}),
            json!({"query":"print 1"}),
        ] {
            assert!(parse(bad).is_err());
        }
    }
}
