//! A generic external controller that keeps a daemon's originated routes equal
//! to a desired set.
//!
//! It is **level-triggered**, following the reconcile workflow of issue #237:
//! read the inventory (`ListOriginatedRoutes`), compare it with the desired
//! set, originate what is missing or different, withdraw what is extra, then
//! read again to confirm. It remembers nothing about what it sent, so after a
//! timeout or a lost connection it assumes nothing, and a change it never
//! heard of is corrected on the next pass. Prefixes are compared in their
//! canonical form together with every attribute an origination can set.
//!
//! It assumes it is the **only writer** of originated routes: anything else in
//! the inventory is withdrawn or replaced.
//!
//! The inventory is the controller's working state, never the harness's
//! evidence: success is judged at the observer peers.
//!
//! Not yet done: detecting a daemon restart by instance ID, and starting the
//! pass again if it changes (#237). IPv4 only (`ListOriginatedRoutes` omits
//! IPv6, #120).

use std::{
    collections::BTreeMap,
    future::Future,
    net::{IpAddr, Ipv4Addr},
    time::Duration,
};

use pathvector_client::{
    PathvectorClient,
    error::ClientError,
    types::{LargeCommunity, Origin, OriginateRouteParams, Route},
};

use super::wire::Prefix;

/// Where the management API is.
#[derive(Debug, Clone, Copy)]
pub struct ManagementEndpoint {
    pub grpc_port: u16,
}

/// The one place the harness opens a management connection, so that secure
/// transport (#232: mutual TLS) is added here and nowhere else. Today it is
/// loopback plaintext.
///
/// # Errors
///
/// If the endpoint cannot be parsed. The connection itself is lazy.
pub fn connect_management(endpoint: ManagementEndpoint) -> Result<PathvectorClient, String> {
    PathvectorClient::connect(format!("http://127.0.0.1:{}", endpoint.grpc_port))
        .map_err(|e| e.to_string())
}

/// One originated route as the controller wants it: every attribute an
/// origination can set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OriginSpec {
    pub next_hop: Ipv4Addr,
    pub origin: u8,
    pub communities: Vec<u32>,
    pub large_communities: Vec<[u32; 3]>,
    pub extended_communities: Vec<[u8; 8]>,
    pub med: Option<u32>,
    pub local_pref: Option<u32>,
}

impl OriginSpec {
    /// With the community lists in one order, since theirs carries no meaning.
    fn sorted(mut self) -> Self {
        self.communities.sort_unstable();
        self.large_communities.sort_unstable();
        self.extended_communities.sort_unstable();
        self
    }

    fn params(&self, prefix: Prefix) -> OriginateRouteParams {
        OriginateRouteParams {
            prefix: prefix.to_string(),
            next_hop: self.next_hop.to_string(),
            origin: match self.origin {
                0 => Origin::Igp,
                1 => Origin::Egp,
                _ => Origin::Incomplete,
            },
            communities: self.communities.clone(),
            large_communities: self
                .large_communities
                .iter()
                .map(|&[global_admin, local_data1, local_data2]| LargeCommunity {
                    global_admin,
                    local_data1,
                    local_data2,
                })
                .collect(),
            extended_communities: self.extended_communities.clone(),
            local_pref: self.local_pref,
            med: self.med,
            next_hop_requirement: pathvector_client::types::NextHopRequirement::default(),
        }
    }

    /// One inventory entry.
    ///
    /// # Errors
    ///
    /// If the prefix or next hop is not IPv4.
    pub fn from_route(route: &Route) -> Result<(Prefix, Self), String> {
        let prefix = route
            .prefix
            .split_once('/')
            .and_then(|(addr, len)| {
                let (addr, len) = (addr.parse().ok()?, len.parse().ok()?);
                (len <= 32).then(|| Prefix::new(addr, len))
            })
            .ok_or_else(|| format!("inventory prefix {:?}", route.prefix))?;
        let Some(IpAddr::V4(next_hop)) = route.next_hop else {
            return Err(format!(
                "inventory next hop of {prefix}: {:?}",
                route.next_hop
            ));
        };
        let spec = Self {
            next_hop,
            origin: match route.origin {
                Origin::Igp => 0,
                Origin::Egp => 1,
                Origin::Incomplete => 2,
                other => return Err(format!("inventory ORIGIN of {prefix}: {other:?}")),
            },
            communities: route.communities.clone(),
            large_communities: route
                .large_communities
                .iter()
                .map(|c| [c.global_admin, c.local_data1, c.local_data2])
                .collect(),
            extended_communities: route.extended_communities.clone(),
            med: route.med,
            local_pref: route.local_pref,
        };
        Ok((prefix, spec.sorted()))
    }
}

pub type Routes = BTreeMap<Prefix, OriginSpec>;

/// What one pass has to do.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Plan {
    pub withdraw: Vec<Prefix>,
    /// Missing, or present with other attributes.
    pub originate: Vec<(Prefix, OriginSpec)>,
}

impl Plan {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.withdraw.is_empty() && self.originate.is_empty()
    }
}

/// The difference between what is wanted and what the inventory lists.
#[must_use]
pub fn plan(desired: &Routes, inventory: &Routes) -> Plan {
    Plan {
        withdraw: inventory
            .keys()
            .filter(|p| !desired.contains_key(p))
            .copied()
            .collect(),
        originate: desired
            .iter()
            .filter(|&(p, want)| {
                inventory
                    .get(p)
                    .is_none_or(|have| have.clone().sorted() != want.clone().sorted())
            })
            .map(|(p, want)| (*p, want.clone()))
            .collect(),
    }
}

/// What a [`Controller::reconcile`] had to do.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Reconciled {
    pub originated: usize,
    pub withdrawn: usize,
    /// Calls that failed or went unanswered along the way.
    pub errors: usize,
}

/// Passes a reconcile makes before giving up.
const MAX_PASSES: usize = 6;

pub struct Controller {
    endpoint: ManagementEndpoint,
    client: PathvectorClient,
    pub desired: Routes,
    /// Bound on each RPC.
    pub limit: Duration,
    /// Routes per RPC.
    pub batch: usize,
}

async fn bounded<T>(
    what: &str,
    limit: Duration,
    call: impl Future<Output = Result<T, ClientError>>,
) -> Result<T, String> {
    tokio::time::timeout(limit, call)
        .await
        .map_err(|_| format!("{what}: no answer within {limit:?}"))?
        .map_err(|e| format!("{what}: {e}"))
}

impl Controller {
    /// # Errors
    ///
    /// If the endpoint cannot be parsed.
    pub fn new(
        endpoint: ManagementEndpoint,
        limit: Duration,
        batch: usize,
    ) -> Result<Self, String> {
        Ok(Self {
            endpoint,
            client: connect_management(endpoint)?,
            desired: Routes::new(),
            limit,
            batch,
        })
    }

    /// Talks to the daemon at `endpoint` from now on, over a new connection.
    ///
    /// # Errors
    ///
    /// If the endpoint cannot be parsed.
    pub fn connect_to(&mut self, endpoint: ManagementEndpoint) -> Result<(), String> {
        self.endpoint = endpoint;
        self.client = connect_management(endpoint)?;
        Ok(())
    }

    /// The daemon's originated routes.
    ///
    /// # Errors
    ///
    /// If the call fails, goes unanswered, or lists something unreadable.
    pub async fn inventory(&mut self) -> Result<Routes, String> {
        let routes = bounded(
            "list_originated_routes",
            self.limit,
            self.client.list_originated_routes(),
        )
        .await?;
        routes.iter().map(OriginSpec::from_route).collect()
    }

    /// Reads the inventory and says what differs.
    ///
    /// # Errors
    ///
    /// As [`inventory`](Self::inventory).
    pub async fn plan(&mut self) -> Result<Plan, String> {
        let inventory = self.inventory().await?;
        Ok(plan(&self.desired, &inventory))
    }

    /// Sends a plan: withdrawals first, in batches.
    ///
    /// # Errors
    ///
    /// The first failed or unanswered call. Whether it took effect is unknown,
    /// and nothing after it was sent.
    pub async fn apply(&mut self, plan: &Plan) -> Result<(), String> {
        for chunk in plan.withdraw.chunks(self.batch) {
            let names = chunk.iter().map(ToString::to_string).collect();
            bounded(
                "withdraw_originated_routes",
                self.limit,
                self.client.withdraw_originated_routes(names),
            )
            .await?;
        }
        for chunk in plan.originate.chunks(self.batch) {
            let params = chunk.iter().map(|(p, spec)| spec.params(*p)).collect();
            bounded(
                "originate_routes",
                self.limit,
                self.client.originate_routes(params),
            )
            .await?;
        }
        Ok(())
    }

    /// Repeats read, compare, apply until a read shows nothing to do. After
    /// any error it reconnects and reads again.
    ///
    /// # Errors
    ///
    /// If the inventory still differs, or cannot be read, after six passes.
    pub async fn reconcile(&mut self) -> Result<Reconciled, String> {
        let mut done = Reconciled::default();
        let mut last = String::new();
        for _ in 0..MAX_PASSES {
            let result = match self.plan().await {
                Ok(plan) if plan.is_empty() => return Ok(done),
                Ok(plan) => {
                    last = format!(
                        "{} to originate, {} to withdraw",
                        plan.originate.len(),
                        plan.withdraw.len()
                    );
                    self.apply(&plan).await.map(|()| {
                        done.originated += plan.originate.len();
                        done.withdrawn += plan.withdraw.len();
                    })
                }
                Err(e) => Err(e),
            };
            if let Err(e) = result {
                done.errors += 1;
                last = e;
                self.connect_to(self.endpoint)?;
            }
        }
        Err(format!(
            "not reconciled after {MAX_PASSES} passes; last: {last}"
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn prefix(n: u8) -> Prefix {
        Prefix::new(Ipv4Addr::new(10, 0, n, 0), 24)
    }

    fn spec() -> OriginSpec {
        OriginSpec {
            next_hop: Ipv4Addr::new(192, 0, 2, 1),
            origin: 0,
            communities: vec![2, 1],
            large_communities: vec![[1, 2, 3]],
            extended_communities: vec![[0, 2, 0xfb, 0xf4, 0, 0, 0, 1]],
            med: Some(5),
            local_pref: Some(100),
        }
    }

    #[test]
    fn an_equal_inventory_needs_nothing_whatever_the_community_order() {
        let desired = Routes::from([(prefix(1), spec())]);
        let listed = Routes::from([(prefix(1), spec().sorted())]);
        assert!(plan(&desired, &listed).is_empty());
    }

    #[test]
    fn missing_and_extra_prefixes_are_originated_and_withdrawn() {
        let desired = Routes::from([(prefix(1), spec())]);
        let listed = Routes::from([(prefix(2), spec())]);
        let p = plan(&desired, &listed);
        assert_eq!(p.withdraw, [prefix(2)]);
        assert_eq!(p.originate, [(prefix(1), spec())]);
    }

    /// A replacement is seen for each attribute a request can set, alone.
    #[test]
    fn a_difference_in_any_settable_attribute_is_replaced() {
        type Alter = fn(&mut OriginSpec);
        let alterations: [Alter; 7] = [
            |s| s.next_hop = Ipv4Addr::new(192, 0, 2, 9),
            |s| s.origin = 2,
            |s| s.communities.push(3),
            |s| s.large_communities.clear(),
            |s| s.extended_communities.clear(),
            |s| s.med = None,
            |s| s.local_pref = Some(101),
        ];
        for (i, alter) in alterations.into_iter().enumerate() {
            let mut listed = spec();
            alter(&mut listed);
            let p = plan(
                &Routes::from([(prefix(1), spec())]),
                &Routes::from([(prefix(1), listed)]),
            );
            assert_eq!(p.originate.len(), 1, "alteration {i}");
            assert!(p.withdraw.is_empty());
        }
    }
}
