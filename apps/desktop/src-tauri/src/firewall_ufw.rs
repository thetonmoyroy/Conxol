use serde::{Deserialize, Serialize};

use super::{RuleDraft, hash_bytes, rules};

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum Direction {
    Input,
    Output,
    Forward,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Config {
    pub revision: String,
    ipv6: bool,
    pub rules: Vec<ConfiguredRule>,
}

#[derive(Serialize)]
pub(super) struct ConfiguredRule {
    pub original: String,
    pub draft: Option<Draft>,
    families: Option<&'static str>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Draft {
    pub direction: Direction,
    pub rule: RuleDraft,
}

pub(super) fn parse(report: &str, ipv6_status: &str) -> Option<Config> {
    let ipv6 = match ipv6_status {
        "IPV6=yes" => true,
        "IPV6=no" => false,
        _ => return None,
    };
    let mut lines = report
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty());
    if !lines.next()?.starts_with("Added user rules (") {
        return None;
    }
    let rules = lines
        .filter(|line| !matches!(*line, "(None)" | "(none)" | "None"))
        .map(|line| {
            let validated = parse_rule(line).and_then(|draft| {
                compile(&draft, ipv6)
                    .ok()
                    .map(|(_, families)| (draft, families))
            });
            let (draft, families) = validated.map_or((None, None), |(draft, families)| {
                (Some(draft), Some(families))
            });
            ConfiguredRule {
                original: line.into(),
                draft,
                families,
            }
        })
        .collect();
    Some(Config {
        revision: hash_bytes(format!("{ipv6_status}\n{report}").as_bytes()),
        ipv6,
        rules,
    })
}

// Treat the report as data. Quotes group words but no variable, glob, or command expansion runs.
fn words(line: &str) -> Option<Vec<String>> {
    let mut words = Vec::new();
    let mut chars = line.chars();
    let mut word = String::new();
    let mut quote = None;
    let mut started = false;
    while let Some(ch) = chars.next() {
        if quote == Some(ch) {
            quote = None;
        } else if ch == '\\' && quote != Some('\'') {
            word.push(chars.next()?);
            started = true;
        } else if quote.is_none() && matches!(ch, '\'' | '"') {
            quote = Some(ch);
            started = true;
        } else if quote.is_none() && ch.is_whitespace() {
            if started {
                words.push(std::mem::take(&mut word));
            }
            started = false;
        } else {
            word.push(ch);
            started = true;
        }
    }
    if quote.is_some() {
        return None;
    }
    if started {
        words.push(word);
    }
    Some(words)
}

fn parse_rule(line: &str) -> Option<Draft> {
    let owned = words(line)?;
    let mut args = owned.iter().map(String::as_str).peekable();
    if args.peek() == Some(&"ufw") {
        args.next();
    }
    let mut direction = Direction::Input;
    if args.peek() == Some(&"route") {
        args.next();
        direction = Direction::Forward;
    }
    let action = match args.next()? {
        "allow" => "accept",
        "deny" => "drop",
        "reject" => "reject",
        _ => return None,
    };
    let mut rule = RuleDraft {
        action: action.into(),
        counter: true,
        ..Default::default()
    };
    let mut seen = std::collections::BTreeSet::new();
    while let Some(flag) = args.next() {
        if !seen.insert(flag) {
            return None;
        }
        match flag {
            "in" | "out" => {
                if !matches!(direction, Direction::Forward) {
                    if seen.contains("in") && seen.contains("out") {
                        return None;
                    }
                    direction = if flag == "in" {
                        Direction::Input
                    } else {
                        Direction::Output
                    };
                }
                if args.peek() == Some(&"on") {
                    args.next();
                    let interface = args.next()?.to_owned();
                    if flag == "in" {
                        rule.input_interface = interface;
                    } else {
                        rule.output_interface = interface;
                    }
                } else if matches!(direction, Direction::Forward) {
                    return None;
                }
            }
            "proto" if rule.protocol.is_empty() => rule.protocol = args.next()?.to_owned(),
            "from" | "to" => {
                let address = args.next()?;
                let (target, port) = if flag == "from" {
                    (&mut rule.source, &mut rule.source_port)
                } else {
                    (&mut rule.destination, &mut rule.destination_port)
                };
                if !target.is_empty() || !port.is_empty() {
                    return None;
                }
                if address != "any" {
                    *target = address.into();
                }
                if args.peek() == Some(&"port") {
                    args.next();
                    *port = args.next()?.replace(':', "-");
                }
            }
            "comment" => {
                rule.comment = args.next()?.to_owned();
                if args.peek().is_some() {
                    return None;
                }
            }
            short
                if short.as_bytes().first().is_some_and(u8::is_ascii_digit)
                    && rule.destination_port.is_empty()
                    && rule.protocol.is_empty()
                    && !seen.contains("to") =>
            {
                let (port, proto) = short.split_once('/').unwrap_or((short, ""));
                rule.destination_port = port.replace(':', "-");
                rule.protocol = proto.into();
            }
            _ => return None,
        }
    }
    (!seen.is_empty()).then_some(Draft { direction, rule })
}

pub(super) fn compile(draft: &Draft, ipv6: bool) -> Result<(Vec<String>, &'static str), String> {
    let rule = &draft.rule;
    let mut validation = rule.clone();
    if validation.protocol.is_empty()
        && (!validation.source_port.is_empty() || !validation.destination_port.is_empty())
    {
        validation.protocol = "tcp".into();
    }
    rules::compile(&validation, "inet", "", &[])?;
    if matches!(draft.direction, Direction::Input) && !rule.output_interface.is_empty()
        || matches!(draft.direction, Direction::Output) && !rule.input_interface.is_empty()
    {
        return Err("The interface does not match the rule direction.".into());
    }
    let address = [&rule.source, &rule.destination]
        .into_iter()
        .find(|value| !value.is_empty());
    let families = match address {
        Some(address) if address.contains(':') && !ipv6 => {
            return Err("IPv6 is disabled in UFW.".into());
        }
        Some(address) if address.contains(':') => "IPv6",
        Some(_) => "IPv4",
        None if ipv6 => "IPv4 and IPv6",
        None => "IPv4",
    };
    let mut args = Vec::new();
    let action = match rule.action.as_str() {
        "accept" => "allow",
        "drop" => "deny",
        _ => "reject",
    };
    if matches!(draft.direction, Direction::Forward) {
        args.push("route".into());
    }
    args.push(action.into());
    for (direction, interface, required) in [
        (
            "in",
            &rule.input_interface,
            matches!(draft.direction, Direction::Input),
        ),
        (
            "out",
            &rule.output_interface,
            matches!(draft.direction, Direction::Output),
        ),
    ] {
        if required || !interface.is_empty() {
            args.push(direction.into());
            if !interface.is_empty() {
                args.extend(["on".into(), interface.clone()]);
            }
        }
    }
    if !rule.protocol.is_empty() {
        args.extend(["proto".into(), rule.protocol.clone()]);
    }
    for (keyword, address, port) in [
        ("from", &rule.source, &rule.source_port),
        ("to", &rule.destination, &rule.destination_port),
    ] {
        args.extend([
            keyword.into(),
            if address.is_empty() {
                "any".into()
            } else {
                address.clone()
            },
        ]);
        if !port.is_empty() {
            args.extend(["port".into(), port.replace('-', ":")]);
        }
    }
    if !rule.comment.is_empty() {
        args.extend(["comment".into(), rule.comment.clone()]);
    }
    Ok((args, families))
}

impl Config {
    pub(super) fn compile(&self, draft: &Draft) -> Result<(Vec<String>, &'static str), String> {
        compile(draft, self.ipv6)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HEADER: &str = "Added user rules (see 'ufw status' for running firewall):";

    #[test]
    fn reads_directions_ports_comments_and_address_families() {
        let report = format!(
            "{HEADER}\nufw allow 22\nufw reject out on eth0 to 192.0.2.0/24 port 443 proto tcp\nufw route deny in on eth0 out on eth1 from 2001:db8::/32 to any port 1000:2000 proto udp comment 'test shell $HOME; literal'"
        );
        let config = parse(&report, "IPV6=yes").unwrap();
        assert_eq!(config.rules.len(), 3);
        assert_eq!(config.rules[0].families, Some("IPv4 and IPv6"));
        assert!(matches!(
            config.rules[1].draft.as_ref().unwrap().direction,
            Direction::Output
        ));
        assert_eq!(config.rules[1].families, Some("IPv4"));
        let routed = config.rules[2].draft.as_ref().unwrap();
        assert!(matches!(routed.direction, Direction::Forward));
        assert_eq!(routed.rule.destination_port, "1000-2000");
        let (args, families) = config.compile(routed).unwrap();
        assert_eq!(&args[..6], ["route", "deny", "in", "on", "eth0", "out"]);
        assert!(args.windows(2).any(|pair| pair == ["port", "1000:2000"]));
        assert_eq!(args.last().unwrap(), "test shell $HOME; literal");
        assert_eq!(families, "IPv6");
    }

    #[test]
    fn preserves_unsupported_or_malformed_rules_and_detects_drift() {
        let report = format!(
            "{HEADER}\nufw allow OpenSSH\nufw allow log 443/tcp\nufw limit 22/tcp\nufw allow 53/udp comment 'unclosed\nufw allow"
        );
        let config = parse(&report, "IPV6=yes").unwrap();
        assert_eq!(config.rules.len(), 5);
        assert!(config.rules.iter().all(|rule| rule.draft.is_none()));
        assert!(parse("bad report", "IPV6=yes").is_none());
        assert!(parse(HEADER, "IPV6=unknown").is_none());
        let empty = parse(HEADER, "IPV6=yes").unwrap();
        assert!(empty.rules.is_empty());
        assert_ne!(empty.revision, config.revision);
        assert_ne!(empty.revision, parse(HEADER, "IPV6=no").unwrap().revision);
    }

    #[test]
    fn enforces_target_address_families_and_direction() {
        let mut draft = parse_rule("ufw allow 53").unwrap();
        assert_eq!(compile(&draft, false).unwrap().1, "IPv4");
        draft.rule.source = "2001:db8::1".into();
        assert!(compile(&draft, false).is_err());
        draft.rule.destination = "192.0.2.1".into();
        assert!(compile(&draft, true).is_err());
        draft.rule.destination.clear();
        draft.rule.output_interface = "eth0".into();
        assert!(compile(&draft, true).is_err());
    }
}
