//! Defaults run after subscription/local transformations. Explicit choices win.
use anyhow::{Result, anyhow, bail};
use serde_yaml::{Mapping, Value};
use std::net::{Ipv4Addr, Ipv6Addr};

pub(super) fn apply(mut config: Mapping, mihomo: bool) -> Result<Mapping> {
    let profile = config.entry(Value::from("profile")).or_insert(Value::Null);
    if profile.is_null() {
        *profile = Value::Mapping(Mapping::new());
    }
    let profile = profile
        .as_mapping_mut()
        .ok_or_else(|| anyhow!("profile must be a mapping"))?;
    for (field, default) in [("store-selected", true), ("store-fake-ip", mihomo)] {
        let value = profile.entry(Value::from(field)).or_insert(Value::Null);
        match value {
            Value::Null => *value = Value::Bool(default),
            Value::Bool(_) => {}
            _ => bail!("profile.{field} must be a boolean or null"),
        }
    }

    // Premium retains its existing defaults and rule compatibility.
    if !mihomo {
        return Ok(config);
    }
    let Some(dns) = config.get("dns").and_then(Value::as_mapping) else {
        return Ok(config);
    };
    if dns.get("enable").and_then(Value::as_bool) != Some(true)
        || dns.get("enhanced-mode").and_then(Value::as_str) != Some("fake-ip")
    {
        return Ok(config);
    }

    let mut guards = Vec::new();
    for (field, ipv6) in [("fake-ip-range", false), ("fake-ip-range6", true)] {
        let Some(range) = dns.get(field) else {
            continue;
        };
        if range.is_null() || range.as_str() == Some("") {
            continue;
        }
        let range = range
            .as_str()
            .ok_or_else(|| anyhow!("dns.{field} must be a CIDR string"))?;
        let network = network(range, ipv6).ok_or_else(|| {
            anyhow!(
                "dns.{field} must be a valid {} CIDR",
                if ipv6 { "IPv6" } else { "IPv4" }
            )
        })?;
        guards.push(Value::from(format!(
            "{},{network},REJECT,no-resolve",
            if ipv6 { "IP-CIDR6" } else { "IP-CIDR" }
        )));
    }
    if guards.is_empty() {
        return Ok(config);
    }
    let rules = config
        .entry(Value::from("rules"))
        .or_insert_with(|| Value::Sequence(Vec::new()))
        .as_sequence_mut()
        .ok_or_else(|| anyhow!("rules must be a sequence"))?;
    // Mapped fake addresses are restored to domains by Mihomo before matching.
    // Only orphan addresses reach these guards instead of broad LAN DIRECT rules.
    rules.retain(|rule| !guards.contains(rule));
    guards.append(rules);
    *rules = guards;
    Ok(config)
}

fn network(cidr: &str, ipv6: bool) -> Option<String> {
    let (address, prefix) = cidr.split_once('/')?;
    let prefix: u32 = prefix.parse().ok()?;
    if ipv6 {
        let address: Ipv6Addr = address.parse().ok()?;
        if prefix > 128 {
            return None;
        }
        let mask = u128::MAX.checked_shl(128 - prefix).unwrap_or(0);
        Some(format!(
            "{}/{prefix}",
            Ipv6Addr::from(u128::from(address) & mask)
        ))
    } else {
        let address: Ipv4Addr = address.parse().ok()?;
        if prefix > 32 {
            return None;
        }
        let mask = u32::MAX.checked_shl(32 - prefix).unwrap_or(0);
        Some(format!(
            "{}/{prefix}",
            Ipv4Addr::from(u32::from(address) & mask)
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn yaml(text: &str) -> Mapping {
        serde_yaml::from_str(text).unwrap()
    }

    #[test]
    fn missing_and_partial_profiles_get_defaults_without_overriding_choices() {
        for source in [
            "{}",
            "profile: null",
            "profile: {store-selected: false, custom: keep}",
            "profile: {store-fake-ip: null}",
        ] {
            let config = apply(yaml(source), true).unwrap();
            let profile = config["profile"].as_mapping().unwrap();
            assert_eq!(profile["store-fake-ip"], true);
            if source.contains("custom") {
                assert_eq!(profile["store-selected"], false);
                assert_eq!(profile["custom"], "keep");
            }
        }
        let original = yaml("profile: {store-selected: false, store-fake-ip: false, custom: keep}");
        assert_eq!(apply(original.clone(), true).unwrap(), original);
        assert_eq!(
            apply(yaml("{}"), false).unwrap()["profile"]["store-fake-ip"],
            false
        );
    }

    #[test]
    fn invalid_cache_types_fail_without_echoing_the_value() {
        for source in [
            "profile: []",
            "profile: {store-fake-ip: confidential}",
            "profile: {store-selected: 1}",
        ] {
            let error = apply(yaml(source), true).unwrap_err().to_string();
            assert!(!error.contains("confidential"));
            assert!(error.contains("profile"));
        }
    }

    #[test]
    fn guards_follow_configured_networks_preserve_policy_and_are_idempotent() {
        let original = yaml(
            "dns: {enable: true, enhanced-mode: fake-ip, fake-ip-range: 198.19.1.4/24, fake-ip-range6: 'fd12:3456:789a:1::4/64'}\nrules: ['IP-CIDR6,fc00::/7,DIRECT,no-resolve', 'DOMAIN-SUFFIX,cn,DIRECT', 'MATCH,PROXY']\nproxy-groups: [{name: PROXY, type: select, proxies: [user-node]}]\ntun: {enable: true, strict-route: true}",
        );
        let applied = apply(original.clone(), true).unwrap();
        assert_eq!(
            applied["rules"][0],
            "IP-CIDR,198.19.1.0/24,REJECT,no-resolve"
        );
        assert_eq!(
            applied["rules"][1],
            "IP-CIDR6,fd12:3456:789a:1::/64,REJECT,no-resolve"
        );
        assert_eq!(
            &applied["rules"].as_sequence().unwrap()[2..],
            original["rules"].as_sequence().unwrap()
        );
        for field in ["dns", "tun", "proxy-groups"] {
            assert_eq!(applied[field], original[field]);
        }
        assert_eq!(apply(applied.clone(), true).unwrap(), applied);
    }

    #[test]
    fn no_fake_ip_rules_are_invented_for_other_dns_modes_or_cores() {
        for dns in [
            "{enable: false, enhanced-mode: fake-ip}",
            "{enable: true, enhanced-mode: redir-host}",
            "{enable: true, enhanced-mode: fake-ip}",
        ] {
            let config =
                apply(yaml(&format!("dns: {dns}\nrules: ['MATCH,DIRECT']")), true).unwrap();
            assert_eq!(config["rules"].as_sequence().unwrap().len(), 1);
        }
        let original = yaml(
            "dns: {enable: true, enhanced-mode: fake-ip, fake-ip-range6: 'fd12::1/64'}\nrules: ['MATCH,DIRECT']",
        );
        assert_eq!(
            apply(original, false).unwrap()["rules"]
                .as_sequence()
                .unwrap()
                .len(),
            1
        );
    }

    #[test]
    fn invalid_ranges_and_rule_shapes_are_rejected() {
        for range in ["bad", "192.0.2.1/24", "fd12::1/129"] {
            assert!(
                apply(
                    yaml(&format!(
                        "dns: {{enable: true, enhanced-mode: fake-ip, fake-ip-range6: '{range}'}}"
                    )),
                    true
                )
                .is_err()
            );
        }
        assert!(apply(yaml("dns: {enable: true, enhanced-mode: fake-ip, fake-ip-range6: 'fd12::1/64'}\nrules: invalid"), true).is_err());
    }
}
