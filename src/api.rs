//! Minimal Laravel Cloud API client (JSON:API over https://cloud.laravel.com/api).

use crate::model::{
    Application, Deployment, EnvDetails, Environment, FailedJob, Instance, Metric, Metrics, Period,
    Runtime, Series,
};
use anyhow::{Context, Result, bail};
use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde::de::DeserializeOwned;

const BASE: &str = "https://cloud.laravel.com/api";

/// HTTP 404, e.g. an environment that was deleted since the last topology load.
#[derive(Debug)]
pub struct NotFound;

impl std::fmt::Display for NotFound {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("404 Not Found")
    }
}

impl std::error::Error for NotFound {}

pub fn is_not_found(e: &anyhow::Error) -> bool {
    e.downcast_ref::<NotFound>().is_some()
}

#[derive(Deserialize)]
struct Page<T> {
    data: Vec<Resource<T>>,
    #[serde(default)]
    links: Option<Links>,
    #[serde(default)]
    included: Vec<serde_json::Value>,
}

/// Status of the environment included in a deployments page (none without deployments).
fn included_status(included: &[serde_json::Value], env_id: &str) -> Option<String> {
    included
        .iter()
        .find(|r| r["type"] == "environments" && r["id"] == env_id)?["attributes"]["status"]
        .as_str()
        .map(str::to_string)
}

#[derive(Deserialize)]
struct Links {
    next: Option<String>,
}

#[derive(Deserialize)]
struct Resource<T> {
    id: String,
    attributes: T,
    #[serde(default)]
    relationships: Relationships,
}

#[derive(Deserialize, Default)]
struct Relationships {
    #[serde(default, rename = "primaryDomain")]
    primary_domain: Option<Relationship>,
}

#[derive(Deserialize)]
struct Relationship {
    data: Option<Identifier>,
}

#[derive(Deserialize)]
struct Identifier {
    id: String,
}

#[derive(Deserialize)]
struct AppAttrs {
    name: String,
    #[serde(default)]
    repository: Option<RepoAttrs>,
}

#[derive(Deserialize)]
struct RepoAttrs {
    #[serde(default)]
    default_branch: Option<String>,
    /// `owner/name` on the source provider.
    #[serde(default)]
    full_name: Option<String>,
}

#[derive(Deserialize)]
struct EnvAttrs {
    name: String,
    #[serde(default)]
    status: String,
    #[serde(default)]
    vanity_domain: Option<String>,
}

#[derive(Deserialize)]
struct DomainAttrs {
    name: String,
    #[serde(default, rename = "type")]
    kind: String,
    #[serde(default)]
    hostname_status: String,
}

/// Hostnames to open: verified custom domains with the primary one first, then the
/// laravel.cloud domain. Wildcard domains have no single page to open.
fn site_domains(
    primary: Option<&str>,
    domains: Vec<Resource<DomainAttrs>>,
    vanity: Option<String>,
) -> Vec<String> {
    let mut custom: Vec<_> = domains
        .into_iter()
        .filter(|d| d.attributes.hostname_status == "verified" && d.attributes.kind != "wildcard")
        .collect();
    custom.sort_by_key(|d| Some(d.id.as_str()) != primary);
    let mut out: Vec<String> = custom.into_iter().map(|d| d.attributes.name).collect();
    out.extend(vanity.filter(|d| !d.is_empty()));
    out.dedup();
    out
}

#[derive(Deserialize)]
struct DeployAttrs {
    #[serde(default)]
    status: String,
    #[serde(default)]
    branch_name: String,
    #[serde(default)]
    commit_hash: String,
    #[serde(default)]
    commit_message: String,
    commit_author: Option<String>,
    failure_reason: Option<String>,
    started_at: Option<DateTime<Utc>>,
    finished_at: Option<DateTime<Utc>>,
    #[serde(default)]
    php_major_version: Option<serde_json::Value>,
    #[serde(default)]
    node_version: Option<serde_json::Value>,
    #[serde(default)]
    uses_octane: Option<bool>,
    #[serde(default)]
    uses_hibernation: Option<bool>,
}

/// A version that may come as a string or a number; empty means unknown.
fn version(v: Option<serde_json::Value>) -> Option<String> {
    match v? {
        serde_json::Value::String(s) => Some(s),
        serde_json::Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
    .map(|s| s.trim().to_string())
    .filter(|s| !s.is_empty())
}

fn to_deployment(r: Resource<DeployAttrs>) -> Deployment {
    let a = r.attributes;
    Deployment {
        id: r.id,
        status: a.status,
        branch: a.branch_name,
        commit_hash: a.commit_hash,
        commit_message: a.commit_message,
        commit_author: a.commit_author,
        failure_reason: a.failure_reason,
        started_at: a.started_at,
        finished_at: a.finished_at,
        runtime: Runtime {
            php: version(a.php_major_version),
            node: version(a.node_version),
            octane: a.uses_octane.unwrap_or(false),
            hibernation: a.uses_hibernation.unwrap_or(false),
        },
    }
}

#[derive(Deserialize)]
struct InstanceAttrs {
    #[serde(default, rename = "type")]
    kind: String,
}

#[derive(Deserialize)]
struct FailedJobAttrs {
    name: Option<String>,
    queue: Option<String>,
    attempts: Option<i64>,
    exception: Option<String>,
    failed_at: Option<DateTime<Utc>>,
}

fn to_instance(r: Resource<InstanceAttrs>) -> Instance {
    Instance {
        id: r.id,
        kind: r.attributes.kind,
    }
}

fn to_failed_job(instance_id: &str, r: Resource<FailedJobAttrs>) -> FailedJob {
    let a = r.attributes;
    FailedJob {
        name: a.name.unwrap_or_else(|| r.id.clone()),
        id: r.id,
        instance_id: instance_id.to_string(),
        queue: a.queue,
        attempts: a.attempts.unwrap_or(0),
        exception: a.exception.filter(|e| !e.trim().is_empty()),
        failed_at: a.failed_at,
    }
}

/// Pick the newest deployment from a list page. The API does not document its sort
/// order, so rank by start (or finish) time. A deployment that has not started is
/// the newest only while it is still on its way (pending, queued): one that was
/// rejected before starting must not outrank every later deployment. Ties keep the
/// API's order (earlier in the list wins).
fn newest(deps: Vec<Deployment>) -> Option<Deployment> {
    let n = deps.len();
    deps.into_iter()
        .enumerate()
        .max_by_key(|(i, d)| {
            let rank = match d.started_at.or(d.finished_at) {
                Some(t) => (1, t),
                None if d.phase() == crate::model::Phase::Building => (2, DateTime::<Utc>::MAX_UTC),
                None => (0, DateTime::<Utc>::MIN_UTC),
            };
            (rank, n - i)
        })
        .map(|(_, d)| d)
}

#[derive(Deserialize)]
struct MetricsResp {
    data: std::collections::HashMap<String, serde_json::Value>,
}

#[derive(Deserialize)]
struct RawMetric {
    #[serde(default)]
    labels: Vec<String>,
    #[serde(default)]
    data: Vec<RawPoint>,
    #[serde(default)]
    average: Vec<Option<f64>>,
    total: Option<f64>,
    /// Top of the metric's scale: 1 for CPU and memory, which Cloud reports as
    /// fractions (0.13 = 13 %).
    max: Option<f64>,
}

#[derive(Deserialize)]
struct RawPoint {
    #[serde(default)]
    y: Vec<Option<f64>>,
}

/// A metric is `{"error": true}` when Cloud could not read it. `percent` metrics
/// (CPU, memory) reported as fractions (scale max 1) are converted to percent.
fn parse_metric(v: Option<&serde_json::Value>, percent: bool) -> Option<Metric> {
    let v = v?;
    if v.get("error").is_some() {
        return None;
    }
    let raw: RawMetric = serde_json::from_value(v.clone()).ok()?;
    let k = if percent && raw.max.is_some_and(|m| m <= 1.0) {
        100.0
    } else {
        1.0
    };
    let n = raw
        .labels
        .len()
        .max(raw.data.iter().map(|p| p.y.len()).max().unwrap_or(0));
    let series = (0..n)
        .map(|i| Series {
            label: raw.labels.get(i).cloned().unwrap_or_default(),
            points: raw
                .data
                .iter()
                .filter_map(|p| p.y.get(i).copied().flatten())
                .map(|y| y * k)
                .collect(),
            average: raw.average.get(i).copied().flatten().map(|a| a * k),
        })
        .collect();
    Some(Metric {
        series,
        total: raw.total,
    })
}

fn parse_metrics(resp: MetricsResp, period: Period) -> Metrics {
    let d = &resp.data;
    Metrics {
        period,
        cpu: parse_metric(d.get("cpu_usage"), true),
        memory: parse_metric(d.get("memory_usage"), true),
        requests: parse_metric(d.get("http_response_count"), false),
        replicas: parse_metric(d.get("replica_count"), false),
        workers: parse_metric(d.get("web_workers_count"), false),
    }
}

/// Locate `environment_variables: [{key, value}]` in an environment response.
/// The OpenAPI schema for this field is malformed, so search the attributes
/// (and one level of nesting) rather than relying on an exact path.
fn find_variables(v: &serde_json::Value) -> Option<Vec<(String, String)>> {
    fn as_vars(v: &serde_json::Value) -> Option<Vec<(String, String)>> {
        v.as_array()?
            .iter()
            .map(|e| {
                Some((
                    e.get("key")?.as_str()?.to_string(),
                    match e.get("value")? {
                        serde_json::Value::String(s) => s.clone(),
                        serde_json::Value::Null => String::new(),
                        other => other.to_string(),
                    },
                ))
            })
            .collect()
    }
    let attrs = v.pointer("/data/attributes")?;
    if let Some(found) = attrs.get("environment_variables").and_then(as_vars) {
        return Some(found);
    }
    attrs
        .as_object()?
        .values()
        .find_map(|inner| inner.get("environment_variables").and_then(as_vars))
}

/// Prefer the API's `message` (plus first validation error) over raw JSON.
fn api_error(body: &str) -> String {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(body) else {
        return crate::model::truncate(body, 300);
    };
    let mut msg = v
        .get("message")
        .and_then(|m| m.as_str())
        .unwrap_or_default()
        .to_string();
    if let Some(first) = v
        .get("errors")
        .and_then(|e| e.as_object())
        .and_then(|e| e.values().next())
        .and_then(|e| e.get(0))
        .and_then(|e| e.as_str())
        && !msg.contains(first)
    {
        msg = format!("{msg} {first}");
    }
    if msg.trim().is_empty() {
        crate::model::truncate(body, 300)
    } else {
        msg.trim().to_string()
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct LogQuery {
    pub from: String,
    pub to: String,
    #[serde(default)]
    pub query: String,
    #[serde(default)]
    pub kind: Option<String>,
    #[serde(default)]
    pub cursor: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Usage {
    pub currency: String,
    pub spend_cents: i64,
    pub bandwidth_pct: Option<i64>,
    /// Extra cost for bandwidth beyond the plan's allowance.
    pub bandwidth_cost_cents: i64,
    pub credits: Option<(i64, i64)>,
    /// (threshold, remaining percentage)
    pub alert: Option<(i64, i64)>,
    pub applications: Vec<(String, i64)>,
    /// The billing period the spend is for, e.g. `Dec 11 – Jan 10`.
    pub period: Option<String>,
}

fn parse_usage(v: &serde_json::Value) -> Option<Usage> {
    let i = |p: &str| v.pointer(p).and_then(|x| x.as_i64());
    let summary = v.pointer("/data/summary")?;
    let applications = v
        .pointer("/data/application_totals/applications")
        .and_then(|a| a.as_array())
        .map(|apps| {
            apps.iter()
                .filter_map(|a| {
                    // `identifier` is the application id; the rest are fallbacks.
                    let name = ["identifier", "name", "application_name", "application"]
                        .iter()
                        .find_map(|k| a.get(*k).and_then(|n| n.as_str()))?;
                    let cents = ["total_cost_cents", "cost_cents"]
                        .iter()
                        .find_map(|k| a.get(*k).and_then(|n| n.as_i64()))?;
                    Some((name.to_string(), cents))
                })
                .collect()
        })
        .unwrap_or_default();
    Some(Usage {
        currency: v
            .pointer("/meta/currency")
            .and_then(|c| c.as_str())
            .unwrap_or("USD")
            .to_string(),
        spend_cents: summary.get("current_spend_cents")?.as_i64()?,
        bandwidth_pct: i("/data/summary/bandwidth/usage_percentage"),
        bandwidth_cost_cents: i("/data/summary/bandwidth/cost_cents").unwrap_or(0),
        credits: i("/data/summary/credits/used_cents").zip(i("/data/summary/credits/total_cents")),
        alert: i("/data/summary/alert/threshold_cents")
            .zip(i("/data/summary/alert/remaining_percentage")),
        applications,
        period: parse_usage_period(v),
    })
}

/// `meta.period` indexes `meta.available_periods`, each `{from, to}` as `Dec 11`.
fn parse_usage_period(v: &serde_json::Value) -> Option<String> {
    let i = v
        .pointer("/meta/period")
        .and_then(|p| p.as_u64())
        .unwrap_or(0) as usize;
    let p = v.pointer("/meta/available_periods")?.get(i)?;
    let t = |k: &str| p.get(k)?.as_str().filter(|s| !s.is_empty());
    Some(format!("{} – {}", t("from")?, t("to")?))
}

pub fn fmt_money(cents: i64, currency: &str) -> String {
    let symbol = match currency.to_ascii_uppercase().as_str() {
        "USD" => "$",
        "EUR" => "€",
        "GBP" => "£",
        _ => "",
    };
    let amount = format!("{:.2}", cents as f64 / 100.0);
    if symbol.is_empty() {
        format!("{amount} {currency}")
    } else {
        format!("{symbol}{amount}")
    }
}

/// `lc-menubar/0.1.0 (macOS 27.2; arm64)`: product, version and platform only.
/// Short label for a request that got no response.
fn network_reason(e: &reqwest::Error) -> &'static str {
    if e.is_timeout() {
        "Timed out"
    } else if e.is_connect() {
        "Can't connect"
    } else {
        "Network error"
    }
}

pub fn user_agent() -> String {
    // Computed once: `sw_vers` is a subprocess.
    static UA: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    UA.get_or_init(|| {
        format!(
            "lc-menubar/{} (macOS {}; {})",
            env!("CARGO_PKG_VERSION"),
            macos_version().unwrap_or_else(|| "unknown".into()),
            std::env::consts::ARCH
        )
    })
    .clone()
}

fn macos_version() -> Option<String> {
    let out = std::process::Command::new("sw_vers")
        .arg("-productVersion")
        .output()
        .ok()?;
    let v = String::from_utf8(out.stdout).ok()?.trim().to_string();
    (!v.is_empty()).then_some(v)
}

#[derive(Clone)]
pub struct Client {
    http: reqwest::Client,
    token: String,
}

impl Client {
    pub fn new(token: String) -> Result<Self> {
        let http = reqwest::Client::builder()
            .user_agent(user_agent())
            .timeout(std::time::Duration::from_secs(20))
            .build()?;
        Ok(Self { http, token })
    }

    /// Errors start with the reason (status or network failure), then the path, so the
    /// part that matters survives truncation in the menu.
    async fn get<T: DeserializeOwned>(&self, url: &str) -> Result<T> {
        let path = url.strip_prefix(BASE).unwrap_or(url);
        let resp = match self
            .http
            .get(url)
            .bearer_auth(&self.token)
            .header("Accept", "application/json")
            .send()
            .await
        {
            Ok(r) => r,
            Err(e) => {
                let reason = network_reason(&e);
                return Err(anyhow::Error::new(e).context(format!("{reason} (GET {path})")));
            }
        };
        let status = resp.status();
        if status == reqwest::StatusCode::UNAUTHORIZED {
            bail!("Unauthorized: check your API token");
        }
        if status == reqwest::StatusCode::NOT_FOUND {
            return Err(anyhow::Error::new(NotFound).context(format!("404 (GET {path})")));
        }
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            bail!(
                "{status} (GET {path}): {}",
                crate::model::truncate(&body, 200)
            );
        }
        resp.json().await.with_context(|| format!("decoding {url}"))
    }

    async fn get_all<T: DeserializeOwned>(&self, path: &str) -> Result<Vec<Resource<T>>> {
        let mut url = format!("{BASE}{path}");
        let mut out = vec![];
        for _ in 0..20 {
            let page: Page<T> = self.get(&url).await?;
            out.extend(page.data);
            match page.links.and_then(|l| l.next) {
                // The token goes with every request: only follow links to the API.
                Some(next) if next.starts_with(&format!("{BASE}/")) => url = next,
                Some(next) => bail!("unexpected pagination link: {next}"),
                None => break,
            }
        }
        Ok(out)
    }

    /// Applications and their environments (without deployments).
    pub async fn topology(&self) -> Result<Vec<Application>> {
        let apps = self.get_all::<AppAttrs>("/applications").await?;
        let mut out = vec![];
        for app in apps {
            let envs = self
                .get_all::<EnvAttrs>(&format!(
                    "/applications/{}/environments?include=primaryDomain",
                    app.id
                ))
                .await?;
            let mut environments = vec![];
            for e in envs {
                // Custom domains are optional: without them the site still opens on
                // its laravel.cloud domain.
                let domains = self
                    .get_all::<DomainAttrs>(&format!("/environments/{}/domains", e.id))
                    .await
                    .unwrap_or_default();
                let primary = e.relationships.primary_domain.and_then(|r| r.data);
                environments.push(Environment {
                    domains: site_domains(
                        primary.as_ref().map(|p| p.id.as_str()),
                        domains,
                        e.attributes.vanity_domain,
                    ),
                    id: e.id,
                    name: e.attributes.name,
                    status: e.attributes.status,
                    latest: None,
                    metrics: None,
                    details: None,
                    recent_branches: vec![],
                });
            }
            out.push(Application {
                id: app.id.clone(),
                account: String::new(),
                org: String::new(),
                name: app.attributes.name,
                default_branch: app
                    .attributes
                    .repository
                    .as_ref()
                    .and_then(|r| r.default_branch.clone()),
                repository: app
                    .attributes
                    .repository
                    .as_ref()
                    .and_then(|r| r.full_name.clone())
                    .filter(|n| n.contains('/')),
                environments,
            });
        }
        Ok(out)
    }

    /// The newest deployment, the branches of the recent ones (newest first), and the
    /// environment's current status.
    pub async fn latest_deployment(
        &self,
        env_id: &str,
    ) -> Result<(Option<Deployment>, Vec<String>, Option<String>)> {
        let page: Page<DeployAttrs> = self
            .get(&format!(
                "{BASE}/environments/{env_id}/deployments?include=environment"
            ))
            .await?;
        let status = included_status(&page.included, env_id);
        let deps: Vec<Deployment> = page.data.into_iter().map(to_deployment).collect();
        let mut by_time: Vec<&Deployment> = deps.iter().collect();
        by_time.sort_by_key(|d| std::cmp::Reverse(d.started_at.or(d.finished_at)));
        let mut branches: Vec<String> = vec![];
        for d in by_time {
            if !d.branch.is_empty() && !branches.contains(&d.branch) && branches.len() < 8 {
                branches.push(d.branch.clone());
            }
        }
        Ok((newest(deps), branches, status))
    }

    /// Point the environment at another branch (applies to the next deployment).
    pub async fn set_branch(&self, env_id: &str, branch: &str) -> Result<()> {
        let url = format!("{BASE}/environments/{env_id}");
        let resp = self
            .http
            .patch(&url)
            .bearer_auth(&self.token)
            .header("Accept", "application/json")
            .json(&serde_json::json!({ "branch": branch }))
            .send()
            .await
            .with_context(|| format!("PATCH {url}"))?;
        let status = resp.status();
        if !status.is_success() {
            let text = resp.text().await.unwrap_or_default();
            bail!("{status}: {}", api_error(&text));
        }
        Ok(())
    }

    pub async fn metrics(&self, env_id: &str, period: Period) -> Result<Metrics> {
        let resp: MetricsResp = self
            .get(&format!(
                "{BASE}/environments/{env_id}/metrics?period={}",
                period.as_str()
            ))
            .await?;
        Ok(parse_metrics(resp, period))
    }

    pub async fn variables(&self, env_id: &str) -> Result<Vec<(String, String)>> {
        let v: serde_json::Value = self.get(&format!("{BASE}/environments/{env_id}")).await?;
        find_variables(&v).context("response did not contain environment_variables")
    }

    async fn post_json(&self, url: &str, body: serde_json::Value) -> Result<()> {
        let resp = self
            .http
            .post(url)
            .bearer_auth(&self.token)
            .header("Accept", "application/json")
            .json(&body)
            .send()
            .await
            .with_context(|| format!("POST {url}"))?;
        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            bail!("{status}: {}", api_error(&body));
        }
        Ok(())
    }

    /// Insert or update variables (matched by key).
    pub async fn set_variables(&self, env_id: &str, vars: &[(String, String)]) -> Result<()> {
        let url = format!("{BASE}/environments/{env_id}/variables");
        for chunk in vars.chunks(200) {
            let variables: Vec<_> = chunk
                .iter()
                .map(|(k, v)| serde_json::json!({ "key": k, "value": v }))
                .collect();
            self.post_json(
                &url,
                serde_json::json!({ "method": "set", "variables": variables }),
            )
            .await?;
        }
        Ok(())
    }

    pub async fn delete_variables(&self, env_id: &str, keys: &[String]) -> Result<()> {
        if keys.is_empty() {
            return Ok(());
        }
        let url = format!("{BASE}/environments/{env_id}/variables/delete");
        self.post_json(&url, serde_json::json!({ "keys": keys }))
            .await
    }

    pub async fn organization(&self) -> Result<String> {
        let v: serde_json::Value = self.get(&format!("{BASE}/meta/organization")).await?;
        v.pointer("/data/attributes/name")
            .and_then(|n| n.as_str())
            .map(str::to_string)
            .context("organization response without a name")
    }

    pub async fn usage(&self) -> Result<Usage> {
        let v: serde_json::Value = self.get(&format!("{BASE}/usage")).await?;
        parse_usage(&v).context("unexpected /usage response")
    }

    /// One page of environment logs between `from` and `to` (RFC 3339).
    pub async fn logs(&self, env_id: &str, q: &LogQuery) -> Result<serde_json::Value> {
        let mut url = reqwest::Url::parse(&format!("{BASE}/environments/{env_id}/logs"))?;
        {
            let mut p = url.query_pairs_mut();
            p.append_pair("from", &q.from).append_pair("to", &q.to);
            if !q.query.trim().is_empty() {
                p.append_pair("query", q.query.trim());
            }
            if let Some(t) = q.kind.as_deref().filter(|t| !t.is_empty()) {
                p.append_pair("type", t);
            }
            if let Some(c) = q.cursor.as_deref().filter(|c| !c.is_empty()) {
                p.append_pair("cursor", c);
            }
        }
        self.get(url.as_str()).await
    }

    pub async fn run_command(&self, env_id: &str, command: &str) -> Result<serde_json::Value> {
        let url = format!("{BASE}/environments/{env_id}/commands");
        self.post_value(&url, serde_json::json!({ "command": command }))
            .await
    }

    /// Build and deploy steps of a deployment, passed to the log window as is:
    /// `data.{build,deploy}.{available, steps[{status, description, output, duration_ms}]}`.
    pub async fn deployment_log(&self, id: &str) -> Result<serde_json::Value> {
        self.get(&format!("{BASE}/deployments/{id}/logs")).await
    }

    pub async fn command(&self, id: &str) -> Result<serde_json::Value> {
        self.get(&format!("{BASE}/commands/{id}")).await
    }

    pub async fn commands(&self, env_id: &str) -> Result<serde_json::Value> {
        self.get(&format!("{BASE}/environments/{env_id}/commands"))
            .await
    }

    /// Start a stopped environment, which also deploys it. Returns a human-readable outcome.
    pub async fn start_environment(&self, env_id: &str) -> Result<String> {
        let url = format!("{BASE}/environments/{env_id}/start");
        let started = self.post_value(&url, serde_json::json!({})).await?;
        Ok(if started["data"]["type"] == "queuedDeployments" {
            "Environment starting. Deployment queued until resources are ready".into()
        } else {
            "Environment starting".into()
        })
    }

    /// Instances of an environment and the failed jobs of its managed queues.
    pub async fn env_details(&self, env_id: &str) -> Result<EnvDetails> {
        let instances = self
            .get_all::<InstanceAttrs>(&format!("/environments/{env_id}/instances"))
            .await?;
        let instances: Vec<Instance> = instances.into_iter().map(to_instance).collect();
        let mut failed_jobs = vec![];
        for i in instances.iter().filter(|i| i.kind == "managed_queue") {
            match self
                .get_all::<FailedJobAttrs>(&format!("/instances/{}/failed-jobs", i.id))
                .await
            {
                Ok(jobs) => failed_jobs.extend(jobs.into_iter().map(|j| to_failed_job(&i.id, j))),
                Err(e) => eprintln!("failed jobs for {}: {e:#}", i.id),
            }
        }
        failed_jobs.sort_by_key(|j| std::cmp::Reverse(j.failed_at));
        Ok(EnvDetails {
            instances,
            failed_jobs,
        })
    }

    pub async fn retry_failed_job(&self, instance_id: &str, job_id: &str) -> Result<()> {
        let url = format!("{BASE}/instances/{instance_id}/failed-jobs/{job_id}/retry");
        self.post_value(&url, serde_json::json!({}))
            .await
            .map(|_| ())
    }

    pub async fn delete_failed_job(&self, instance_id: &str, job_id: &str) -> Result<()> {
        self.delete(&format!(
            "{BASE}/instances/{instance_id}/failed-jobs/{job_id}"
        ))
        .await
    }

    /// Delete every job of a managed queue that failed before `before`. The API
    /// answers 202 and deletes in the background.
    pub async fn delete_failed_jobs_before(
        &self,
        instance_id: &str,
        before: DateTime<Utc>,
    ) -> Result<()> {
        let before = before.to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        // RFC 3339 in UTC (`2026-11-19T10:00:00Z`) needs no escaping in a query.
        self.delete(&format!(
            "{BASE}/instances/{instance_id}/failed-jobs?failedBefore={before}"
        ))
        .await
    }

    async fn delete(&self, url: &str) -> Result<()> {
        let resp = self
            .http
            .delete(url)
            .bearer_auth(&self.token)
            .header("Accept", "application/json")
            .send()
            .await
            .with_context(|| format!("DELETE {url}"))?;
        let status = resp.status();
        if !status.is_success() {
            let text = resp.text().await.unwrap_or_default();
            bail!("{status}: {}", api_error(&text));
        }
        Ok(())
    }

    pub async fn stop_environment(&self, env_id: &str) -> Result<()> {
        let url = format!("{BASE}/environments/{env_id}/stop");
        self.post_value(&url, serde_json::json!({}))
            .await
            .map(|_| ())
    }

    pub async fn purge_edge_cache(&self, env_id: &str) -> Result<()> {
        let url = format!("{BASE}/environments/{env_id}/purge-edge-cache");
        self.post_value(&url, serde_json::json!({}))
            .await
            .map(|_| ())
    }

    async fn post_value(&self, url: &str, body: serde_json::Value) -> Result<serde_json::Value> {
        let resp = self
            .http
            .post(url)
            .bearer_auth(&self.token)
            .header("Accept", "application/json")
            .json(&body)
            .send()
            .await
            .with_context(|| format!("POST {url}"))?;
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            bail!("{status}: {}", api_error(&text));
        }
        Ok(serde_json::from_str(&text).unwrap_or(serde_json::Value::Null))
    }

    /// Trigger a deployment. Returns a human-readable outcome.
    pub async fn deploy(&self, env_id: &str) -> Result<String> {
        let url = format!("{BASE}/environments/{env_id}/deployments");
        let resp = self
            .http
            .post(&url)
            .bearer_auth(&self.token)
            .header("Accept", "application/json")
            .send()
            .await?;
        let status = resp.status();
        if status == reqwest::StatusCode::ACCEPTED {
            return Ok("Deployment queued until resources are ready".into());
        }
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            bail!("{status}: {}", crate::model::truncate(&body, 200));
        }
        Ok("Deployment started".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_deployment_page_and_picks_newest() {
        let json = r#"{
          "data": [
            {"id":"dep-old","type":"deployments","attributes":{
              "status":"deployment.succeeded","branch_name":"main","commit_hash":"1111111aaaa",
              "commit_message":"old","commit_author":null,"failure_reason":null,
              "started_at":"2026-11-10T10:00:00Z","finished_at":"2026-11-10T10:02:00Z"}},
            {"id":"dep-new","type":"deployments","attributes":{
              "status":"build.running","branch_name":"main","commit_hash":"2222222bbbb",
              "commit_message":"new","commit_author":"max","failure_reason":null,
              "started_at":"2026-11-11T10:00:00Z","finished_at":null}}
          ],
          "links": {"next": null},
          "meta": {"current_page": 1}
        }"#;
        let page: Page<DeployAttrs> = serde_json::from_str(json).unwrap();
        let d = newest(page.data.into_iter().map(to_deployment).collect()).unwrap();
        assert_eq!(d.id, "dep-new");
        assert_eq!(d.short_hash(), "2222222");
    }

    #[test]
    fn pending_deployment_without_start_is_newest() {
        let mk = |id: &str, started: Option<&str>| Deployment {
            id: id.into(),
            status: "pending".into(),
            branch: String::new(),
            commit_hash: String::new(),
            commit_message: String::new(),
            commit_author: None,
            failure_reason: None,
            started_at: started.map(|s| s.parse().unwrap()),
            finished_at: None,
            runtime: Default::default(),
        };
        let d = newest(vec![mk("a", Some("2026-11-11T10:00:00Z")), mk("b", None)]).unwrap();
        assert_eq!(d.id, "b");
        assert!(newest(vec![]).is_none());
    }

    #[test]
    fn rejected_deployment_without_start_does_not_stick() {
        let mk = |id: &str, status: &str, started: Option<&str>| Deployment {
            id: id.into(),
            status: status.into(),
            branch: String::new(),
            commit_hash: String::new(),
            commit_message: String::new(),
            commit_author: None,
            failure_reason: Some("Deployments are temporarily disabled".into()),
            started_at: started.map(|s| s.parse().unwrap()),
            finished_at: None,
            runtime: Default::default(),
        };
        // An attempt rejected before it started, then a successful deploy.
        let d = newest(vec![
            mk("ok", "deployment.succeeded", Some("2026-11-11T12:00:00Z")),
            mk("rejected", "failed", None),
        ])
        .unwrap();
        assert_eq!(d.id, "ok");
        // Without any times, the API's order decides.
        let d = newest(vec![
            mk("first", "failed", None),
            mk("second", "failed", None),
        ])
        .unwrap();
        assert_eq!(d.id, "first");
    }

    #[test]
    fn parses_metrics_with_errors_and_series() {
        let json = r#"{"data":{
            "cpu_usage":{"labels":["web"],"data":[{"x":"10:00","y":[12.5]},{"x":"10:01","y":[null]},{"x":"10:02","y":[20]}],
                         "average":[16.25],"min":0,"max":100},
            "memory_usage":{"error":true},
            "http_response_count":{"labels":["2xx","5xx"],"data":[{"x":"10:00","y":[100,1]}],
                         "total":101,"average":[100,1],"min":0,"max":100},
            "replica_count":{"labels":[],"data":[{"x":"10:00","y":[2]}],"average":[2],"min":0,"max":3}
          },"meta":{"period":"1h","available_periods":["1h"]}}"#;
        let m = parse_metrics(serde_json::from_str(json).unwrap(), Period::H1);
        let cpu = m.cpu.unwrap();
        assert_eq!(cpu.series[0].label, "web");
        assert_eq!(cpu.series[0].points, vec![12.5, 20.0]);
        assert!(m.memory.is_none());
        let req = m.requests.unwrap();
        assert_eq!(req.total, Some(101.0));
        assert_eq!(req.series[1].label, "5xx");
        assert_eq!(m.replicas.unwrap().series[0].points, vec![2.0]);
        assert!(m.workers.is_none());
    }

    /// Cloud reports CPU and memory as fractions of 1 (as the cloud CLI shows).
    #[test]
    fn fractional_cpu_and_memory_become_percent() {
        let json = r#"{"data":{
            "cpu_usage":{"labels":["App"],"data":[{"x":"13:15","y":[0.0725]},{"x":"13:17","y":[0.1321]}],
                         "average":[0.1262],"min":0,"max":1},
            "memory_usage":{"labels":["App"],"data":[{"x":"13:15","y":[0.1373]}],"average":[0.1399],"min":0,"max":1},
            "replica_count":{"labels":["App"],"data":[{"x":"13:15","y":[1]}],"average":[1],"min":0,"max":10}
          }}"#;
        let m = parse_metrics(serde_json::from_str(json).unwrap(), Period::H1);
        let cpu = m.cpu.unwrap();
        assert!((cpu.series[0].points[1] - 13.21).abs() < 1e-9);
        assert!((cpu.series[0].average.unwrap() - 12.62).abs() < 1e-9);
        assert!((m.memory.unwrap().series[0].points[0] - 13.73).abs() < 1e-9);
        // Counts are never scaled.
        assert_eq!(m.replicas.unwrap().series[0].points, vec![1.0]);
    }

    #[test]
    fn finds_variables_top_level_or_nested() {
        let flat = serde_json::json!({"data":{"id":"e","attributes":{"name":"p",
            "environment_variables":[{"key":"APP_ENV","value":"production"},{"key":"N","value":null}]}}});
        assert_eq!(
            find_variables(&flat).unwrap(),
            vec![
                ("APP_ENV".into(), "production".into()),
                ("N".into(), String::new())
            ]
        );
        let nested = serde_json::json!({"data":{"attributes":{"name":"p",
            "":{"environment_variables":[{"key":"A","value":"1"}]}}}});
        assert_eq!(
            find_variables(&nested).unwrap(),
            vec![("A".into(), "1".into())]
        );
        let none = serde_json::json!({"data":{"attributes":{"name":"p"}}});
        assert!(find_variables(&none).is_none());
    }

    #[test]
    fn parses_usage() {
        let v = serde_json::json!({"data":{"summary":{"current_spend_cents":1234,
            "bandwidth":{"cost_cents":0,"usage_percentage":42,"allowance_bytes":1},
            "credits":null,"alert":{"threshold_cents":5000,"remaining_percentage":75}},
            "application_totals":{"total_cost_cents":1000,"application_count":1,
              "applications":[{"name":"Shop","total_cost_cents":1000},{"weird":true}]}},
            "meta":{"currency":"EUR","period":0,"available_periods":[],"last_updated_at":"x"}});
        let u = parse_usage(&v).unwrap();
        assert_eq!(u.spend_cents, 1234);
        assert_eq!(u.bandwidth_pct, Some(42));
        assert_eq!(u.bandwidth_cost_cents, 0);
        assert_eq!(u.credits, None);
        assert_eq!(u.alert, Some((5000, 75)));
        assert_eq!(u.applications, vec![("Shop".to_string(), 1000)]);
        assert_eq!(u.period, None);
        assert_eq!(fmt_money(u.spend_cents, &u.currency), "€12.34");
        assert_eq!(fmt_money(5, "CHF"), "0.05 CHF");
    }

    #[test]
    fn reads_environment_status_from_deployments_page() {
        let page: Page<DeployAttrs> = serde_json::from_value(serde_json::json!({
            "data":[{"id":"d","type":"deployments","attributes":{"status":"deployment.succeeded"}}],
            "included":[{"id":"env-1","type":"environments","attributes":{"status":"stopped"}}]}))
        .unwrap();
        let status = |id| included_status(&page.included, id);
        assert_eq!(status("env-1").as_deref(), Some("stopped"));
        assert_eq!(status("env-2"), None);
    }

    #[test]
    fn parses_runtime_instances_jobs() {
        let d: Resource<DeployAttrs> = serde_json::from_value(serde_json::json!({"id":"d",
            "attributes":{"status":"deployment.succeeded","php_major_version":"8.4",
              "node_version":22,"uses_octane":true,"uses_hibernation":null}}))
        .unwrap();
        let r = to_deployment(d).runtime;
        assert_eq!(r.summary(), "PHP 8.4 · Node 22 · Octane");

        let i: Resource<InstanceAttrs> = serde_json::from_value(serde_json::json!({"id":"i",
            "attributes":{"name":"web","type":"app","size":"flex-1gb","scaling_type":"auto",
              "min_replicas":1,"max_replicas":3,"scaling_cpu_threshold_percentage":70,
              "paused":false}}))
        .unwrap();
        let i = to_instance(i);
        assert_eq!((i.id.as_str(), i.kind.as_str()), ("i", "app"));

        let j: Resource<FailedJobAttrs> = serde_json::from_value(serde_json::json!({"id":"j",
            "attributes":{"name":"App\\Jobs\\Sync","queue":"default","attempts":3,
              "exception":"Boom","failed_at":"2026-11-16T10:00:00Z"}}))
        .unwrap();
        let j = to_failed_job("i2", j);
        assert_eq!((j.instance_id.as_str(), j.attempts), ("i2", 3));
    }

    #[test]
    fn usage_applications_by_identifier() {
        let v = serde_json::json!({"data":{"summary":{"current_spend_cents":1},
            "application_totals":{"applications":[{"identifier":"shop","total_cost_cents":900}]}},
            "meta":{}});
        assert_eq!(
            parse_usage(&v).unwrap().applications,
            vec![("shop".to_string(), 900)]
        );
    }

    #[test]
    fn parses_usage_period() {
        let v = serde_json::json!({"data":{"summary":{"current_spend_cents":1}},
            "meta":{"period":1,"available_periods":[
              {"from":"Dec 11","to":"Jan 10"},
              {"from":"Nov 11","to":"Dec 10"}]}});
        assert_eq!(
            parse_usage(&v).unwrap().period.as_deref(),
            Some("Nov 11 – Dec 10")
        );
    }

    #[test]
    fn user_agent_names_product_version_platform() {
        let ua = user_agent();
        assert!(
            ua.starts_with(&format!("lc-menubar/{} (macOS ", env!("CARGO_PKG_VERSION"))),
            "{ua}"
        );
        assert!(
            ua.ends_with(&format!("; {})", std::env::consts::ARCH)),
            "{ua}"
        );
    }

    #[test]
    fn api_errors_are_readable() {
        assert_eq!(
            api_error(
                r#"{"message":"The command field is required.","errors":{"command":["The command field is required."]}}"#
            ),
            "The command field is required."
        );
        assert_eq!(
            api_error(r#"{"message":"Invalid.","errors":{"keys":["Missing: FOO"]}}"#),
            "Invalid. Missing: FOO"
        );
        assert_eq!(api_error("oops"), "oops");
    }

    #[test]
    fn parses_environments_with_missing_optional_fields() {
        let json = r#"{"data":[{"id":"env-1","type":"environments",
            "attributes":{"name":"production","status":"running","vanity_domain":"shop.laravel.cloud"}}]}"#;
        let page: Page<EnvAttrs> = serde_json::from_str(json).unwrap();
        assert_eq!(
            page.data[0].attributes.vanity_domain.as_deref(),
            Some("shop.laravel.cloud")
        );
        assert!(page.links.is_none());
    }

    #[test]
    fn site_domains_put_the_primary_first_and_skip_unusable_ones() {
        let envs: Page<EnvAttrs> = serde_json::from_str(
            r#"{"data":[{"id":"env-1","attributes":{"name":"production","vanity_domain":"shop.laravel.cloud"},
            "relationships":{"primaryDomain":{"data":{"type":"domains","id":"d-2"}}}}]}"#,
        )
        .unwrap();
        let domains: Page<DomainAttrs> = serde_json::from_str(
            r#"{"data":[
            {"id":"d-1","attributes":{"name":"old.example.com","type":"root","hostname_status":"verified"}},
            {"id":"d-2","attributes":{"name":"example.com","type":"root","hostname_status":"verified"}},
            {"id":"d-3","attributes":{"name":"new.example.com","type":"root","hostname_status":"pending"}},
            {"id":"d-4","attributes":{"name":"*.example.com","type":"wildcard","hostname_status":"verified"}}]}"#,
        )
        .unwrap();
        let env = envs.data.into_iter().next().unwrap();
        let primary = env.relationships.primary_domain.and_then(|r| r.data);
        assert_eq!(
            site_domains(
                primary.as_ref().map(|p| p.id.as_str()),
                domains.data,
                env.attributes.vanity_domain
            ),
            ["example.com", "old.example.com", "shop.laravel.cloud"]
        );
    }
}
