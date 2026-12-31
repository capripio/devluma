//! Node.js apps that start on the first visit and stop when nobody uses them (ADR 0028).
//!
//! A visit is a new line in the site's access log, which its web server writes for every
//! request, answered or not. An app is in use while visits come in or a program holds a
//! connection to it (a browser tab with hot reload does, through the web server).
//!
//! An app that stopped any other way than by being idle (the user stopped it, it crashed, it
//! couldn't start) is left alone until it's started from Devluma: open tabs keep asking for
//! the page and would start it again at once.

use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use super::supervisor::{Supervisor, node_app};
use super::tunnels::TunnelService;
use crate::persistence::Database;
use crate::platform::ports;

const EVERY: Duration = Duration::from_secs(2);
const IDLE: Duration = Duration::from_secs(30 * 60);
/// In the address of Devluma's own checks (`sites::check_site`), which aren't visits.
pub const OWN_CHECK: &str = "devluma-check";
/// More new log than this between two looks isn't read in full.
const MAX_READ: u64 = 256 * 1024;

pub struct AppTraffic {
    db: Arc<Database>,
    supervisor: Arc<Supervisor>,
    tunnels: Arc<TunnelService>,
    idle: Duration,
    apps: Mutex<HashMap<String, App>>,
    /// Devluma is quitting: nothing may start any more.
    ended: AtomicBool,
}

struct App {
    /// How far the access log was read.
    offset: u64,
    last_used: Instant,
    live: bool,
    /// Devluma stopped it because it was idle.
    idled: bool,
    /// Stopped some other way: visits don't start it.
    held: bool,
}

/// What was seen of an app in one look.
#[derive(Clone, Copy, Default)]
struct Look {
    live: bool,
    visited: bool,
    /// Someone is connected, or the site is being shared.
    busy: bool,
}

#[derive(Debug, PartialEq, Eq)]
enum Action {
    Nothing,
    Start,
    Stop,
}

impl App {
    fn new(offset: u64, now: Instant) -> Self {
        Self {
            offset,
            last_used: now,
            live: false,
            idled: false,
            held: false,
        }
    }

    fn step(&mut self, look: Look, now: Instant, idle: Duration) -> Action {
        if look.live {
            if !self.live || look.visited || look.busy {
                self.last_used = now;
                self.idled = false;
            }
            self.live = true;
            self.held = false;
            if !self.idled && now.duration_since(self.last_used) >= idle {
                self.idled = true;
                return Action::Stop;
            }
            return Action::Nothing;
        }
        if self.live {
            self.live = false;
            self.held = !self.idled;
            self.idled = false;
        }
        if look.visited && !self.held {
            // If it isn't running at the next look, it failed and is held.
            self.live = true;
            self.last_used = now;
            return Action::Start;
        }
        Action::Nothing
    }
}

/// True if the log has complete new lines that aren't Devluma's own checks.
fn new_visits(log: &Path, offset: &mut u64) -> bool {
    let Ok(mut file) = std::fs::File::open(log) else {
        *offset = 0;
        return false;
    };
    let len = file.metadata().map(|m| m.len()).unwrap_or(0);
    if len < *offset {
        *offset = 0; // a new file
    }
    if len == *offset {
        return false;
    }
    let from = (*offset).max(len.saturating_sub(MAX_READ));
    let mut text = Vec::new();
    if file.seek(SeekFrom::Start(from)).is_err()
        || file.take(MAX_READ).read_to_end(&mut text).is_err()
    {
        return false;
    }
    let Some(end) = text.iter().rposition(|b| *b == b'\n') else {
        return false;
    };
    *offset = from + end as u64 + 1;
    String::from_utf8_lossy(&text[..end])
        .lines()
        .any(|l| !l.trim().is_empty() && !l.contains(OWN_CHECK))
}

impl AppTraffic {
    pub fn new(
        db: Arc<Database>,
        supervisor: Arc<Supervisor>,
        tunnels: Arc<TunnelService>,
    ) -> Arc<Self> {
        Self::with_idle(db, supervisor, tunnels, IDLE)
    }

    pub(crate) fn with_idle(
        db: Arc<Database>,
        supervisor: Arc<Supervisor>,
        tunnels: Arc<TunnelService>,
        idle: Duration,
    ) -> Arc<Self> {
        Arc::new(Self {
            db,
            supervisor,
            tunnels,
            idle,
            apps: Mutex::new(HashMap::new()),
            ended: AtomicBool::new(false),
        })
    }

    pub fn spawn_loop(self: &Arc<Self>) {
        let weak = Arc::downgrade(self);
        std::thread::spawn(move || {
            loop {
                std::thread::sleep(EVERY);
                match weak.upgrade() {
                    Some(me) if !me.ended.load(Ordering::SeqCst) => me.tick(),
                    _ => break,
                }
            }
        });
    }

    pub fn end(&self) {
        self.ended.store(true, Ordering::SeqCst);
    }

    /// One look at every app.
    pub fn tick(&self) {
        let Ok(found) = self.db.read(node_app::all) else {
            return;
        };
        let mut apps = self.apps.lock().unwrap_or_else(|e| e.into_inner());
        apps.retain(|id, _| found.iter().any(|(s, _)| &s.id == id));
        if found.is_empty() {
            return;
        }
        let shared = self.tunnels.running_sites();
        for (svc, site) in &found {
            let log = self
                .supervisor
                .service_dir(&site.web_server_service_id)
                .join("logs")
                .join(format!("site-{}.access.log", site.id));
            let app = apps.entry(svc.id.clone()).or_insert_with(|| {
                let end = std::fs::metadata(&log).map(|m| m.len()).unwrap_or(0);
                App::new(end, Instant::now())
            });
            let live = svc.observed_state.is_live();
            let look = Look {
                live,
                visited: new_visits(&log, &mut app.offset),
                busy: live
                    && (shared.contains(&site.id)
                        || svc
                            .port
                            .and_then(|p| u16::try_from(p).ok())
                            .is_some_and(ports::has_clients)),
            };
            if self.ended.load(Ordering::SeqCst) {
                return;
            }
            // Both are journaled operations; what comes of them shows at the next look.
            match app.step(look, Instant::now(), self.idle) {
                Action::Nothing => {}
                Action::Start => {
                    let _ = self.supervisor.start(&svc.id);
                }
                Action::Stop => {
                    if self.supervisor.stop(&svc.id).is_err() {
                        app.idled = false;
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIVE: Look = Look {
        live: true,
        visited: false,
        busy: false,
    };
    const STOPPED: Look = Look {
        live: false,
        visited: false,
        busy: false,
    };
    const VISIT: Look = Look {
        live: false,
        visited: true,
        busy: false,
    };

    #[test]
    fn starts_on_a_visit_and_stops_when_idle() {
        let t = Instant::now();
        let at = |s: u64| t + Duration::from_secs(s);
        let idle = Duration::from_secs(100);
        let mut a = App::new(0, t);
        assert_eq!(a.step(STOPPED, at(0), idle), Action::Nothing);
        assert_eq!(a.step(VISIT, at(500), idle), Action::Start);
        assert_eq!(a.step(LIVE, at(502), idle), Action::Nothing);
        let visited = Look {
            visited: true,
            ..LIVE
        };
        let busy = Look { busy: true, ..LIVE };
        assert_eq!(a.step(visited, at(550), idle), Action::Nothing);
        assert_eq!(a.step(busy, at(640), idle), Action::Nothing);
        assert_eq!(a.step(LIVE, at(739), idle), Action::Nothing);
        assert_eq!(a.step(LIVE, at(740), idle), Action::Stop);
        // Still stopping: not asked twice.
        assert_eq!(a.step(LIVE, at(742), idle), Action::Nothing);
        assert_eq!(a.step(STOPPED, at(744), idle), Action::Nothing);
        assert_eq!(a.step(VISIT, at(800), idle), Action::Start);
    }

    #[test]
    fn an_app_the_user_stopped_or_that_failed_stays_stopped() {
        let t = Instant::now();
        let idle = Duration::from_secs(100);
        let mut a = App::new(0, t);
        a.step(LIVE, t, idle);
        assert_eq!(a.step(VISIT, t, idle), Action::Nothing, "stopped by hand");
        assert_eq!(a.step(VISIT, t, idle), Action::Nothing);
        a.step(LIVE, t, idle); // started by hand
        let later = t + idle;
        assert_eq!(a.step(LIVE, later, idle), Action::Stop);
        assert_eq!(a.step(VISIT, later, idle), Action::Start);
        // It never came up.
        assert_eq!(a.step(VISIT, later, idle), Action::Nothing);
        assert_eq!(a.step(VISIT, later, idle), Action::Nothing);
    }

    #[test]
    fn visits_are_new_whole_lines_that_are_not_our_checks() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("a.log");
        let mut offset = 0;
        assert!(!new_visits(&log, &mut offset));
        std::fs::write(&log, "GET /?devluma-check 502\n").unwrap();
        assert!(!new_visits(&log, &mut offset));
        let mut text = std::fs::read_to_string(&log).unwrap() + "GET / 5";
        std::fs::write(&log, &text).unwrap();
        assert!(!new_visits(&log, &mut offset), "half a line");
        text += "02\n";
        std::fs::write(&log, &text).unwrap();
        assert!(new_visits(&log, &mut offset));
        assert!(!new_visits(&log, &mut offset), "only once");
        std::fs::write(&log, "GET /new 200\n").unwrap();
        assert!(new_visits(&log, &mut offset), "the log was started over");
    }
}
