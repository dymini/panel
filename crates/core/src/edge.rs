//! Published configuration consumed by the standalone edge proxy.

use std::collections::HashSet;

use serde::{Deserialize, Serialize};

use crate::traefik::{validate_cert_path, validate_gate, validate_route};
use crate::{
    validate_host, validate_rate_rule, EdgeGate, Error, ProxyRoute, RateRule, TlsMaterial,
};

pub const EDGE_CONTAINER: &str = "dymini-edge";
pub const EDGE_ROUTES_FILE: &str = "edge/routes.json";

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EdgeConfig {
    pub routes: Vec<ProxyRoute>,
    pub certificates: Vec<TlsMaterial>,
    pub gate: Option<EdgeGate>,
    pub tunnel_hosts: Vec<String>,
    /// Rate-limit rules evaluated directly in-process by Dymini Edge.
    #[serde(default)]
    pub rate_limits: Vec<RateRule>,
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
        for rule in &self.rate_limits {
            validate_rate_rule(rule)?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub enum EdgeEngine {
    Traefik,
    DyminiEdge,
}

impl EdgeEngine {
    pub fn container(self) -> &'static str {
        match self {
            Self::Traefik => crate::TRAEFIK_CONTAINER,
            Self::DyminiEdge => EDGE_CONTAINER,
        }
    }

    pub fn other(self) -> Self {
        match self {
            Self::Traefik => Self::DyminiEdge,
            Self::DyminiEdge => Self::Traefik,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EdgeSwitch {
    pub engine: EdgeEngine,
    pub image: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct EdgeStatus {
    pub engine: Option<EdgeEngine>,
    pub switching: bool,
    pub report: Option<EdgeReport>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct EdgeReport {
    pub requested: EdgeEngine,
    pub phase: EdgePhase,
    pub message: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub enum EdgePhase {
    Validating,
    Switching,
    Complete,
    RolledBack,
    Failed,
}
