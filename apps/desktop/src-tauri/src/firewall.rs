use std::collections::BTreeMap;
use std::io::Write;
use std::path::PathBuf;

use conxol_ssh::SshConnection;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::sync::{Arc, Mutex, Weak};
use tauri::{AppHandle, Manager, State, WebviewUrl, WebviewWindow, WebviewWindowBuilder};
use uuid::Uuid;
use zeroize::Zeroizing;

use crate::ssh::SshManager;
use crate::workspace_lock::WorkspaceLock;

#[path = "firewall_rules.rs"]
mod rules;
#[path = "firewall_ufw.rs"]
mod ufw;
use rules::RuleDraft;

type ElevationSlot = Mutex<Option<Zeroizing<String>>>;

#[derive(Default)]
struct Elevations {
    generation: u64,
    slots: Vec<Weak<ElevationSlot>>,
}

pub(crate) struct FirewallConnection {
    elevations: Arc<Mutex<Elevations>>,
    captures: PathBuf,
}

impl FirewallConnection {
    pub(crate) fn new(captures: PathBuf) -> Self {
        Self {
            elevations: Arc::default(),
            captures,
        }
    }

    pub(crate) fn clear_elevation(&self) {
        let mut elevations = self
            .elevations
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        elevations.generation = elevations.generation.wrapping_add(1);
        for slot in elevations.slots.drain(..).filter_map(|slot| slot.upgrade()) {
            if let Ok(mut password) = slot.lock() {
                password.take();
            }
        }
    }
}

fn require_unlocked(workspace: &WorkspaceLock) -> Result<(), String> {
    if workspace.is_locked() {
        return Err("Unlock the workspace to inspect the firewall.".into());
    }
    Ok(())
}

const WINDOW_PREFIX: &str = "firewall-view-";

fn require_target(window: &WebviewWindow, terminal_id: &str) -> Result<(), String> {
    if window.label().strip_prefix(WINDOW_PREFIX) == Some(terminal_id) {
        return Ok(());
    }
    Err("This Firewall window is assigned to a different SSH session.".into())
}

#[tauri::command]
pub(crate) async fn firewall_window_open(
    app: AppHandle,
    window: WebviewWindow,
    manager: State<'_, SshManager>,
    workspace: State<'_, WorkspaceLock>,
    terminal_id: String,
    theme: String,
) -> Result<(), String> {
    if window.label() != "main" || cfg!(any(target_os = "android", target_os = "ios")) {
        return Err("Open Firewall from the desktop workspace.".into());
    }
    require_unlocked(&workspace)?;
    let id = Uuid::parse_str(&terminal_id).map_err(|_| "Invalid SSH session ID.")?;
    let label = format!("{WINDOW_PREFIX}{id}");
    let host = manager
        .run_firewall(&terminal_id, |connection| async move {
            Ok(connection.peer().0.to_owned())
        })
        .await?;
    require_unlocked(&workspace)?;
    if let Some(existing) = app.get_webview_window(&label) {
        return existing.set_focus().map_err(|error| error.to_string());
    }
    let theme = match theme.as_str() {
        "light" => "light",
        "dark" => "dark",
        _ => "system",
    };
    WebviewWindowBuilder::new(
        &app,
        &label,
        WebviewUrl::App(format!("index.html?firewall-view&theme={theme}").into()),
    )
    .title(format!("Firewall — {host}"))
    .inner_size(1080.0, 700.0)
    .min_inner_size(340.0, 360.0)
    .build()
    .map(|_| ())
    .or_else(|error| {
        app.get_webview_window(&label)
            .map_or(Err(error), |existing| existing.set_focus())
    })
    .map_err(|error| error.to_string())
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct FirewallWindowContext {
    terminal_id: String,
    server: String,
}

#[tauri::command]
pub(crate) async fn firewall_window_context(
    window: WebviewWindow,
    manager: State<'_, SshManager>,
) -> Result<FirewallWindowContext, String> {
    let terminal_id = window
        .label()
        .strip_prefix(WINDOW_PREFIX)
        .ok_or("Invalid Firewall window.")?
        .to_owned();
    let server = manager
        .run_firewall(&terminal_id, |connection| async move {
            Ok(connection.peer().0.to_owned())
        })
        .await?;
    Ok(FirewallWindowContext {
        terminal_id,
        server,
    })
}

fn saved_elevation(
    connection: &SshConnection,
    workspace: &WorkspaceLock,
) -> Result<Option<Zeroizing<String>>, String> {
    let password = connection
        .firewall_elevation()
        .lock()
        .map_err(|_| "Firewall elevation unavailable.")?;
    require_unlocked(workspace)?;
    Ok(password.clone())
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct FirewallSnapshot {
    backend: &'static str,
    elevated: bool,
    sudo_required: bool,
    probes: BTreeMap<&'static str, Probe>,
    chains: Vec<FirewallChain>,
    groups: Vec<Value>,
    ufw_config: Option<ufw::Config>,
}

#[derive(Serialize)]
struct Probe {
    status: u32,
    output: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct FirewallChain {
    family: String,
    table: String,
    name: String,
    hook: Option<String>,
    policy: Option<String>,
    filter: bool,
    reorder_revision: Option<String>,
    edit_revision: Option<String>,
    rules: Vec<FirewallRule>,
}

#[derive(Serialize)]
struct FirewallRule {
    handle: u64,
    expressions: Value,
    comment: Option<String>,
    packets: Option<String>,
    bytes: Option<String>,
    draft: Option<RuleDraft>,
}

const PROBES: [&str; 10] = [
    "ufw",
    "nft",
    "iptables",
    "ip6tables",
    "iptablesNft",
    "ip6tablesNft",
    "iptablesLegacy",
    "ip6tablesLegacy",
    "ufwAdded",
    "ufwIpv6",
];

fn parse_report(report: &str) -> Result<FirewallSnapshot, String> {
    let mut probes = BTreeMap::new();
    let mut sudo_required = false;
    let mut lines = report.lines();
    for name in PROBES {
        let begin = format!("__CONXOL_FIREWALL_BEGIN_{name}__");
        let end = format!("__CONXOL_FIREWALL_END_{name}_");
        if !lines.by_ref().any(|line| line == begin) {
            return Err(format!("Missing remote firewall probe: {name}"));
        }
        let mut output = String::new();
        let status = loop {
            let line = lines
                .next()
                .ok_or_else(|| format!("Incomplete remote firewall probe: {name}"))?;
            if line == "__CONXOL_FIREWALL_SUDO_REQUIRED__" {
                sudo_required = true;
                continue;
            }
            if let Some(status) = line
                .strip_prefix(&end)
                .and_then(|line| line.strip_suffix("__"))
            {
                break status
                    .parse()
                    .map_err(|_| format!("Invalid remote firewall probe: {name}"))?;
            }
            output.push_str(line);
            output.push('\n');
        };
        probes.insert(
            name,
            Probe {
                status,
                output: output.trim().to_owned(),
            },
        );
    }
    let mut chains = Vec::new();
    let mut groups = Vec::new();
    let mut indexes = BTreeMap::new();
    let nft = &probes["nft"];
    let mut tables = Vec::new();
    let mut ufw_chains = false;
    if nft.status == 0 {
        let ruleset: Value = serde_json::from_str(&nft.output)
            .map_err(|error| format!("Invalid nftables ruleset: {error}"))?;
        let entries = ruleset["nftables"]
            .as_array()
            .ok_or("Missing nftables ruleset")?;
        let mut named_counters = BTreeMap::new();
        for entry in entries {
            if let Some(counter) = entry.get("counter") {
                let key = (
                    field(counter, "family")?,
                    field(counter, "table")?,
                    field(counter, "name")?,
                );
                named_counters.insert(key, counter);
            }
            if let Some(set) = entry.get("set")
                && matches!(
                    set["type"].as_str(),
                    Some("ipv4_addr" | "ipv6_addr" | "inet_service")
                )
            {
                groups.push(set.clone());
            }
            if let Some(table) = entry.get("table") {
                tables.push((
                    field(table, "family")?.to_owned(),
                    field(table, "name")?.to_owned(),
                ));
            }
            if let Some(chain) = entry.get("chain") {
                let family = field(chain, "family")?;
                let table = field(chain, "table")?;
                let name = field(chain, "name")?;
                ufw_chains |= name.starts_with("ufw-") || name.starts_with("ufw6-");
                indexes.insert((family, table, name), chains.len());
                chains.push(FirewallChain {
                    family: family.into(),
                    table: table.into(),
                    name: name.into(),
                    hook: chain["hook"].as_str().map(str::to_owned),
                    policy: chain["policy"].as_str().map(str::to_owned),
                    filter: chain["type"].as_str() == Some("filter"),
                    reorder_revision: None,
                    edit_revision: None,
                    rules: Vec::new(),
                });
            }
        }
        for entry in entries {
            if let Some(rule) = entry.get("rule") {
                let key = (
                    field(rule, "family")?,
                    field(rule, "table")?,
                    field(rule, "chain")?,
                );
                let index = *indexes
                    .get(&key)
                    .ok_or("Rule references an unknown nftables chain")?;
                let handle = rule["handle"]
                    .as_u64()
                    .ok_or("Missing nftables rule handle")?;
                let counter = rule["expr"]
                    .as_array()
                    .and_then(|expressions| expressions.iter().find_map(|expr| expr.get("counter")))
                    .and_then(|counter| {
                        if let Some(name) = counter.as_str() {
                            named_counters.get(&(key.0, key.1, name)).copied()
                        } else {
                            Some(counter)
                        }
                    });
                let count = |name: &str| {
                    counter
                        .and_then(|value| value[name].as_u64())
                        .map(|n| n.to_string())
                };
                chains[index].rules.push(FirewallRule {
                    handle,
                    expressions: rule["expr"].clone(),
                    comment: rule["comment"].as_str().map(str::to_owned),
                    packets: count("packets"),
                    bytes: count("bytes"),
                    draft: None,
                });
            }
        }
    }
    let ufw = &probes["ufw"];
    let active_rules = |output: &str| {
        output.lines().any(|line| {
            line.starts_with("-A ")
                || line.starts_with("-P ") && !line.ends_with(" ACCEPT")
                || line.starts_with('[') && line.contains(" -A ")
                || line.starts_with(':') && (line.contains(" DROP ") || line.contains(" REJECT "))
        })
    };
    let has_rules = |name| active_rules(&probes[name].output);
    let legacy = has_rules("iptablesLegacy") || has_rules("ip6tablesLegacy");
    let iptables = legacy
        || ["iptables", "ip6tables", "iptablesNft", "ip6tablesNft"]
            .into_iter()
            .any(has_rules);
    let compat_table = |family: &str, table: &str| {
        let name = match family {
            "ip" => "iptablesNft",
            "ip6" => "ip6tablesNft",
            _ => return false,
        };
        let probe = &probes[name];
        probe.status == 0
            && probe
                .output
                .lines()
                .any(|line| line.strip_prefix('*') == Some(table))
    };
    let native = tables
        .iter()
        .any(|(family, table)| !compat_table(family, table));
    let ufw_active = ufw.output.lines().any(|line| line == "Status: active") || ufw_chains;
    if nft.status != 0 || legacy {
        let fallback = if legacy {
            [("ip", "iptablesLegacy"), ("ip6", "ip6tablesLegacy")]
        } else {
            [("ip", "iptables"), ("ip6", "ip6tables")]
        };
        for (family, name) in fallback {
            if probes[name].status == 0 {
                chains.extend(parse_iptables(family, &probes[name].output));
            }
        }
    }
    let backend = match (ufw_active, native, iptables, legacy) {
        (true, true, _, _) | (false, true, true, _) => "Mixed firewall configuration",
        (true, false, _, _) => "UFW",
        (false, false, true, true) => "iptables (legacy rules detected)",
        (false, false, true, false) => "iptables",
        (false, true, _, _) => "nftables",
        _ if probes.iter().any(|(name, probe)| {
            !matches!(*name, "ufwAdded" | "ufwIpv6") && !matches!(probe.status, 0 | 127)
        }) =>
        {
            "Firewall inspection incomplete"
        }
        _ => "No active firewall detected",
    };
    if backend == "nftables" {
        for chain in &mut chains {
            if chain.filter
                && matches!(chain.hook.as_deref(), Some("input" | "output" | "forward"))
                && matches!(chain.family.as_str(), "inet" | "ip" | "ip6")
            {
                for rule in &mut chain.rules {
                    rule.draft = rules::decode(rule, &chain.family, &chain.table, &groups);
                }
                let ordered: Vec<_> = chain
                    .rules
                    .iter()
                    .map(|rule| {
                        serde_json::json!([rule.handle, rule.comment, config_expressions(rule)])
                    })
                    .collect();
                let sets: Vec<_> = groups
                    .iter()
                    .filter(|set| set["family"] == chain.family && set["table"] == chain.table)
                    .map(|set| {
                        let volatile = set["flags"].as_array().is_some_and(|flags| {
                            flags
                                .iter()
                                .any(|flag| flag == "dynamic" || flag == "timeout")
                        });
                        serde_json::json!([
                            set["name"],
                            set["type"],
                            set["handle"],
                            if volatile { &Value::Null } else { &set["elem"] }
                        ])
                    })
                    .collect();
                let config = serde_json::json!([chain.hook, chain.policy, ordered, sets]);
                let revision = hash_bytes(&serde_json::to_vec(&config).map_err(|e| e.to_string())?);
                chain.edit_revision = Some(revision.clone());
                if chain.rules.len() >= 2 && chain.rules.iter().all(reorder_supported) {
                    chain.reorder_revision = Some(revision);
                }
            }
        }
    }
    let ufw_config = (probes["ufw"].status == 0
        && probes["ufwAdded"].status == 0
        && probes["ufwIpv6"].status == 0)
        .then(|| ufw::parse(&probes["ufwAdded"].output, &probes["ufwIpv6"].output))
        .flatten();
    Ok(FirewallSnapshot {
        backend,
        elevated: false,
        sudo_required,
        probes,
        chains,
        groups,
        ufw_config,
    })
}

fn parse_iptables(family: &str, output: &str) -> Vec<FirewallChain> {
    let mut chains = Vec::<FirewallChain>::new();
    let mut table = "";
    let mut indexes = BTreeMap::new();
    for line in output.lines() {
        if let Some(name) = line.strip_prefix('*') {
            table = name;
            indexes.clear();
        } else if let Some(definition) = line.strip_prefix(':') {
            let mut fields = definition.split_whitespace();
            let (Some(name), Some(policy)) = (fields.next(), fields.next()) else {
                continue;
            };
            let hook = if table == "filter" {
                match name {
                    "INPUT" => Some("input".into()),
                    "OUTPUT" => Some("output".into()),
                    "FORWARD" => Some("forward".into()),
                    _ => None,
                }
            } else {
                None
            };
            indexes.insert(name, chains.len());
            chains.push(FirewallChain {
                family: format!("{family} (iptables)"),
                table: table.into(),
                name: name.into(),
                hook,
                policy: (policy != "-").then(|| policy.into()),
                filter: table == "filter",
                reorder_revision: None,
                edit_revision: None,
                rules: Vec::new(),
            });
        } else {
            let (counts, rule) = match line
                .strip_prefix('[')
                .and_then(|line| line.split_once("] "))
            {
                Some((counts, rule)) => (counts.split_once(':'), rule),
                None => (None, line),
            };
            let Some((name, expression)) = rule
                .strip_prefix("-A ")
                .and_then(|line| line.split_once(' '))
            else {
                continue;
            };
            let Some(index) = indexes.get(name) else {
                continue;
            };
            let rules = &mut chains[*index].rules;
            let count = |value: &str| value.parse::<u64>().ok().map(|value| value.to_string());
            rules.push(FirewallRule {
                handle: rules.len() as u64,
                expressions: serde_json::json!([expression]),
                comment: None,
                packets: counts.and_then(|(packets, _)| count(packets)),
                bytes: counts.and_then(|(_, bytes)| count(bytes)),
                draft: None,
            });
        }
    }
    chains
}

fn reorder_supported(rule: &FirewallRule) -> bool {
    rule.expressions.as_array().is_some_and(|entries| {
        !entries.is_empty()
            && entries.iter().all(|expression| {
                expression.as_object().is_some_and(|parts| {
                    parts.len() == 1
                        && parts.keys().all(|kind| {
                            matches!(
                                kind.as_str(),
                                "match" | "counter" | "accept" | "drop" | "reject"
                            )
                        })
                })
            })
    })
}

fn config_expressions(rule: &FirewallRule) -> Value {
    let mut config = rule.expressions.clone();
    if let Some(expressions) = config.as_array_mut() {
        for expression in expressions {
            if expression.get("counter").is_some_and(Value::is_object) {
                expression["counter"] = serde_json::json!({});
            }
        }
    }
    config
}

fn hash_bytes(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct ReorderRequest {
    family: String,
    table: String,
    chain: String,
    revision: String,
    order: Option<Vec<u64>>,
    changes: Vec<RuleChange>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RuleChange {
    handle: Option<u64>,
    draft: RuleDraft,
}

#[derive(Serialize)]
pub(crate) struct RulePreview {
    before: Vec<Value>,
    after: Vec<Value>,
    batch: String,
}

#[tauri::command]
pub(crate) async fn firewall_preview_reorder(
    window: WebviewWindow,
    manager: State<'_, SshManager>,
    workspace: State<'_, WorkspaceLock>,
    terminal_id: String,
    request: ReorderRequest,
) -> Result<RulePreview, String> {
    require_target(&window, &terminal_id)?;
    if request
        .order
        .as_ref()
        .is_some_and(|order| order.len() > 1024)
        || request.changes.len() > 128
    {
        return Err("The chain exceeds the preview rule limit.".into());
    }
    let workspace = workspace.inner().clone();
    manager
        .run_firewall(&terminal_id, move |connection| async move {
            let password = saved_elevation(&connection, &workspace)?;
            let report = connection
                .remote_firewall_report(false, password.as_deref().map(String::as_str))
                .await
                .map_err(|error| error.to_string())?;
            let snapshot = parse_report(&report)?;
            let existing = snapshot
                .chains
                .iter()
                .find(|chain| {
                    chain.family == request.family
                        && chain.table == request.table
                        && chain.name == request.chain
                })
                .ok_or("The selected chain no longer exists.")?;
            if existing.edit_revision.as_deref() != Some(&request.revision) {
                return Err(
                    "The chain changed or is unavailable for preview. Refresh the rule order."
                        .into(),
                );
            }
            let preview = draft_preview(
                existing,
                &snapshot.groups,
                request.order.as_deref(),
                &request.changes,
            )?;
            require_unlocked(&workspace)?;
            let result = connection
                .check_firewall_batch(&preview.batch, password.as_deref().map(String::as_str))
                .await
                .map_err(|error| error.to_string())?;
            require_unlocked(&workspace)?;
            result.map_or(Ok(preview), Err)
        })
        .await
}

fn draft_preview(
    chain: &FirewallChain,
    groups: &[Value],
    order: Option<&[u64]>,
    changes: &[RuleChange],
) -> Result<RulePreview, String> {
    if order.is_none() && changes.is_empty() {
        return Err("Stage at least one change before previewing.".into());
    }
    let mut existing: BTreeMap<_, _> = chain.rules.iter().map(|rule| (rule.handle, rule)).collect();
    let definition = |expressions: Value, comment: Option<&str>| {
        let mut rule = serde_json::json!({
            "family":chain.family, "table":chain.table, "chain":chain.name, "expr":expressions
        });
        if let Some(comment) = comment.filter(|comment| !comment.is_empty()) {
            rule["comment"] = serde_json::json!(comment);
        }
        rule
    };
    let from_rule =
        |rule: &FirewallRule| definition(config_expressions(rule), rule.comment.as_deref());
    let before = chain.rules.iter().map(from_rule).collect();
    let mut edits = BTreeMap::new();
    let mut additions = Vec::new();
    let mut commands = Vec::new();
    for change in changes {
        let expressions = rules::compile(&change.draft, &chain.family, &chain.table, groups)?;
        let mut rule = definition(serde_json::json!(expressions), Some(&change.draft.comment));
        if let Some(handle) = change.handle {
            if existing
                .get(&handle)
                .and_then(|rule| rule.draft.as_ref())
                .is_none()
            {
                return Err("The selected rule is unavailable for editing.".into());
            }
            if edits.insert(handle, rule.clone()).is_some() {
                return Err("The draft contains duplicate edits.".into());
            }
            if order.is_none() {
                rule["handle"] = serde_json::json!(handle);
                commands.push(serde_json::json!({"replace":{"rule":rule}}));
            }
        } else {
            additions.push(rule);
        }
    }
    let mut after = Vec::new();
    if let Some(order) = order {
        if chain.reorder_revision.is_none() || order.len() != chain.rules.len() {
            return Err("The selected chain cannot be reordered.".into());
        }
        commands.push(serde_json::json!({"flush":{"chain":{"family":chain.family,"table":chain.table,"name":chain.name}}}));
        for handle in order {
            let rule = existing
                .remove(handle)
                .ok_or("The order includes an unknown or duplicate rule.")?;
            let proposed = edits.remove(handle).unwrap_or_else(|| from_rule(rule));
            commands.push(serde_json::json!({"add":{"rule":proposed}}));
            after.push(proposed);
        }
    } else {
        after.extend(chain.rules.iter().map(|rule| {
            edits
                .remove(&rule.handle)
                .unwrap_or_else(|| from_rule(rule))
        }));
    }
    for addition in additions {
        commands.push(serde_json::json!({"add":{"rule":addition}}));
        after.push(addition);
    }
    let batch = serde_json::to_string_pretty(&serde_json::json!({"nftables":commands}))
        .map_err(|error| error.to_string())?;
    if batch.len() > 64 * 1024 {
        return Err("The configuration exceeds the preview size limit.".into());
    }
    Ok(RulePreview {
        before,
        after,
        batch,
    })
}

fn field<'a>(value: &'a Value, key: &str) -> Result<&'a str, String> {
    value[key]
        .as_str()
        .ok_or_else(|| format!("Missing nftables field: {key}"))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct UfwChange {
    target: Option<usize>,
    draft: ufw::Draft,
}

#[derive(Serialize)]
pub(crate) struct UfwPreview {
    original: Option<String>,
    proposed: String,
    families: &'static str,
}

#[tauri::command]
pub(crate) async fn firewall_preview_ufw(
    window: WebviewWindow,
    manager: State<'_, SshManager>,
    workspace: State<'_, WorkspaceLock>,
    terminal_id: String,
    revision: String,
    changes: Vec<UfwChange>,
) -> Result<Vec<UfwPreview>, String> {
    require_target(&window, &terminal_id)?;
    if changes.is_empty() || changes.len() > 16 {
        return Err("Preview between 1 and 16 UFW drafts at a time.".into());
    }
    let workspace = workspace.inner().clone();
    manager
        .run_firewall(&terminal_id, move |connection| async move {
            let password = saved_elevation(&connection, &workspace)?;
            let password = password.as_deref().map(String::as_str);
            let report = connection
                .remote_firewall_report(false, password)
                .await
                .map_err(|error| error.to_string())?;
            let snapshot = parse_report(&report)?;
            let config = snapshot
                .ufw_config
                .ok_or("UFW configured rules are unavailable.")?;
            if config.revision != revision {
                return Err("UFW rules changed. Refresh the rules and create a new draft.".into());
            }
            let mut targets = std::collections::BTreeSet::new();
            let mut previews = Vec::new();
            for change in changes {
                require_unlocked(&workspace)?;
                let original = if let Some(target) = change.target {
                    if !targets.insert(target) {
                        return Err("The draft contains duplicate UFW edits.".into());
                    }
                    let rule = config
                        .rules
                        .get(target)
                        .filter(|rule| rule.draft.is_some())
                        .ok_or("The selected UFW rule cannot be edited.")?;
                    Some(rule.original.clone())
                } else {
                    None
                };
                let (args, families) = config.compile(&change.draft)?;
                if let Some(error) = connection
                    .check_ufw_rule(&args, password)
                    .await
                    .map_err(|error| error.to_string())?
                {
                    return Err(error);
                }
                let proposed = format!(
                    "ufw {}",
                    args.iter()
                        .map(|arg| {
                            if arg.bytes().all(|byte| {
                                byte.is_ascii_alphanumeric() || b"_.-:/".contains(&byte)
                            }) {
                                arg.clone()
                            } else {
                                format!("'{}'", arg.replace('\'', "'\\''"))
                            }
                        })
                        .collect::<Vec<_>>()
                        .join(" ")
                );
                previews.push(UfwPreview {
                    original,
                    proposed,
                    families,
                });
            }
            require_unlocked(&workspace)?;
            Ok(previews)
        })
        .await
}

#[tauri::command]
pub(crate) async fn firewall_snapshot(
    window: WebviewWindow,
    manager: State<'_, SshManager>,
    workspace: State<'_, WorkspaceLock>,
    terminal_id: String,
) -> Result<FirewallSnapshot, String> {
    require_target(&window, &terminal_id)?;
    let workspace = workspace.inner().clone();
    manager
        .run_firewall(&terminal_id, move |connection| async move {
            let password = saved_elevation(&connection, &workspace)?;
            let report = connection
                .remote_firewall_report(false, password.as_deref().map(String::as_str))
                .await
                .map_err(|error| error.to_string())?;
            require_unlocked(&workspace)?;
            let mut snapshot = parse_report(&report)?;
            snapshot.elevated = password.is_some();
            Ok(snapshot)
        })
        .await
}

#[tauri::command]
pub(crate) async fn firewall_claim_prompt(
    window: WebviewWindow,
    manager: State<'_, SshManager>,
    workspace: State<'_, WorkspaceLock>,
    terminal_id: String,
) -> Result<bool, String> {
    require_target(&window, &terminal_id)?;
    let workspace = workspace.inner().clone();
    manager
        .run_firewall(&terminal_id, move |connection| async move {
            require_unlocked(&workspace)?;
            Ok(connection.claim_firewall_prompt())
        })
        .await
}

#[tauri::command]
pub(crate) async fn firewall_elevate(
    window: WebviewWindow,
    manager: State<'_, SshManager>,
    state: State<'_, FirewallConnection>,
    workspace: State<'_, WorkspaceLock>,
    terminal_id: String,
    password: Zeroizing<String>,
) -> Result<FirewallSnapshot, String> {
    require_target(&window, &terminal_id)?;
    if password.is_empty() || password.len() > 1024 || password.contains(['\0', '\r', '\n']) {
        return Err("Enter a valid single-line sudo password.".into());
    }
    let workspace = workspace.inner().clone();
    let registry = Arc::clone(&state.elevations);
    let generation = {
        let elevations = registry
            .lock()
            .map_err(|_| "Firewall elevation unavailable.")?;
        require_unlocked(&workspace)?;
        elevations.generation
    };
    manager
        .run_firewall(&terminal_id, move |connection| async move {
            require_unlocked(&workspace)?;
            let report = connection
                .remote_firewall_report(false, Some(password.as_str()))
                .await
                .map_err(|error| error.to_string())?;
            let mut snapshot = parse_report(&report)?;
            let mut elevations = registry
                .lock()
                .map_err(|_| "Firewall elevation unavailable.")?;
            require_unlocked(&workspace)?;
            if generation != elevations.generation || connection.is_transport_closed() {
                return Err("Firewall elevation was interrupted.".into());
            }
            if snapshot.probes.values().any(|probe| probe.status == 0) {
                let slot = connection.firewall_elevation();
                let mut stored = slot.lock().map_err(|_| "Firewall elevation unavailable.")?;
                if stored.is_none() {
                    elevations.slots.retain(|entry| entry.strong_count() != 0);
                    elevations.slots.push(Arc::downgrade(slot));
                }
                *stored = Some(password);
                snapshot.elevated = true;
            }
            Ok(snapshot)
        })
        .await
}

#[tauri::command]
pub(crate) async fn firewall_capture(
    window: WebviewWindow,
    manager: State<'_, SshManager>,
    state: State<'_, FirewallConnection>,
    workspace: State<'_, WorkspaceLock>,
    terminal_id: String,
) -> Result<String, String> {
    require_target(&window, &terminal_id)?;
    let workspace = workspace.inner().clone();
    let captures = state.captures.clone();
    manager
        .run_firewall(&terminal_id, move |connection| async move {
            let password = saved_elevation(&connection, &workspace)?;
            let report = connection
                .remote_firewall_report(true, password.as_deref().map(String::as_str))
                .await
                .map_err(|error| error.to_string())?;
            let snapshot = parse_report(&report)?;
            if !snapshot
                .probes
                .iter()
                .any(|(name, probe)| !name.starts_with("ufw") && probe.status == 0)
            {
                return Err("No live firewall ruleset could be captured.".into());
            }
            require_unlocked(&workspace)?;
            let timestamp = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_err(|error| error.to_string())?
                .as_secs();
            let hash = hash_bytes(report.as_bytes());
            let (host, port, username) = connection.peer();
            let capture = serde_json::json!({
                "version": 1,
                "timestamp": timestamp,
                "host": host,
                "port": port,
                "username": username,
                "hostKeyFingerprint": connection.host_key_fingerprint(),
                "sha256": hash,
                "report": report,
            });
            std::fs::create_dir_all(&captures).map_err(|error| error.to_string())?;
            let path = captures.join(format!("firewall-{timestamp}-{}.json", Uuid::new_v4()));
            let mut file =
                tempfile::NamedTempFile::new_in(&captures).map_err(|error| error.to_string())?;
            serde_json::to_writer_pretty(&mut file, &capture).map_err(|error| error.to_string())?;
            file.flush()
                .and_then(|_| file.as_file().sync_all())
                .map_err(|error| error.to_string())?;
            file.persist_noclobber(&path)
                .map_err(|error| error.to_string())?;
            Ok(path.to_string_lossy().into_owned())
        })
        .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workspace_lock_clears_live_elevations_and_invalidates_pending_attempts() {
        let state = FirewallConnection::new(PathBuf::new());
        let first = Arc::new(Mutex::new(Some(Zeroizing::new("first fixture".to_owned()))));
        let second = Arc::new(Mutex::new(Some(Zeroizing::new(
            "second fixture".to_owned(),
        ))));
        state.elevations.lock().unwrap().slots =
            vec![Arc::downgrade(&first), Arc::downgrade(&second)];
        state.clear_elevation();
        assert!(first.lock().unwrap().is_none());
        assert!(second.lock().unwrap().is_none());
        assert_eq!(state.elevations.lock().unwrap().generation, 1);
    }

    fn report(sections: &[(&str, u32, &str)]) -> String {
        PROBES.iter().map(|name| {
            let (_, status, output) = sections.iter().find(|(key, _, _)| key == name)
                .copied().unwrap_or((name, 127, ""));
            format!("__CONXOL_FIREWALL_BEGIN_{name}__\n{output}\n__CONXOL_FIREWALL_END_{name}_{status}__\n")
        }).collect()
    }

    #[test]
    fn preserves_nft_rule_order_and_full_width_counters() {
        let ruleset = r#"{"nftables":[
            {"table":{"family":"inet","name":"example"}},
            {"chain":{"family":"inet","table":"example","name":"incoming","hook":"input","policy":"drop"}},
            {"set":{"family":"inet","table":"example","name":"services","type":"inet_service","elem":[443]}},
            {"rule":{"family":"inet","table":"example","chain":"incoming","handle":19,"expr":[{"counter":{"packets":18446744073709551615,"bytes":9007199254740993}},{"accept":null}]}},
            {"rule":{"family":"inet","table":"example","chain":"incoming","handle":12,"expr":[{"drop":null}]}}
        ]}"#;
        let snapshot = parse_report(&report(&[("nft", 0, ruleset)])).unwrap();
        assert_eq!(snapshot.backend, "nftables");
        let chain = &snapshot.chains[0];
        assert_eq!(chain.hook.as_deref(), Some("input"));
        assert_eq!(
            chain
                .rules
                .iter()
                .map(|rule| rule.handle)
                .collect::<Vec<_>>(),
            [19, 12]
        );
        assert_eq!(
            chain.rules[0].packets.as_deref(),
            Some("18446744073709551615")
        );
        assert_eq!(chain.rules[0].bytes.as_deref(), Some("9007199254740993"));
        assert!(chain.rules[1].packets.is_none());
        assert_eq!(snapshot.groups[0]["name"], "services");
    }

    #[test]
    fn distinguishes_ufw_and_mixed_native_rulesets() {
        let ufw_table = r#"{"nftables":[{"table":{"family":"ip","name":"filter"}}]}"#;
        let mixed = r#"{"nftables":[{"table":{"family":"ip","name":"filter"}},{"table":{"family":"inet","name":"custom"}}]}"#;
        let status = "Status: active";
        let iptables = "*filter\n:INPUT DROP [0:0]\nCOMMIT";
        for (ruleset, expected) in [(ufw_table, "UFW"), (mixed, "Mixed firewall configuration")] {
            let snapshot = parse_report(&report(&[
                ("ufw", 0, status),
                ("nft", 0, ruleset),
                ("iptablesNft", 0, iptables),
            ]))
            .unwrap();
            assert_eq!(snapshot.backend, expected);
        }
    }

    #[test]
    fn reads_legacy_rules_and_preserves_counterless_rules() {
        let iptables = "*filter\n:FORWARD DROP [0:0]\n[13:8192] -A FORWARD -j ACCEPT\n-A FORWARD -j DROP\nCOMMIT";
        let snapshot = parse_report(&report(&[("iptablesLegacy", 0, iptables)])).unwrap();
        assert_eq!(snapshot.backend, "iptables (legacy rules detected)");
        assert_eq!(snapshot.chains[0].hook.as_deref(), Some("forward"));
        assert_eq!(snapshot.chains[0].rules[0].packets.as_deref(), Some("13"));
        assert_eq!(snapshot.chains[0].rules[0].bytes.as_deref(), Some("8192"));
        assert!(snapshot.chains[0].rules[1].bytes.is_none());
    }

    #[test]
    fn reports_probe_failures_and_rejects_truncated_reports() {
        let report = report(&[("nft", 1, "")]);
        let snapshot = parse_report(&report).unwrap();
        assert_eq!(snapshot.backend, "Firewall inspection incomplete");
        assert!(parse_report(report.trim_end_matches(|ch: char| ch == '_' || ch == '\n')).is_err());
    }

    #[test]
    fn recognizes_sudo_required_only_from_explicit_probe_markers() {
        let unavailable = report(&[("nft", 1, "")]);
        assert!(!parse_report(&unavailable).unwrap().sudo_required);
        let prompted = report(&[("nft", 1, "__CONXOL_FIREWALL_SUDO_REQUIRED__")]);
        let snapshot = parse_report(&prompted).unwrap();
        assert!(snapshot.sudo_required);
        assert!(snapshot.probes["nft"].output.is_empty());
        assert!(!parse_report(&report(&[])).unwrap().sudo_required);
    }

    #[test]
    fn drafts_preserve_unsupported_rules_and_validate_typed_fields() {
        let ruleset = r#"{"nftables":[
            {"table":{"family":"inet","name":"firewall"}},
            {"chain":{"family":"inet","table":"firewall","name":"incoming","type":"filter","hook":"input"}},
            {"set":{"family":"inet","table":"firewall","name":"clients","type":"ipv6_addr"}},
            {"set":{"family":"inet","table":"firewall","name":"services","type":"inet_service"}},
            {"rule":{"family":"inet","table":"firewall","chain":"incoming","handle":2,"expr":[{"jump":{"target":"other"}}]}},
            {"rule":{"family":"inet","table":"firewall","chain":"incoming","handle":3,"expr":[{"counter":{"packets":10,"bytes":10}},{"drop":null}]}}
        ]}"#;
        let snapshot = parse_report(&report(&[("nft", 0, ruleset)])).unwrap();
        let chain = &snapshot.chains[0];
        assert!(chain.reorder_revision.is_none());
        assert!(chain.rules[0].draft.is_none());
        assert!(chain.rules[1].draft.is_some());
        let draft = serde_json::json!({
            "source":"@clients", "destination":"2001:db8::/32", "protocol":"tcp", "sourcePort":"1000-2000",
            "destinationPort":"@services", "inputInterface":"eth0", "outputInterface":"",
            "action":"accept", "comment":"Approved clients", "counter":true
        });
        let change = |handle, draft| {
            serde_json::from_value::<RuleChange>(serde_json::json!({"handle":handle,"draft":draft}))
                .unwrap()
        };
        let preview = draft_preview(
            chain,
            &snapshot.groups,
            None,
            &[change(Some(3), draft.clone()), change(None, draft.clone())],
        )
        .unwrap();
        let batch: Value = serde_json::from_str(&preview.batch).unwrap();
        assert_eq!(batch["nftables"][0]["replace"]["rule"]["handle"], 3);
        assert_eq!(
            batch["nftables"][1]["add"]["rule"]["comment"],
            "Approved clients"
        );
        assert_eq!(preview.before[0], preview.after[0]);
        assert!(
            draft_preview(
                chain,
                &snapshot.groups,
                None,
                &[change(Some(2), draft.clone())]
            )
            .is_err()
        );
        let mut invalid = draft;
        invalid["destinationPort"] = serde_json::json!("@clients");
        assert!(draft_preview(chain, &snapshot.groups, None, &[change(None, invalid)]).is_err());
    }

    #[test]
    fn reorder_preview_keeps_comments_and_ignores_counter_activity() {
        let ruleset = r#"{"nftables":[
            {"table":{"family":"inet","name":"example"}},
            {"chain":{"family":"inet","table":"example","name":"incoming","type":"filter","hook":"input","policy":"drop"}},
            {"rule":{"family":"inet","table":"example","chain":"incoming","handle":19,"comment":"Allow SSH","expr":[{"counter":{"packets":1,"bytes":42}},{"accept":null}]}},
            {"rule":{"family":"inet","table":"example","chain":"incoming","handle":12,"expr":[{"drop":null}]}}
        ]}"#;
        let before = parse_report(&report(&[("nft", 0, ruleset)])).unwrap();
        let after = parse_report(&report(&[(
            "nft",
            0,
            &ruleset.replace("\"packets\":1", "\"packets\":2"),
        )]))
        .unwrap();
        let chain = &before.chains[0];
        assert!(chain.reorder_revision.is_some());
        assert_eq!(chain.reorder_revision, after.chains[0].reorder_revision);
        assert!(draft_preview(chain, &[], Some(&[12, 12]), &[]).is_err());
        assert!(draft_preview(chain, &[], Some(&[12]), &[]).is_err());
        let batch: Value = serde_json::from_str(
            &draft_preview(chain, &[], Some(&[12, 19]), &[])
                .unwrap()
                .batch,
        )
        .unwrap();
        assert_eq!(batch["nftables"][0]["flush"]["chain"]["name"], "incoming");
        assert_eq!(
            batch["nftables"][1]["add"]["rule"]["expr"][0]["drop"],
            Value::Null
        );
        assert_eq!(
            batch["nftables"][2]["add"]["rule"]["expr"][0]["counter"],
            serde_json::json!({})
        );
        assert_eq!(batch["nftables"][2]["add"]["rule"]["comment"], "Allow SSH");

        let unsupported = ruleset.replace("\"drop\":null", "\"jump\":{\"target\":\"other\"}");
        let snapshot = parse_report(&report(&[("nft", 0, &unsupported)])).unwrap();
        assert!(snapshot.chains[0].reorder_revision.is_none());
    }
}
