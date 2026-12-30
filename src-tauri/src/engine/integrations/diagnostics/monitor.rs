use super::{utc, Binding, Window, BAD_ARGS};
use serde_json::{json, Map, Value};

const INVALID: &str = "Unexpected Azure Monitor result; no telemetry released.";
const UNAVAILABLE: &str =
    "Azure Monitor data unavailable. Check access and the required Application Insights tables.";
type Names = &'static [&'static str];
const COUNTS: &[&str] = &["observed", "represented"];
const RATES: &[&str] = &["observed", "represented", "failed", "unknown"];
const REQUESTS: &[&str] = &[
    "observed",
    "represented",
    "failed",
    "unknown",
    "failed_500",
    "failed_5xx",
    "unlinked",
];
const LATENCY: &[&str] = &["observed", "represented", "p50_ms", "p95_ms", "p99_ms"];

#[derive(Clone, Copy, PartialEq, Eq)]
enum Template {
    Failures,
    Compare,
    Trace(u64),
    Latency,
    Dependencies,
    Exceptions,
    Volume,
}

pub(super) struct Query {
    template: Template,
    window: Window,
}

impl Query {
    pub(super) fn parse(name: &str, args: &Value, now: u64) -> Result<Self, String> {
        use Template::*;
        let (template, extra) = match name {
            "monitor_failures" => (Failures, None),
            "monitor_compare" => (Compare, None),
            "monitor_trace" => {
                let rank = args["operation_ref"]
                    .as_u64()
                    .filter(|n| (1..=5).contains(n))
                    .ok_or(BAD_ARGS)?;
                (Trace(rank), Some("operation_ref"))
            }
            "monitor_query_template" => {
                let template = match args["template"].as_str() {
                    Some("latency") => Latency,
                    Some("dependency_failures") => Dependencies,
                    Some("exceptions") => Exceptions,
                    Some("error_volume") => Volume,
                    _ => return Err(BAD_ARGS.into()),
                };
                (template, Some("template"))
            }
            _ => return Err(BAD_ARGS.into()),
        };
        let window = Window::parse(args, now, template == Compare, extra)?;
        Ok(Self { template, window })
    }

    // The only strings in a Logs result are these literal series names. Everything else
    // must be an aggregate integer in the expected column, never text from telemetry.
    fn schema(&self) -> (&'static str, Names, Names) {
        use Template::*;
        match self.template {
            Failures => ("AppRequests", &["current"], REQUESTS),
            Compare => ("AppRequests", &["baseline", "current"], REQUESTS),
            Volume => ("AppRequests", &["0", "1", "2", "3", "4"], REQUESTS),
            Latency => ("AppRequests", &["latency"], LATENCY),
            Dependencies => (
                "AppDependencies",
                &["http", "sql", "grpc", "storage", "other"],
                RATES,
            ),
            Exceptions => (
                "AppExceptions",
                &["timeout", "cancelled", "http", "null_reference", "other"],
                COUNTS,
            ),
            Trace(_) => (
                "AppRequests, AppDependencies, AppExceptions",
                &["requests", "dependencies", "exceptions"],
                RATES,
            ),
        }
    }

    pub(super) fn body(&self, b: &Binding) -> Value {
        use Template::*;
        let Window { start, end } = self.window;
        let (table, _, fields) = self.schema();
        let filter = format!(
            "| where TimeGenerated >= datetime({}) and TimeGenerated < datetime({})\n\
             | where _SubscriptionId =~ '{}' and _ResourceId =~ '{}'",
            utc(start),
            utc(end),
            b.subscription,
            b.resource_id
        );
        let input = match self.template {
            Trace(rank) => format!(
                "let selected = AppRequests {filter}
                    | where Success == false and isnotempty(OperationId)
                    | summarize latest=max(TimeGenerated) by OperationId
                    | order by latest desc, OperationId asc
                    | take 5
                    | serialize ordinal=row_number()
                    | where ordinal == {rank}
                    | project OperationId;
                selected
                | join kind=inner (
                    union isfuzzy=true
                        (AppRequests {filter} | project OperationId, ItemCount, Success, category='requests'),
                        (AppDependencies {filter} | project OperationId, ItemCount, Success, category='dependencies'),
                        (AppExceptions {filter} | project OperationId, ItemCount, Success=bool(null), category='exceptions')
                  ) on OperationId"
            ),
            Latency => format!("{table} {filter} | where DurationMs >= 0"),
            _ => format!("{table} {filter}"),
        };
        let series = match self.template {
            Failures => "'current'".into(),
            Compare => format!("iff(TimeGenerated < datetime({}), 'baseline', 'current')", utc(start + (end-start)/2)),
            Volume => format!("tostring(toint(datetime_diff('second', TimeGenerated, datetime({})) / {}))", utc(start), (end-start)/5),
            Trace(_) => "category".into(),
            Latency => "'latency'".into(),
            Dependencies => "case(DependencyType =~ 'HTTP', 'http', DependencyType =~ 'SQL', 'sql',
                DependencyType =~ 'gRPC', 'grpc', DependencyType in~ ('Azure blob', 'Azure table', 'Azure queue'), 'storage', 'other')".into(),
            Exceptions => "case(ExceptionType in~ ('System.TimeoutException', 'TimeoutError', 'java.util.concurrent.TimeoutException'), 'timeout',
                ExceptionType in~ ('System.Threading.Tasks.TaskCanceledException', 'System.OperationCanceledException'), 'cancelled',
                ExceptionType =~ 'System.Net.Http.HttpRequestException', 'http',
                ExceptionType in~ ('System.NullReferenceException', 'java.lang.NullPointerException'), 'null_reference', 'other')".into(),
        };
        let stats = match self.template {
            Exceptions => "",
            Latency => ", p50_ms=tolong(round(percentilew(DurationMs, weight, 50))),
                p95_ms=tolong(round(percentilew(DurationMs, weight, 95))),
                p99_ms=tolong(round(percentilew(DurationMs, weight, 99)))",
            // For a single correlated operation report only the spans actually observed.
            Trace(_) => ", failed=countif(Success == false), unknown=countif(isnull(Success))",
            Dependencies => ", failed=sumif(weight, Success == false), unknown=sumif(weight, isnull(Success))",
            _ => ", failed=sumif(weight, Success == false), unknown=sumif(weight, isnull(Success)),
                failed_500=sumif(weight, Success == false and ResultCode == '500'),
                failed_5xx=sumif(weight, Success == false and (toint(ResultCode) between (500 .. 599))),
                unlinked=sumif(weight, Success == false and isempty(OperationId))",
        };
        let query = format!(
            "{input}
             | extend weight=iff(ItemCount > 0, tolong(ItemCount), long(1))
             | summarize observed=count(), represented=sum(weight){stats} by series={series}
             | project series, {}
             | take 20",
            fields.join(", ")
        );
        json!({"query":query,"timespan":format!("{}/{}",utc(start),utc(end))})
    }

    pub(super) fn project(&self, raw: &Value) -> Result<Value, String> {
        use Template::*;
        let mut gaps = Vec::new();
        if !raw["error"].is_null() {
            if raw["error"]["code"] != "PartialError" {
                return Err(UNAVAILABLE.into());
            }
            gaps.push("service_partial");
        }
        let (source, series, fields) = self.schema();
        let tables = raw["tables"].as_array().ok_or(UNAVAILABLE)?;
        let mut primary = tables.iter().filter(|t| t["name"] == "PrimaryResult");
        let table = primary.next().ok_or(UNAVAILABLE)?;
        if primary.next().is_some() {
            return Err(INVALID.into());
        }
        if tables.len() > 1 {
            gaps.push("additional_tables_withheld");
        }
        let columns = table["columns"].as_array().ok_or(INVALID)?;
        if columns.len() != fields.len() + 1
            || columns[0]["name"] != "series"
            || columns[0]["type"] != "string"
            || columns[1..]
                .iter()
                .zip(fields)
                .any(|(c, field)| c["name"] != *field || c["type"] != "long")
        {
            return Err(INVALID.into());
        }
        let rows = table["rows"].as_array().ok_or(INVALID)?;
        if rows.len() > series.len() {
            return Err(INVALID.into());
        }
        let mut data = Map::new();
        let mut sampling = false;
        let mut unknown = false;
        for row in rows {
            let row = row
                .as_array()
                .filter(|r| r.len() == columns.len())
                .ok_or(INVALID)?;
            let label = row[0]
                .as_str()
                .filter(|s| series.contains(s))
                .ok_or(INVALID)?;
            let mut record = json!({});
            for (field, value) in fields.iter().zip(&row[1..]) {
                let n = value
                    .as_u64()
                    .filter(|n| *n <= 9_007_199_254_740_991)
                    .ok_or(INVALID)?;
                record[*field] = json!(n);
            }
            let count = |key: &str| record[key].as_u64().unwrap_or(0);
            let (observed, represented) = (count("observed"), count("represented"));
            if observed == 0 || represented < observed {
                return Err(INVALID.into());
            }
            sampling |= observed < represented;
            match self.template {
                Latency => {
                    if count("p50_ms") > count("p95_ms") || count("p95_ms") > count("p99_ms") {
                        return Err(INVALID.into());
                    }
                }
                Exceptions => {}
                Trace(_) => {
                    if count("failed") + count("unknown") > observed {
                        return Err(INVALID.into());
                    }
                    record = if label == "exceptions" {
                        json!({"observed":observed})
                    } else {
                        unknown |= count("unknown") != 0;
                        json!({"observed":observed,"failed":count("failed"),"unknown":count("unknown")})
                    };
                }
                _ => {
                    let (failed, missing) = (count("failed"), count("unknown"));
                    if failed + missing > represented
                        || count("failed_500") > count("failed_5xx")
                        || count("failed_5xx") > failed
                        || count("unlinked") > failed
                    {
                        return Err(INVALID.into());
                    }
                    unknown |= missing != 0;
                    let denominator = represented - missing;
                    record["known_outcomes"] = json!(denominator);
                    let percent = (denominator != 0)
                        .then(|| (failed as f64 * 10000.0 / denominator as f64).round() / 100.0);
                    record["failure_percent"] = json!(percent);
                }
            }
            if data.insert(label.into(), record).is_some() {
                return Err(INVALID.into());
            }
        }
        if data.is_empty() {
            gaps.push("no_matching_visible_telemetry");
        } else if matches!(self.template, Compare | Volume | Trace(_)) && data.len() != series.len()
        {
            gaps.push("missing_intervals_or_trace_categories");
        }
        if unknown {
            gaps.push("unknown_outcomes");
        }
        let mut result = json!({
            "service":"Azure Monitor Logs", "source":source, "resource_ref":"project", "window":self.window.bounds(),
            "partial":!gaps.is_empty(), "partial_reasons":gaps, "sampling_observed":sampling,
            "data":data, "coverage":"Visible telemetry only. Ingestion can lag. Represented counts use ItemCount; rates exclude unknown outcomes."
        });
        let Window { start, end } = self.window;
        match self.template {
            Compare => {
                let split = start + (end - start) / 2;
                result["baseline"] = Window { start, end: split }.bounds();
                result["current"] = Window { start: split, end }.bounds();
            }
            Volume => {
                result["interval_seconds"] = json!((end - start) / 5);
                result["interval_order"] =
                    json!("0 (oldest) to 4 (newest); absent intervals have no visible data.");
            }
            Trace(rank) => {
                result["operation_ref"] = json!(rank);
                result["coverage"] = json!("Observed spans only. Late ingestion can change ranks. Missing categories are not proof of absence; correlation is not causation.");
            }
            _ => {}
        }
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::super::fixture;
    use super::*;

    const NOW: u64 = 1_709_251_200;

    fn table(fields: &[&str], rows: Value) -> Value {
        let mut columns = vec![json!({"name":"series","type":"string"})];
        columns.extend(fields.iter().map(|s| json!({"name":s,"type":"long"})));
        json!({"tables":[{"name":"PrimaryResult","columns":columns,"rows":rows}]})
    }

    #[test]
    fn compares_adjacent_intervals_and_preserves_access_and_sampling_gaps() {
        let q = Query::parse("monitor_compare", &json!({"minutes":15}), NOW).unwrap();
        let body = q.body(&fixture());
        assert_eq!(
            body["timespan"],
            "2024-02-29T23:30:00Z/2024-03-01T00:00:00Z"
        );
        assert!(body["query"]
            .as_str()
            .unwrap()
            .contains("TimeGenerated < datetime(2024-02-29T23:45:00Z)"));
        let mut raw = table(REQUESTS, json!([["current", 8, 20, 5, 0, 3, 4, 1]]));
        raw["error"] = json!({"code":"PartialError","message":"private-message"});
        let result = q.project(&raw).unwrap();
        assert_eq!(
            result["baseline"]["end_utc"],
            result["current"]["start_utc"]
        );
        assert_eq!(result["data"]["current"]["failure_percent"], 25.0);
        assert_eq!(result["sampling_observed"], true);
        assert_eq!(result["partial"], true);
        assert!(result["data"].get("baseline").is_none());
        assert!(!result.to_string().contains("private-message"));
        raw["error"]["code"] = json!("Forbidden");
        assert!(q.project(&raw).is_err());
    }

    #[test]
    fn unknown_outcomes_are_not_counted_as_success_and_missing_rates_are_not_zero() {
        let q = Query::parse(
            "monitor_query_template",
            &json!({"template":"dependency_failures"}),
            NOW,
        )
        .unwrap();
        let raw = table(RATES, json!([["http", 4, 7, 2, 3], ["other", 2, 2, 0, 2]]));
        let result = q.project(&raw).unwrap();
        assert_eq!(result["data"]["http"]["known_outcomes"], 4);
        assert_eq!(result["data"]["http"]["failure_percent"], 50.0);
        assert_eq!(result["data"]["other"]["failure_percent"], Value::Null);
        assert_eq!(result["partial"], true);
        assert!(q
            .project(&table(RATES, json!([["http", 4, 4, 3, 3]])))
            .is_err());
    }

    #[test]
    fn trace_uses_a_bounded_server_side_rank_not_an_identifier() {
        for args in [
            json!({"operation_ref":"private-id"}),
            json!({"operation_ref":6}),
            json!({"operation_ref":1,"operation_id":"private-id"}),
            json!({}),
        ] {
            assert!(Query::parse("monitor_trace", &args, NOW).is_err());
        }
        let q = Query::parse("monitor_trace", &json!({"operation_ref":2}), NOW).unwrap();
        let b = fixture();
        let body = q.body(&b);
        let text = body["query"].as_str().unwrap();
        assert_eq!(text.matches(&b.resource_id).count(), 4);
        assert_eq!(text.matches("TimeGenerated >=").count(), 4);
        assert!(text.contains("ordinal == 2") && text.contains("on OperationId"));
        assert!(!text
            .rsplit("| project")
            .next()
            .unwrap()
            .contains("OperationId"));
        let raw = table(
            RATES,
            json!([["requests", 1, 10, 1, 0], ["dependencies", 3, 30, 2, 0]]),
        );
        let result = q.project(&raw).unwrap();
        assert_eq!(result["data"]["dependencies"]["failed"], 2);
        assert_eq!(result["partial"], true);
        assert!(result["data"]["requests"].get("represented").is_none());
    }

    #[test]
    fn refuses_unreviewed_queries_and_unexpected_or_inconsistent_metrics() {
        assert!(Query::parse(
            "monitor_query_template",
            &json!({"template":"AppTraces | take 5"}),
            NOW
        )
        .is_err());
        let q = Query::parse(
            "monitor_query_template",
            &json!({"template":"latency"}),
            NOW,
        )
        .unwrap();
        let mut raw = table(LATENCY, json!([["latency", 4, 4, 20, 50, 90]]));
        assert_eq!(q.project(&raw).unwrap()["data"]["latency"]["p95_ms"], 50);
        for bad in [json!(1000), json!("private-message"), json!(-1)] {
            raw["tables"][0]["rows"][0][4] = bad;
            assert_eq!(q.project(&raw).unwrap_err(), INVALID);
        }
        raw["tables"][0]["rows"][0][4] = json!(50);
        raw["tables"][0]["columns"][4]["name"] = json!("OperationId");
        assert_eq!(q.project(&raw).unwrap_err(), INVALID);
        assert!(q
            .project(&table(
                LATENCY,
                json!([["private-message", 4, 4, 20, 50, 90]])
            ))
            .is_err());
    }
}
