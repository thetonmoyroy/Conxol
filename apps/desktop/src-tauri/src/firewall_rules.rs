use std::net::IpAddr;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::FirewallRule;

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct RuleDraft {
    pub(super) source: String,
    pub(super) destination: String,
    pub(super) protocol: String,
    pub(super) source_port: String,
    pub(super) destination_port: String,
    pub(super) input_interface: String,
    pub(super) output_interface: String,
    pub(super) action: String,
    pub(super) comment: String,
    pub(super) counter: bool,
}

fn group_type<'a>(groups: &'a [Value], family: &str, table: &str, value: &str) -> Option<&'a str> {
    let name = value.strip_prefix('@')?;
    groups.iter().find(|group| {
        group["family"] == family && group["table"] == table && group["name"] == name
    })?["type"]
        .as_str()
}

fn address(
    value: &str,
    family: &str,
    table: &str,
    groups: &[Value],
) -> Result<(&'static str, Value), String> {
    let invalid = || format!("Invalid address, CIDR, or address group: {value}");
    let (protocol, expression) = if value.starts_with('@') {
        let protocol = match group_type(groups, family, table, value) {
            Some("ipv4_addr") => "ip",
            Some("ipv6_addr") => "ip6",
            _ => return Err(invalid()),
        };
        (protocol, json!(value))
    } else {
        let (literal, prefix) = value
            .split_once('/')
            .map_or((value, None), |(ip, prefix)| (ip, Some(prefix)));
        let ip: IpAddr = literal.parse().map_err(|_| invalid())?;
        let protocol = if ip.is_ipv4() { "ip" } else { "ip6" };
        let expression = if let Some(prefix) = prefix {
            let len: u8 = prefix.parse().map_err(|_| invalid())?;
            if len > if ip.is_ipv4() { 32 } else { 128 } {
                return Err(invalid());
            }
            json!({"prefix":{"addr":ip.to_string(),"len":len}})
        } else {
            json!(ip.to_string())
        };
        (protocol, expression)
    };
    if family != "inet" && family != protocol {
        return Err("Address family does not match the selected chain.".into());
    }
    Ok((protocol, expression))
}

fn port(value: &str, family: &str, table: &str, groups: &[Value]) -> Result<Value, String> {
    let invalid = || format!("Invalid port, range, or port group: {value}");
    if value.starts_with('@') {
        return (group_type(groups, family, table, value) == Some("inet_service"))
            .then(|| json!(value))
            .ok_or_else(invalid);
    }
    let parse = |value: &str| value.parse::<u16>().map_err(|_| invalid());
    if let Some((start, end)) = value.split_once('-') {
        let (start, end) = (parse(start)?, parse(end)?);
        if start > end {
            return Err(invalid());
        }
        return Ok(json!({"range":[start,end]}));
    }
    Ok(json!(parse(value)?))
}

fn matched(left: Value, right: Value) -> Value {
    let op = if right.as_str().is_some_and(|value| value.starts_with('@')) {
        "in"
    } else {
        "=="
    };
    json!({"match":{"op":op,"left":left,"right":right}})
}

pub(super) fn compile(
    draft: &RuleDraft,
    family: &str,
    table: &str,
    groups: &[Value],
) -> Result<Vec<Value>, String> {
    if draft.comment.len() > 127 || draft.comment.chars().any(char::is_control) {
        return Err("Use a single-line comment up to 127 bytes.".into());
    }
    let protocol = draft.protocol.as_str();
    if !matches!(protocol, "" | "tcp" | "udp") {
        return Err("Select TCP, UDP, or Any protocol.".into());
    }
    let mut expressions = Vec::new();
    let mut ip_family = None;
    for (field, value) in [("saddr", &draft.source), ("daddr", &draft.destination)] {
        if value.is_empty() {
            continue;
        }
        let (kind, address) = address(value, family, table, groups)?;
        if ip_family
            .replace(kind)
            .is_some_and(|previous| previous != kind)
        {
            return Err("Source and destination must use the same address family.".into());
        }
        expressions.push(matched(
            json!({"payload":{"protocol":kind,"field":field}}),
            address,
        ));
    }
    for (key, name) in [
        ("iifname", &draft.input_interface),
        ("oifname", &draft.output_interface),
    ] {
        if name.is_empty() {
            continue;
        }
        if name.len() > 15
            || !name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"_.:-".contains(&byte))
        {
            return Err(format!("Invalid interface name: {name}"));
        }
        expressions.push(matched(json!({"meta":{"key":key}}), json!(name)));
    }
    let has_ports = !draft.source_port.is_empty() || !draft.destination_port.is_empty();
    if has_ports && protocol.is_empty() {
        return Err("Select TCP or UDP to match ports.".into());
    }
    if !has_ports && !protocol.is_empty() {
        expressions.push(matched(json!({"meta":{"key":"l4proto"}}), json!(protocol)));
    }
    for (field, value) in [
        ("sport", &draft.source_port),
        ("dport", &draft.destination_port),
    ] {
        if !value.is_empty() {
            expressions.push(matched(
                json!({"payload":{"protocol":protocol,"field":field}}),
                port(value, family, table, groups)?,
            ));
        }
    }
    if draft.counter {
        expressions.push(json!({"counter":{}}));
    }
    expressions.push(match draft.action.as_str() {
        "accept" => json!({"accept":null}),
        "drop" => json!({"drop":null}),
        "reject" => json!({"reject":{}}),
        _ => return Err("Select Allow, Drop, or Reject.".into()),
    });
    Ok(expressions)
}

fn display_value(value: &Value) -> Option<String> {
    if let Some(text) = value.as_str() {
        return Some(text.to_owned());
    }
    if let Some(port) = value.as_u64() {
        return Some(port.to_string());
    }
    if let Some(prefix) = value.get("prefix") {
        return Some(format!(
            "{}/{}",
            prefix["addr"].as_str()?,
            prefix["len"].as_u64()?
        ));
    }
    let range = value["range"].as_array()?;
    if let [start, end] = range.as_slice() {
        return Some(format!("{}-{}", start.as_u64()?, end.as_u64()?));
    }
    None
}

pub(super) fn decode(
    rule: &FirewallRule,
    family: &str,
    table: &str,
    groups: &[Value],
) -> Option<RuleDraft> {
    let mut draft = RuleDraft {
        comment: rule.comment.clone().unwrap_or_default(),
        ..Default::default()
    };
    let entries = rule.expressions.as_array()?;
    for expression in entries {
        let object = expression.as_object()?;
        if object.len() != 1 || !draft.action.is_empty() {
            return None;
        }
        let (kind, value) = object.iter().next()?;
        match kind.as_str() {
            "accept" | "drop" if value.is_null() => draft.action = kind.clone(),
            "reject"
                if value.is_null() || value.as_object().is_some_and(|value| value.is_empty()) =>
            {
                draft.action = kind.clone();
            }
            "counter" if value.is_object() && !draft.counter => draft.counter = true,
            "match" if !draft.counter => {
                let right = display_value(value.get("right")?)?;
                let left = &value["left"];
                let slot = if let Some(payload) = left.get("payload") {
                    let protocol = payload["protocol"].as_str()?;
                    match (protocol, payload["field"].as_str()?) {
                        ("ip" | "ip6", field @ ("saddr" | "daddr"))
                            if address(&right, family, table, groups).ok()?.0 == protocol =>
                        {
                            if field == "saddr" {
                                &mut draft.source
                            } else {
                                &mut draft.destination
                            }
                        }
                        ("tcp" | "udp", field @ ("sport" | "dport")) => {
                            if !draft.protocol.is_empty() && draft.protocol != protocol {
                                return None;
                            }
                            draft.protocol = protocol.to_owned();
                            if field == "sport" {
                                &mut draft.source_port
                            } else {
                                &mut draft.destination_port
                            }
                        }
                        _ => return None,
                    }
                } else {
                    match left["meta"]["key"].as_str()? {
                        "l4proto" => &mut draft.protocol,
                        "iifname" => &mut draft.input_interface,
                        "oifname" => &mut draft.output_interface,
                        _ => return None,
                    }
                };
                if !slot.is_empty() {
                    return None;
                }
                *slot = right;
            }
            _ => return None,
        }
    }
    // Compare the complete expression set so editing cannot discard qualifiers.
    let mut built = compile(&draft, family, table, groups).ok()?;
    for expression in entries {
        let mut normalized = expression.clone();
        if normalized.get("counter").is_some() {
            normalized["counter"] = json!({});
        }
        if normalized["match"]["op"] == "=="
            && normalized["match"]["right"]
                .as_str()
                .is_some_and(|text| text.starts_with('@'))
        {
            normalized["match"]["op"] = json!("in");
        }
        if normalized.get("reject").is_some_and(Value::is_null) {
            normalized["reject"] = json!({});
        }
        let index = built
            .iter()
            .position(|candidate| *candidate == normalized)?;
        built.swap_remove(index);
    }
    built.is_empty().then_some(draft)
}
