//! Background polling thread: owns API polling for every connected organization
//! and pushes merged snapshots to the UI.

use crate::api::{Client, Usage};
use crate::model::{self, Application, EnvDetails, Metrics, Phase, Snapshot};
use crate::settings::{Settings, Shared};
use crate::system;
use chrono::Utc;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{Semaphore, mpsc};

/// Retry after a single failed poll.
const FAST: Duration = Duration::from_secs(10);
const TOPOLOGY_TTL: Duration = Duration::from_secs(5 * 60);
const METRICS_TTL: Duration = Duration::from_secs(60);
const USAGE_TTL: Duration = Duration::from_secs(10 * 60);
const DETAILS_TTL: Duration = Duration::from_secs(2 * 60);
/// Requests in flight at once, so a poll with many environments isn't a burst.
const MAX_CONCURRENT: usize = 4;

/// Run `f` once a request slot is free.
async fn limited<F: std::future::Future>(slots: Arc<Semaphore>, f: F) -> F::Output {
    let _permit = slots.acquire_owned().await;
    f.await
}

/// (account id, token)
pub type Credentials = Vec<(String, String)>;

#[derive(Debug)]
pub enum Command {
    /// Poll now. `true` also reloads apps/environments and usage.
    Refresh {
        topology: bool,
    },
    SetAccounts(Credentials),
    /// Settings changed: re-render, and refetch metrics if needed.
    SettingsChanged,
}

pub fn spawn(
    accounts: Credentials,
    settings: Shared,
    on_snapshot: impl Fn(Snapshot) + Send + 'static,
) -> mpsc::UnboundedSender<Command> {
    let (tx, rx) = mpsc::unbounded_channel();
    std::thread::Builder::new()
        .name("poller".into())
        .spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("tokio runtime");
            rt.block_on(Poller::new(accounts, settings).run(rx, on_snapshot));
        })
        .expect("spawn poller");
    tx
}

struct Org {
    name: String,
    apps: Vec<Application>,
    at: Instant,
}

struct Poller {
    accounts: Credentials,
    settings: Shared,
    orgs: HashMap<String, Org>,
    usage: HashMap<String, (Usage, Instant)>,
    /// Metrics per (environment, range), so switching back to a range is instant.
    metrics: HashMap<(String, crate::model::Period), (Metrics, Instant)>,
    /// Instances and failed jobs per environment.
    details: HashMap<String, (EnvDetails, Instant)>,
    prev_index: Option<HashMap<String, (String, Phase)>>,
    /// Failed job ids per environment at the last poll.
    prev_jobs: HashMap<String, HashSet<String>>,
    last: Snapshot,
    /// Polls in a row that failed. The first failure is retried quietly.
    failures: u32,
    slots: Arc<Semaphore>,
}

impl Poller {
    fn new(accounts: Credentials, settings: Shared) -> Self {
        Self {
            accounts,
            settings,
            orgs: HashMap::new(),
            usage: HashMap::new(),
            metrics: HashMap::new(),
            details: HashMap::new(),
            prev_index: None,
            prev_jobs: HashMap::new(),
            last: Snapshot::default(),
            failures: 0,
            slots: Arc::new(Semaphore::new(MAX_CONCURRENT)),
        }
    }

    fn settings(&self) -> Settings {
        self.settings.read().unwrap().clone()
    }

    async fn run(
        mut self,
        mut rx: mpsc::UnboundedReceiver<Command>,
        on_snapshot: impl Fn(Snapshot),
    ) {
        let mut poll_api = true;
        loop {
            let settings = self.settings();
            let wait = if self.accounts.is_empty() {
                on_snapshot(Snapshot {
                    error: Some(
                        "No organization connected. Open Settings to add an API token".into(),
                    ),
                    ..Default::default()
                });
                None
            } else {
                let mut snap = if poll_api {
                    let snap = self.poll(&settings).await;
                    self.notify(&snap, &settings);
                    snap
                } else {
                    self.last.clone()
                };
                if poll_api {
                    let failed = snap.error.is_some() || !snap.org_errors.is_empty();
                    self.failures = if failed { self.failures + 1 } else { 0 };
                    if self.failures == 1 {
                        // A single failure (e.g. right after wake) is not shown.
                        snap.error = None;
                        snap.org_errors.clear();
                    }
                }
                snap.hidden = settings.hidden_in(&snap.apps);
                self.last = snap.clone();
                let normal = Duration::from_secs(settings.refresh_secs);
                let wait = if self.failures == 1 {
                    FAST
                } else if self.failures > 1 {
                    // Back off while the API fails (rate limits, outages).
                    normal.max(Duration::from_secs(120))
                } else if snap.any_building() {
                    Duration::from_secs(settings.deploy_refresh_secs)
                } else {
                    normal
                };
                on_snapshot(snap);
                Some(wait)
            };

            let cmd = match wait {
                Some(d) => tokio::select! {
                    _ = tokio::time::sleep(d) => None,
                    c = rx.recv() => c,
                },
                None => rx.recv().await,
            };

            poll_api = true;
            match cmd {
                None => {}
                Some(Command::Refresh { topology }) => {
                    if topology {
                        self.orgs.clear();
                        self.usage.clear();
                    }
                    self.metrics.clear();
                    self.details.clear();
                }
                Some(Command::SettingsChanged) => {
                    let s = self.settings();
                    let period_changed = self.last.all_environments().any(|(_, e)| {
                        e.metrics
                            .as_ref()
                            .is_some_and(|m| m.period != s.metrics_period)
                    });
                    if s.metrics_enabled && (period_changed || !self.has_metrics(&s)) {
                        // Fast path: show cached data for the new range right away,
                        // then fetch only metrics (no deployments, no topology).
                        self.publish_metrics(&s, &on_snapshot);
                        self.fetch_metrics(&s, false).await;
                        self.publish_metrics(&s, &on_snapshot);
                    }
                    poll_api = (s.show_spend || s.show_spend_in_menu_bar) && self.usage.is_empty();
                }
                Some(Command::SetAccounts(accounts)) => {
                    self.accounts = accounts;
                    self.orgs.clear();
                    self.usage.clear();
                    self.metrics.clear();
                    self.details.clear();
                    self.prev_index = None;
                    self.prev_jobs.clear();
                    self.last = Snapshot::default();
                    self.failures = 0;
                }
            }
        }
    }

    fn has_metrics(&self, s: &Settings) -> bool {
        self.metrics.keys().any(|(_, p)| *p == s.metrics_period)
    }

    /// Fill each environment's metrics from the cache for the current range. When a
    /// range is not cached yet, keep what is shown (the UI marks it as loading).
    fn with_cached_metrics(&self, s: &Settings, mut snap: Snapshot) -> Snapshot {
        for env in snap.apps.iter_mut().flat_map(|a| a.environments.iter_mut()) {
            if let Some((m, _)) = self.metrics.get(&(env.id.clone(), s.metrics_period)) {
                env.metrics = Some(m.clone());
            }
        }
        snap
    }

    fn publish_metrics(&mut self, s: &Settings, on_snapshot: &impl Fn(Snapshot)) {
        let mut snap = self.with_cached_metrics(s, self.last.clone());
        snap.hidden = s.hidden_in(&snap.apps);
        self.last = snap.clone();
        on_snapshot(snap);
    }

    /// Fetch metrics for visible environments concurrently. `only_stale` skips
    /// entries younger than the TTL (normal polling); a range switch fetches all
    /// that are missing or stale.
    async fn fetch_metrics(&mut self, s: &Settings, _only_stale: bool) {
        let period = s.metrics_period;
        let clients: HashMap<String, Client> = self
            .accounts
            .iter()
            .filter_map(|(a, t)| Client::new(t.clone()).ok().map(|c| (a.clone(), c)))
            .collect();
        let mut jobs = tokio::task::JoinSet::new();
        for (app, env) in self.last.all_environments() {
            if s.is_hidden(app, env) {
                continue;
            }
            let fresh = self
                .metrics
                .get(&(env.id.clone(), period))
                .is_some_and(|(_, at)| at.elapsed() < METRICS_TTL);
            if fresh {
                continue;
            }
            if let Some(c) = clients.get(&app.account) {
                let (c, id) = (c.clone(), env.id.clone());
                let slots = self.slots.clone();
                jobs.spawn(
                    async move { (id.clone(), limited(slots, c.metrics(&id, period)).await) },
                );
            }
        }
        while let Some(res) = jobs.join_next().await {
            match res {
                Ok((id, Ok(m))) => {
                    self.metrics.insert((id, period), (m, Instant::now()));
                }
                Ok((id, Err(e))) => eprintln!("metrics for {id}: {e:#}"),
                Err(e) => eprintln!("metrics task: {e}"),
            }
        }
    }

    fn notify(&mut self, snap: &Snapshot, settings: &Settings) {
        if snap.apps.is_empty() {
            return;
        }
        let mut visible = snap.clone();
        visible.hidden = settings.hidden_in(&snap.apps);
        for n in model::notices(self.prev_index.as_ref(), &visible) {
            let wanted = match n.phase {
                Phase::Building => settings.notify_started,
                Phase::Succeeded => settings.notify_succeeded,
                Phase::Failed => settings.notify_failed,
                Phase::Cancelled => settings.notify_cancelled,
                Phase::Unknown => false,
            };
            if wanted {
                tokio::task::spawn_blocking(move || system::notify(&n.title, &n.body));
            }
        }
        if settings.notify_failed_jobs {
            for n in model::job_notices(&self.prev_jobs, &visible) {
                tokio::task::spawn_blocking(move || system::notify(&n.title, &n.body));
            }
        }
        self.prev_index = Some(snap.index());
        self.prev_jobs = snap.job_index();
    }

    async fn poll(&mut self, settings: &Settings) -> Snapshot {
        let mut org_errors = vec![];
        let mut apps: Vec<Application> = vec![];
        let mut clients: HashMap<String, Client> = HashMap::new();

        for (account, token) in self.accounts.clone() {
            let client = match Client::new(token) {
                Ok(c) => c,
                Err(e) => {
                    org_errors.push((account.clone(), e.to_string()));
                    continue;
                }
            };
            let stale = self
                .orgs
                .get(&account)
                .is_none_or(|o| o.at.elapsed() > TOPOLOGY_TTL);
            if stale {
                let (name, topo) = tokio::join!(client.organization(), client.topology());
                match topo {
                    Ok(mut list) => {
                        let name = name.unwrap_or_else(|_| fallback_name(settings, &account));
                        for a in &mut list {
                            a.account = account.clone();
                            a.org = name.clone();
                        }
                        self.orgs.insert(
                            account.clone(),
                            Org {
                                name,
                                apps: list,
                                at: Instant::now(),
                            },
                        );
                    }
                    Err(e) => {
                        let name = self
                            .orgs
                            .get(&account)
                            .map(|o| o.name.clone())
                            .unwrap_or_else(|| fallback_name(settings, &account));
                        org_errors.push((name, format!("{e:#}")));
                    }
                }
            }
            if let Some(org) = self.orgs.get(&account) {
                apps.extend(org.apps.iter().cloned());
            }
            if (settings.show_spend || settings.show_spend_in_menu_bar)
                && self
                    .usage
                    .get(&account)
                    .is_none_or(|(_, at)| at.elapsed() > USAGE_TTL)
            {
                match client.usage().await {
                    Ok(u) => {
                        self.usage.insert(account.clone(), (u, Instant::now()));
                    }
                    Err(e) => eprintln!("usage for {account}: {e:#}"),
                }
            }
            clients.insert(account, client);
        }

        let previous: HashMap<String, model::Deployment> = self
            .last
            .all_environments()
            .filter_map(|(_, e)| e.latest.clone().map(|d| (e.id.clone(), d)))
            .collect();

        let visible: Vec<(String, Client)> = apps
            .iter()
            .flat_map(|a| a.environments.iter().map(move |e| (a, e)))
            .filter(|(a, e)| !settings.is_hidden(a, e))
            .filter_map(|(a, e)| clients.get(&a.account).map(|c| (e.id.clone(), c.clone())))
            .collect();

        let mut deploys = tokio::task::JoinSet::new();
        for (id, c) in &visible {
            let (c, id) = (c.clone(), id.clone());
            let slots = self.slots.clone();
            deploys
                .spawn(async move { (id.clone(), limited(slots, c.latest_deployment(&id)).await) });
        }
        let mut metric_jobs = tokio::task::JoinSet::new();
        if settings.metrics_enabled {
            let period = settings.metrics_period;
            for (id, c) in &visible {
                let fresh = self
                    .metrics
                    .get(&(id.clone(), period))
                    .is_some_and(|(_, at)| at.elapsed() < METRICS_TTL);
                if !fresh {
                    let (c, id) = (c.clone(), id.clone());
                    let slots = self.slots.clone();
                    metric_jobs.spawn(async move {
                        (id.clone(), limited(slots, c.metrics(&id, period)).await)
                    });
                }
            }
        }

        let mut detail_jobs = tokio::task::JoinSet::new();
        for (id, c) in &visible {
            let fresh = self
                .details
                .get(id)
                .is_some_and(|(_, at)| at.elapsed() < DETAILS_TTL);
            if !fresh {
                let (c, id) = (c.clone(), id.clone());
                let slots = self.slots.clone();
                detail_jobs
                    .spawn(async move { (id.clone(), limited(slots, c.env_details(&id)).await) });
            }
        }

        let previous_branches: HashMap<String, Vec<String>> = self
            .last
            .all_environments()
            .map(|(_, e)| (e.id.clone(), e.recent_branches.clone()))
            .collect();
        let mut latest = HashMap::new();
        let mut statuses: HashMap<String, String> = HashMap::new();
        let mut branches: HashMap<String, Vec<String>> = HashMap::new();
        let mut error = None;
        let mut gone: HashSet<String> = HashSet::new();
        while let Some(res) = deploys.join_next().await {
            match res {
                Ok((id, Ok((d, b, status)))) => {
                    branches.insert(id.clone(), b);
                    if let Some(status) = status {
                        statuses.insert(id.clone(), status);
                    }
                    latest.insert(id, d);
                }
                // Deleted since the topology was loaded: drop it, not an error.
                Ok((id, Err(e))) if crate::api::is_not_found(&e) => {
                    gone.insert(id);
                }
                Ok((id, Err(e))) => {
                    error.get_or_insert_with(|| format!("{e:#}"));
                    latest.insert(id.clone(), previous.get(&id).cloned());
                }
                Err(e) => {
                    error.get_or_insert_with(|| e.to_string());
                }
            }
        }
        while let Some(res) = metric_jobs.join_next().await {
            match res {
                Ok((id, Ok(m))) => {
                    self.metrics.insert((id, m.period), (m, Instant::now()));
                }
                // Metrics are best-effort (e.g. hibernating envs): log, keep old values.
                Ok((id, Err(e))) => eprintln!("metrics for {id}: {e:#}"),
                Err(e) => eprintln!("metrics task: {e}"),
            }
        }

        while let Some(res) = detail_jobs.join_next().await {
            match res {
                Ok((id, Ok(d))) => {
                    self.details.insert(id, (d, Instant::now()));
                }
                // Best-effort like metrics: keep what was shown.
                Ok((id, Err(e))) => eprintln!("details for {id}: {e:#}"),
                Err(e) => eprintln!("details task: {e}"),
            }
        }

        if !gone.is_empty() {
            for org in self.orgs.values_mut() {
                remove_environments(&mut org.apps, &gone);
            }
            remove_environments(&mut apps, &gone);
            self.metrics.retain(|(id, _), _| !gone.contains(id));
            self.details.retain(|id, _| !gone.contains(id));
        }

        for env in self
            .orgs
            .values_mut()
            .flat_map(|o| o.apps.iter_mut())
            .chain(apps.iter_mut())
            .flat_map(|a| a.environments.iter_mut())
        {
            if let Some(status) = statuses.get(&env.id) {
                env.status = status.clone();
            }
        }

        for env in apps.iter_mut().flat_map(|a| a.environments.iter_mut()) {
            env.details = self.details.get(&env.id).map(|(d, _)| d.clone());
            env.latest = latest
                .remove(&env.id)
                .unwrap_or_else(|| previous.get(&env.id).cloned());
            env.recent_branches = branches
                .remove(&env.id)
                .or_else(|| previous_branches.get(&env.id).cloned())
                .unwrap_or_default();
            env.metrics = settings
                .metrics_enabled
                .then(|| {
                    self.metrics
                        .get(&(env.id.clone(), settings.metrics_period))
                        .map(|(m, _)| m.clone())
                })
                .flatten();
        }

        let usage = if settings.show_spend || settings.show_spend_in_menu_bar {
            self.accounts
                .iter()
                .filter_map(|(account, _)| {
                    let (u, _) = self.usage.get(account)?;
                    let name = self
                        .orgs
                        .get(account)
                        .map(|o| o.name.clone())
                        .unwrap_or_else(|| fallback_name(settings, account));
                    Some((account.clone(), name, u.clone()))
                })
                .collect()
        } else {
            vec![]
        };

        if error.is_none()
            && let Some((org, e)) = org_errors.first()
        {
            error = Some(format!("{org}: {e}"));
        }

        Snapshot {
            apps,
            error,
            fetched_at: Some(Utc::now()),
            hidden: Default::default(),
            usage,
            org_errors,
        }
    }
}

/// Remove deleted environments, and applications left without any.
fn remove_environments(apps: &mut Vec<Application>, gone: &HashSet<String>) {
    apps.retain_mut(|a| {
        let before = a.environments.len();
        a.environments.retain(|e| !gone.contains(&e.id));
        a.environments.len() == before || !a.environments.is_empty()
    });
}

fn fallback_name(settings: &Settings, account: &str) -> String {
    settings
        .accounts
        .iter()
        .find(|a| a.id == account)
        .map(|a| a.name.clone())
        .unwrap_or_else(|| "Laravel Cloud".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Environment;

    fn app(id: &str, envs: &[&str]) -> Application {
        Application {
            id: id.into(),
            account: String::new(),
            org: String::new(),
            name: id.into(),
            default_branch: None,
            repository: None,
            environments: envs
                .iter()
                .map(|e| Environment {
                    id: (*e).into(),
                    name: (*e).into(),
                    status: String::new(),
                    domains: vec![],
                    latest: None,
                    metrics: None,
                    details: None,
                    recent_branches: vec![],
                })
                .collect(),
        }
    }

    #[test]
    fn removes_deleted_environments_and_emptied_apps() {
        let mut apps = vec![app("a", &["a1", "a2"]), app("b", &["b1"]), app("c", &[])];
        let gone = HashSet::from(["a2".to_string(), "b1".to_string()]);
        remove_environments(&mut apps, &gone);
        let ids: Vec<(&str, usize)> = apps
            .iter()
            .map(|a| (a.id.as_str(), a.environments.len()))
            .collect();
        assert_eq!(ids, [("a", 1), ("c", 0)]);
    }
}
