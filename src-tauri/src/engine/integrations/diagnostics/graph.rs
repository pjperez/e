use super::{utc, Binding, Window, BAD_ARGS};
use serde_json::{json, Value};

const INVALID: &str = "Unexpected Azure Resource Graph result; no resource data released.";
const LIMIT: usize = 20;
const TYPES: &str = "Microsoft.Insights/components Microsoft.OperationalInsights/workspaces
    Microsoft.Web/sites Microsoft.Web/sites/slots Microsoft.Web/serverfarms
    Microsoft.App/containerApps Microsoft.App/managedEnvironments Microsoft.ContainerService/managedClusters
    Microsoft.Compute/virtualMachines Microsoft.Compute/virtualMachineScaleSets
    Microsoft.ApiManagement/service Microsoft.CognitiveServices/accounts Microsoft.DocumentDB/databaseAccounts
    Microsoft.Sql/servers Microsoft.Sql/servers/databases Microsoft.KeyVault/vaults
    Microsoft.Network/virtualNetworks Microsoft.Network/applicationGateways Microsoft.Network/loadBalancers";
const REGIONS: &str = "global eastus eastus2 westus westus2 westus3 westcentralus centralus
    northcentralus southcentralus canadacentral canadaeast brazilsouth brazilsoutheast mexicocentral
    northeurope westeurope uksouth ukwest francecentral francesouth germanynorth germanywestcentral
    swedencentral swedensouth norwaywest norwayeast switzerlandnorth switzerlandwest polandcentral
    spaincentral italynorth austriaeast belgiumcentral denmarkeast eastasia southeastasia japaneast
    japanwest koreacentral koreasouth australiacentral australiacentral2 australiaeast australiasoutheast
    newzealandnorth centralindia southindia westindia jioindiacentral jioindiawest indonesiacentral
    malaysiawest southafricanorth southafricawest israelcentral uaecentral uaenorth qatarcentral";
const STATES: &str =
    "Accepted Pending Creating Updating Deleting Succeeded Failed Canceled Cancelled
    Running Starting Stopping Stopped Disabled Enabled Deallocated Provisioning Ready Unavailable";

fn known(value: &Value, allow: &'static str) -> Option<&'static str> {
    let text = value.as_str()?;
    allow
        .split_ascii_whitespace()
        .find(|s| s.eq_ignore_ascii_case(text))
}

#[derive(Clone, Copy)]
pub(super) enum Query {
    Find,
    Summary,
    Changes(Window),
}

impl Query {
    pub(super) fn parse(name: &str, args: &Value, now: u64) -> Result<Self, String> {
        let empty = args.as_object().is_some_and(|obj| obj.is_empty());
        match name {
            "azure_find_resources" if empty => Ok(Self::Find),
            "azure_resource_summary" if empty => Ok(Self::Summary),
            "azure_resource_changes" => Ok(Self::Changes(Window::parse(args, now, false, None)?)),
            _ => Err(BAD_ARGS.into()),
        }
    }

    pub(super) fn body(self, b: &Binding) -> Value {
        let scope = format!(
            "subscriptionId =~ '{}' and resourceGroup =~ '{}'",
            b.subscription, b.resource_group
        );
        let id = &b.resource_id;
        // Request one extra record to distinguish a full page from a truncated query.
        let (query, top) = match self {
            Self::Find | Self::Summary => {
                let states = if matches!(self, Self::Summary) {
                    ", provisioning=tostring(properties.provisioningState), runtime=tostring(properties.state)"
                } else {
                    ""
                };
                (format!(
                    "Resources | where {scope} and id =~ '{id}'
                     | project scoped_id=id, resource_type=type, location{states}
                     | take 2"
                ), 2)
            }
            Self::Changes(w) => (format!(
                "ResourceChanges
                 | where {scope} and tostring(properties.targetResourceId) =~ '{id}'
                 | extend stamp=todatetime(properties.changeAttributes.timestamp)
                 | where stamp >= datetime({}) and stamp < datetime({})
                 | order by stamp desc
                 | extend stateChange=properties.changes['properties.provisioningState']
                 | project scoped_id=tostring(properties.targetResourceId),
                    at_seconds=datetime_diff('second', stamp, datetime(1970-01-01)),
                    change_type=tostring(properties.changeType),
                    change_count=tolong(properties.changeAttributes.changesCount),
                    before_state=tostring(stateChange.previousValue), after_state=tostring(stateChange.newValue),
                    truncated=tostring(stateChange.isTruncated) =~ 'true',
                    sku_changed=isnotempty(properties.changes['sku.name']),
                    capacity_changed=isnotempty(properties.changes['sku.capacity']),
                    network_changed=isnotempty(properties.changes['properties.publicNetworkAccess'])
                 | take {}",
                utc(w.start), utc(w.end), LIMIT + 1
            ), LIMIT + 1),
        };
        json!({
            "subscriptions":[b.subscription], "query":query,
            "options":{"resultFormat":"objectArray","$top":top,"allowPartialScopes":false}
        })
    }

    pub(super) fn project(self, raw: &Value, b: &Binding) -> Result<Value, String> {
        if !raw["error"].is_null() {
            return Err(
                "Azure Resource Graph query unavailable. Check project read access.".into(),
            );
        }
        let rows = raw["data"].as_array().ok_or(INVALID)?;
        let total = raw["totalRecords"].as_u64().ok_or(INVALID)?;
        let count = rows.len() as u64;
        if raw["count"].as_u64() != Some(count) || total < count {
            return Err(INVALID.into());
        }
        if !matches!(self, Self::Changes(_)) && total > 1 {
            return Err("Ambiguous Resource Graph match for the project binding.".into());
        }
        let truncated = match &raw["resultTruncated"] {
            Value::Bool(v) => *v,
            Value::String(v) if v.eq_ignore_ascii_case("true") => true,
            Value::String(v) if v.eq_ignore_ascii_case("false") => false,
            _ => return Err(INVALID.into()),
        };
        let mut gaps = Vec::new();
        if truncated || !raw["$skipToken"].is_null() || count < total || rows.len() > LIMIT {
            gaps.push("truncated_or_paged");
        }
        if rows.is_empty() {
            gaps.push("no_matching_accessible_records");
        }
        let mut data = Vec::new();
        let mut withheld = false;
        for row in rows.iter().take(LIMIT) {
            if !row["scoped_id"]
                .as_str()
                .is_some_and(|id| id.eq_ignore_ascii_case(&b.resource_id))
            {
                return Err(INVALID.into());
            }
            let mut state = |key: &str| {
                let value = known(&row[key], STATES);
                withheld |= value.is_none() && row[key] != "";
                value
            };
            match self {
                Self::Find | Self::Summary => {
                    let resource_type = known(&row["resource_type"], TYPES);
                    let location = known(&row["location"], REGIONS);
                    let mut resource = json!({"resource_type":resource_type,"location":location});
                    if matches!(self, Self::Summary) {
                        resource["provisioning"] = json!(state("provisioning"));
                        resource["runtime"] = json!(state("runtime"));
                    }
                    withheld |= resource_type.is_none() || location.is_none();
                    data.push(resource);
                }
                Self::Changes(w) => {
                    let instant = row["at_seconds"]
                        .as_u64()
                        .filter(|t| (w.start..w.end).contains(t))
                        .ok_or(INVALID)?;
                    let kind = known(&row["change_type"], "Create Update Delete").ok_or(INVALID)?;
                    let count = row["change_count"]
                        .as_u64()
                        .filter(|n| *n <= u32::MAX.into())
                        .ok_or(INVALID)?;
                    let flag = |key: &str| row[key].as_bool().ok_or(INVALID);
                    let mut change = json!({
                        "at_utc":utc(instant), "change_type":kind, "change_count":count,
                        "sku_changed":flag("sku_changed")?, "capacity_changed":flag("capacity_changed")?,
                        "public_network_access_changed":flag("network_changed")?
                    });
                    if flag("truncated")? {
                        withheld = true;
                    } else {
                        change["provisioning_before"] = json!(state("before_state"));
                        change["provisioning_after"] = json!(state("after_state"));
                    }
                    data.push(change);
                }
            }
        }
        if withheld {
            gaps.push("unrecognized_or_truncated_metadata_withheld");
        }
        let mut result = json!({
            "source":"Azure Resource Graph / Resources", "resource_ref":"project",
            "coverage":"Only accessible matches for the bound ID. Visibility may be incomplete; absence does not establish nonexistence.",
            "partial":!gaps.is_empty(), "partial_reasons":gaps, "data":data
        });
        if let Self::Changes(w) = self {
            result["source"] = json!("Azure Resource Graph / ResourceChanges");
            result["window"] = w.bounds();
            result["limits"] = json!("Control plane only; 14-day retention. Records may lag. No deployed Git revision or causation can be inferred.");
        }
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::super::fixture;
    use super::*;

    fn page(rows: Vec<Value>) -> Value {
        json!({"totalRecords":rows.len(),"count":rows.len(),"data":rows,"resultTruncated":"false"})
    }

    #[test]
    fn inventory_is_bound_and_does_not_release_free_text_or_ids() {
        let b = fixture();
        let query = Query::parse("azure_resource_summary", &json!({}), 0).unwrap();
        let body = query.body(&b);
        assert_eq!(body["subscriptions"], json!([b.subscription]));
        let text = body["query"].as_str().unwrap();
        assert!(text.contains(&b.resource_id) && text.contains(&b.resource_group));
        assert!(Query::parse("azure_find_resources", &json!({"subscription":"other"}), 0).is_err());
        let row = json!({"scoped_id":b.resource_id,"resource_type":"microsoft.insights/components",
            "location":"eastus","provisioning":"Succeeded","runtime":"private-value","tags":{"key":"private-value"}});
        let result = query.project(&page(vec![row.clone()]), &b).unwrap();
        assert_eq!(result["data"][0]["provisioning"], "Succeeded");
        assert_eq!(result["partial"], true);
        assert!(!result.to_string().contains("private-value"));
        assert!(!result.to_string().contains(&b.subscription));
        assert!(query.project(&page(vec![row.clone(), row]), &b).is_err());
        assert!(query
            .project(&page(vec![json!({"scoped_id":"other"})]), &b)
            .is_err());
        assert_eq!(query.project(&page(vec![]), &b).unwrap()["partial"], true);
        assert!(query
            .project(&json!({"error":{"message":"private-value"}}), &b)
            .is_err());
    }

    #[test]
    fn changes_use_the_target_resource_and_report_incomplete_pages() {
        let b = fixture();
        let now = 1_709_251_200;
        let q = Query::parse("azure_resource_changes", &json!({}), now).unwrap();
        let body = q.body(&b);
        assert!(body["query"]
            .as_str()
            .unwrap()
            .contains(&format!("targetResourceId) =~ '{}'", b.resource_id)));
        let row = json!({"scoped_id":b.resource_id,"at_seconds":now-1,"change_type":"Update",
            "change_count":2,"before_state":"Updating","after_state":"Succeeded","truncated":false,
            "sku_changed":true,"capacity_changed":false,"network_changed":false,"changedBy":"private-value"});
        let mut raw = page(vec![row.clone()]);
        raw["$skipToken"] = json!("private-value");
        let result = q.project(&raw, &b).unwrap();
        assert_eq!(result["data"][0]["at_utc"], "2024-02-29T23:59:59Z");
        assert_eq!(result["partial"], true);
        assert!(!result.to_string().contains("private-value"));
        raw["data"][0]["at_seconds"] = json!(now);
        assert!(q.project(&raw, &b).is_err());
        let full = q.project(&page(vec![row; LIMIT + 1]), &b).unwrap();
        assert_eq!(full["data"].as_array().unwrap().len(), LIMIT);
        assert!(full.to_string().len() <= 8192);
        assert_eq!(full["partial"], true);
    }
}
