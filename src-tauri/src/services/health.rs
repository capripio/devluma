//! One answer to "is everything all right?" for the status bar, the Overview and the
//! notification-area icon (ADR 0038). Reports only what was checked; changes nothing.

use serde::Serialize;

use super::hosts::HostsService;
use super::supervisor::Supervisor;
use crate::error::{ErrorCode, IpcError};
use crate::persistence::services::ServiceState;
use crate::persistence::{Database, services, sites};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Level {
    /// Something runs, and nothing is wrong.
    Ok,
    /// Nothing runs, and nothing is wrong.
    Stopped,
    /// Works only partly.
    Attention,
    /// Something that should run doesn't.
    Down,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Problem {
    pub message: String,
    /// The page of the app where it can be fixed.
    pub page: String,
    #[serde(skip)]
    pub level: Level,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Health {
    pub level: Level,
    pub problems: Vec<Problem>,
}

pub fn check(db: &Database, sup: &Supervisor, hosts: &HostsService) -> Result<Health, IpcError> {
    let (all, sites) = db.read(|c| Ok((services::list(c)?, sites::list(c)?)))?;
    let mut problems = Vec::new();
    for s in &all {
        let name = &s.instance_name;
        let found = match s.observed_state {
            ServiceState::Failed => Some((Level::Down, format!("{name} stopped unexpectedly."))),
            ServiceState::Degraded => Some((
                Level::Attention,
                format!("{name} is running but doesn't accept connections."),
            )),
            // Starting it was refused, and the port is still taken.
            ServiceState::Stopped
                if s.last_error_code.as_deref() == Some(ErrorCode::PortInUse.as_str()) =>
            {
                sup.port_conflicts(s).into_iter().next().map(|(port, by)| {
                    (
                        Level::Attention,
                        format!("{name} can't start: port {port} is in use by {by}."),
                    )
                })
            }
            _ => None,
        };
        if let Some((level, message)) = found {
            problems.push(Problem {
                message,
                page: format!("/services/{}", s.id),
                level,
            });
        }
    }
    // Names Devluma put in the hosts file that something else took out. If the file can't be
    // read, that's reported on the Hosts page; it's no proof that a line is missing.
    let wanted: Vec<&sites::Site> = sites.iter().filter(|s| s.hosts_managed).collect();
    if !wanted.is_empty()
        && let Ok(present) = hosts.managed()
    {
        let missing: Vec<String> = wanted
            .iter()
            .flat_map(|s| s.names())
            .map(|n| n.to_string())
            .filter(|n| !present.iter().any(|e| e.domain.eq_ignore_ascii_case(n)))
            .collect();
        if !missing.is_empty() {
            problems.push(Problem {
                message: format!(
                    "Not in the hosts file, so browsers can't open: {}. Apply the site again to add it.",
                    missing.join(", ")
                ),
                page: "/sites".into(),
                level: Level::Attention,
            });
        }
    }
    problems.sort_by_key(|p| std::cmp::Reverse(p.level));
    let idle = if all.iter().any(|s| s.observed_state.is_live()) {
        Level::Ok
    } else {
        Level::Stopped
    };
    Ok(Health {
        level: problems.first().map_or(idle, |p| p.level),
        problems,
    })
}
