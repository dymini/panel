//! Published configuration consumed by the standalone edge proxy.

use std::collections::HashSet;

use serde::{Deserialize, Serialize};

use crate::traefik::{validate_cert_path, validate_gate, validate_route};
use crate::{validate_host, EdgeGate, Error, ProxyRoute, TlsMaterial};

pub const EDGE_CONTAINER: &str = "dymini-edge";
pub const EDGE_ROUTES_FILE: &str = "edge/routes.json";

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EdgeConfig {
    pub routes: Vec<ProxyRoute>,
    pub certificates: Vec<TlsMaterial>,
    pub gate: Option<EdgeGate>,
    pub tunnel_hosts: Vec<String>,
}

impl EdgeConfig {
    pub fn validate(&self) -> Result<(), Error> {
        if let Some(gate) = &self.gate {
            validate_gate(gate)?;
        }
        let mut paths = HashSet::new();
        for route in &self.routes {
            validate_route(route)?;
            if (route.gate || route.access_handoff) && self.gate.is_none() {
                return Err(Error::Validation(
                    "a gated route needs the panel gate settings".into(),
                ));
            }
            if !paths.insert((route.host.to_ascii_lowercase(), &route.path_prefix)) {
                return Err(Error::Validation(format!(
                    "duplicate edge route for {}{}",
                    route.host, route.path_prefix
                )));
            }
        }
        for material in &self.certificates {
            validate_cert_path(&material.cert_file)?;
            validate_cert_path(&material.key_file)?;
        }
        for host in &self.tunnel_hosts {
            validate_host(host)?;
        }
        Ok(())
    }
}
