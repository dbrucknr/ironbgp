//! What the FRR router holds, read from its own JSON: the Loc-RIB
//! (`show bgp <afi> unicast detail json`) and the routes its import policy
//! refused (`show bgp <afi> unicast neighbors <speaker> filtered-routes json`,
//! which needs `soft-reconfiguration inbound`).

use std::collections::{BTreeMap, BTreeSet};
use std::net::IpAddr;

use serde_json::Value;

use super::model::{Net, Origin, PeerRoute, SPEAKER_V4};

/// The routes the router selected from the speaker, by prefix.
///
/// A prefix the router holds only from somewhere else, or holds from the
/// speaker without selecting it, is not the speaker's: the lab has one peer,
/// so either would be a surprise worth seeing, and it is listed in
/// `unselected`.
#[derive(Debug, Default)]
pub struct Rib {
    pub routes: BTreeMap<Net, PeerRoute>,
    pub unselected: Vec<String>,
    /// Routes whose selected path from the speaker the router marks stale
    /// (RFC 4724 §4.2: kept after the session ended, until End-of-RIB or a
    /// timer): FRR's `"stale": true`.
    pub stale: BTreeSet<Net>,
}

/// Parses `show bgp <afi> unicast detail json`.
///
/// # Errors
///
/// When the text is not that JSON.
pub fn parse_rib(text: &str) -> Result<Rib, String> {
    let v: Value = serde_json::from_str(text).map_err(|e| format!("RIB JSON: {e}"))?;
    let routes = v
        .get("routes")
        .and_then(Value::as_object)
        .ok_or("RIB JSON has no routes object")?;
    let mut rib = Rib::default();
    for (key, paths) in routes {
        let p = Net::parse(key)?;
        let paths = paths
            .as_array()
            .ok_or_else(|| format!("{key}: paths not a list"))?;
        let from_speaker = |path: &&Value| {
            path.pointer("/peer/peerId").and_then(Value::as_str) == Some(&SPEAKER_V4.to_string())
        };
        let best = |path: &&Value| {
            path.pointer("/bestpath/overall").and_then(Value::as_bool) == Some(true)
                && path.get("valid").and_then(Value::as_bool) == Some(true)
        };
        match paths.iter().find(|x| from_speaker(x) && best(x)) {
            Some(path) => {
                if path.get("stale").and_then(Value::as_bool) == Some(true) {
                    rib.stale.insert(p);
                }
                rib.routes.insert(p, route(key, path)?);
            }
            None => rib.unselected.push(key.clone()),
        }
    }
    Ok(rib)
}

fn route(key: &str, path: &Value) -> Result<PeerRoute, String> {
    let origin = match path.get("origin").and_then(Value::as_str) {
        Some("IGP") => Origin::Igp,
        Some("EGP") => Origin::Egp,
        Some("incomplete" | "?") => Origin::Incomplete,
        o => return Err(format!("{key}: origin {o:?}")),
    };
    let as_path = path
        .pointer("/aspath/string")
        .and_then(Value::as_str)
        .ok_or_else(|| format!("{key}: no aspath"))?
        .to_owned();
    // The global next hop; FRR lists an IPv6 link-local one beside it.
    let next_hop = path
        .get("nexthops")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|h| h.get("scope").and_then(Value::as_str) != Some("link-local"))
        .find_map(|h| h.get("ip").and_then(Value::as_str))
        .ok_or_else(|| format!("{key}: no next hop"))?
        .parse::<IpAddr>()
        .map_err(|e| format!("{key}: {e}"))?;
    let communities = path
        .pointer("/community/list")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|c| {
            let c = c.as_str().unwrap_or("");
            let (a, b) = c
                .split_once(':')
                .ok_or_else(|| format!("{key}: community {c}"))?;
            let a: u32 = a.parse().map_err(|_| format!("{key}: community {c}"))?;
            let b: u32 = b.parse().map_err(|_| format!("{key}: community {c}"))?;
            Ok((a << 16) | b)
        })
        .collect::<Result<BTreeSet<u32>, String>>()?;
    let large = path
        .pointer("/largeCommunity/list")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|c| {
            let c = c.as_str().unwrap_or("");
            let parts: Vec<u32> = c
                .split(':')
                .map(|x| x.parse().map_err(|_| format!("{key}: large community {c}")))
                .collect::<Result<_, _>>()?;
            match parts[..] {
                [a, b, d] => Ok([a, b, d]),
                _ => Err(format!("{key}: large community {c}")),
            }
        })
        .collect::<Result<BTreeSet<[u32; 3]>, String>>()?;
    let med = path
        .get("metric")
        .and_then(Value::as_u64)
        .and_then(|m| u32::try_from(m).ok());
    Ok(PeerRoute {
        origin,
        as_path,
        next_hop,
        med,
        // The router's own table always has a LOCAL_PREF (its default);
        // whether one came over the wire is judged from the capture.
        local_pref: None,
        communities,
        large,
        other: Vec::new(),
    })
}

/// Parses `... neighbors <peer> filtered-routes detail json`: the routes
/// the import policy refused, with their attributes as received. FRR 10.7
/// keys them `receivedRoutes` (older versions `filteredRoutes`), each a
/// prefix object with its `paths`.
///
/// # Errors
///
/// When the text is not that JSON or a route does not parse.
pub fn parse_filtered(text: &str) -> Result<BTreeMap<Net, PeerRoute>, String> {
    if text.trim().is_empty() {
        return Ok(BTreeMap::new());
    }
    let v: Value = serde_json::from_str(text).map_err(|e| format!("filtered JSON: {e}"))?;
    let Some(map) = v
        .get("receivedRoutes")
        .or_else(|| v.get("filteredRoutes"))
        .and_then(Value::as_object)
    else {
        // FRR prints neither key when nothing was refused.
        return Ok(BTreeMap::new());
    };
    let mut out = BTreeMap::new();
    for (k, entry) in map {
        let p = Net::parse(k)?;
        let path = entry
            .get("paths")
            .and_then(Value::as_array)
            .and_then(|a| {
                a.iter().find(|x| {
                    x.pointer("/peer/peerId").and_then(Value::as_str)
                        == Some(&SPEAKER_V4.to_string())
                })
            })
            .ok_or_else(|| format!("{k}: no path from the speaker in filtered-routes detail"))?;
        out.insert(p, route(k, path)?);
    }
    Ok(out)
}

/// Per family, the session state and prefixes received, from
/// `show bgp summary json`.
#[derive(Debug, Default, PartialEq)]
pub struct Summary {
    pub ipv4: Option<(String, u64)>,
    pub ipv6: Option<(String, u64)>,
}

/// Parses `show bgp summary json` for the speaker.
///
/// # Errors
///
/// When the text is not JSON.
pub fn parse_summary(text: &str) -> Result<Summary, String> {
    let v: Value = serde_json::from_str(text).map_err(|e| format!("summary JSON: {e}"))?;
    let peer = |af: &str| {
        let p = v.get(af)?.get("peers")?.get(SPEAKER_V4.to_string())?;
        Some((
            p.get("state")?.as_str()?.to_owned(),
            p.get("pfxRcd").and_then(Value::as_u64).unwrap_or(0),
        ))
    };
    Ok(Summary {
        ipv4: peer("ipv4Unicast"),
        ipv6: peer("ipv6Unicast"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frr_detail_json_parses() {
        // As FRR 10.7.1 printed it in the lab.
        let text = r#"{"vrfId": 0, "routes": { "198.18.0.1/32": [{"aspath":{"string":"64496","segments":[{"type":"as-sequence","list":[64496]}],"length":1},"origin":"IGP","valid":true,"version":1,"bestpath":{"overall":true,"selectionReason":"First path received"},"community":{"string":"64496:100 64496:666","list":["64496:100","64496:666"]},"largeCommunity":{"string":"64496:1:2","list":["64496:1:2"]},"nexthops":[{"ip":"198.51.100.2","afi":"ipv4","metric":0,"accessible":true,"used":true}],"peer":{"peerId":"198.51.100.2","routerId":"198.51.100.2","type":"external"}}],
          "2001:db8:1::/48": [{"aspath":{"string":"64496"},"origin":"IGP","valid":true,"bestpath":{"overall":true},"nexthops":[{"ip":"2001:db8:100::2","afi":"ipv6","scope":"global"},{"ip":"fe80::1","afi":"ipv6","scope":"link-local"}],"peer":{"peerId":"198.51.100.2"}}],
          "198.18.0.2/32": [{"aspath":{"string":"64496"},"origin":"IGP","valid":false,"nexthops":[{"ip":"198.51.100.2"}],"peer":{"peerId":"198.51.100.2"}}]}}"#;
        let rib = parse_rib(text).unwrap();
        assert_eq!(rib.routes.len(), 2);
        assert_eq!(rib.unselected, vec!["198.18.0.2/32".to_owned()]);
        let r = &rib.routes[&Net::parse("198.18.0.1/32").unwrap()];
        assert_eq!(r.communities.len(), 2);
        assert_eq!(r.large.iter().next(), Some(&[64496, 1, 2]));
        assert_eq!(r.med, None);
        let r6 = &rib.routes[&Net::parse("2001:db8:1::/48").unwrap()];
        assert_eq!(r6.next_hop.to_string(), "2001:db8:100::2");
    }

    #[test]
    fn filtered_routes_parse() {
        let text = r#"{"bgpTableVersion":1,"receivedRoutes":{"198.18.255.7/32":{"prefix":"198.18.255.7/32","paths":[{"aspath":{"string":"64496"},"origin":"IGP","valid":false,"community":{"list":["64496:1"]},"nexthops":[{"ip":"198.51.100.2","afi":"ipv4"}],"peer":{"peerId":"198.51.100.2"}}]}},"totalPrefixCounter":1}"#;
        let f = parse_filtered(text).unwrap();
        assert_eq!(f.len(), 1);
        assert_eq!(f.values().next().unwrap().communities.len(), 1);
        assert!(parse_filtered("{}").unwrap().is_empty());
        assert!(parse_filtered(r#"{"receivedRoutes":{"198.18.255.7/32":{"paths":[]}}}"#).is_err());
    }

    // ---- Survivors of cargo-mutants (#617). ----

    /// A route is the speaker's only when FRR selected it (`bestpath.overall`)
    /// and holds it valid: either alone is "held but not selected"
    /// (`judge.rib.set`). `"stale": true` marks it stale (RFC 4724 §4.2),
    /// which `judge.gr.retained` reads. A community `64496:100` is
    /// 64496 × 65536 + 100 (RFC 1997: "the first two octets ... the AS").
    #[test]
    fn selection_staleness_and_communities_are_read_as_frr_prints_them() {
        let path = |best: bool, valid: bool, stale: bool| {
            format!(
                r#"[{{"aspath":{{"string":"64496"}},"origin":"IGP","valid":{valid},"bestpath":{{"overall":{best}}},"stale":{stale},"community":{{"list":["64496:100"]}},"nexthops":[{{"ip":"198.51.100.2"}}],"peer":{{"peerId":"198.51.100.2"}}}}]"#
            )
        };
        let text = format!(
            r#"{{"routes":{{"198.18.0.1/32":{},"198.18.0.2/32":{},"198.18.0.3/32":{},"198.18.0.4/32":{}}}}}"#,
            path(true, true, false),
            path(true, false, false),
            path(false, true, false),
            path(true, true, true),
        );
        let rib = parse_rib(&text).unwrap();
        let n = |s: &str| Net::parse(s).unwrap();
        assert_eq!(
            rib.routes.keys().copied().collect::<Vec<_>>(),
            vec![n("198.18.0.1/32"), n("198.18.0.4/32")]
        );
        assert_eq!(rib.unselected, vec!["198.18.0.2/32", "198.18.0.3/32"]);
        assert_eq!(rib.stale, BTreeSet::from([n("198.18.0.4/32")]));
        assert_eq!(
            rib.routes[&n("198.18.0.1/32")].communities,
            BTreeSet::from([64496 * 65536 + 100])
        );
    }

    /// `show bgp summary json`: the speaker's state and prefixes received
    /// per family, as the runner polls them (`router_down_at`, the
    /// host-loss detection); a family without the speaker is `None`.
    #[test]
    fn the_summary_gives_the_speakers_state_per_family() {
        let text = r#"{"ipv4Unicast":{"routerId":"198.51.100.1","peers":{"198.51.100.2":{"state":"Established","pfxRcd":3},"198.51.100.9":{"state":"Idle"}}},
                       "ipv6Unicast":{"peers":{"198.51.100.2":{"state":"Active"}}}}"#;
        assert_eq!(
            parse_summary(text).unwrap(),
            Summary {
                ipv4: Some(("Established".into(), 3)),
                ipv6: Some(("Active".into(), 0)),
            }
        );
        assert_eq!(
            parse_summary(r#"{"ipv4Unicast":{"peers":{}}}"#).unwrap(),
            Summary::default()
        );
        assert!(parse_summary("% Unknown command").is_err());
    }
}
