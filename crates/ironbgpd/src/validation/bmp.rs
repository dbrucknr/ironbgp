//! The BMP stations: each must be an address that can be dialled, given once,
//! and be told a name that BMP can carry.

use std::{collections::BTreeSet, net::SocketAddr};

use super::{Report, Subject};
use crate::config::BmpStationConfig;

pub(super) fn check(stations: &[BmpStationConfig], report: &mut Report) {
    let mut seen = BTreeSet::new();
    for station in stations {
        let address = SocketAddr::new(station.address, station.port);
        let subject = |field| Subject::BmpStation { address, field };
        if station.port == 0 {
            report.error(subject("port"), "is 0, which no station can listen on");
        }
        let ip = station.address.to_canonical();
        let broadcast = matches!(ip, std::net::IpAddr::V4(v4) if v4.is_broadcast());
        if ip.is_unspecified() || ip.is_multicast() || broadcast {
            report.error(subject("address"), "is not the address of one host");
        }
        // Two connections would be told the same, and the metrics of the two
        // could not be told apart.
        if !seen.insert((ip, station.port)) {
            report.error(subject("address"), "is configured twice");
        }
        if let Some(name) = &station.system_name
            && !BmpStationConfig::is_system_name(name)
        {
            report.error(
                subject("system_name"),
                format!(
                    "must be 1 to {} printable ASCII characters (RFC 7854 section 4.4: \
                     sysName is an ASCII string)",
                    BmpStationConfig::MAX_SYSTEM_NAME
                ),
            );
        }
    }
}
