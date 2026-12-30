use std::hash::{Hash, Hasher};
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::Serialize;
use tokio::net::UnixListener;
use tracing::{debug, warn};

use super::ctx::Context;
use crate::paths;
use crate::pure::fsm::State;
use crate::pure::power::power_base_state;

pub const TELEMETRY_VERSION: u32 = 2;
const ACCEPT_RETRY: Duration = Duration::from_secs(1);
const MAX_CLIENTS: usize = 16;

#[derive(Debug, Clone, Serialize)]
pub struct TelemetryFrame {
    pub version: u32,
    pub ts: u128,
    pub kind: &'static str,
    pub from: &'static str,
    pub event: &'static str,
    pub to: &'static str,
    pub ctx: FrameCtx,
    pub effectors: Vec<&'static str>,
}

impl TelemetryFrame {
    fn new(
        ctx: FrameCtx,
        kind: &'static str,
        event: &'static str,
        from: State,
        to: State,
        effectors: Vec<&'static str>,
    ) -> Self {
        Self {
            version: TELEMETRY_VERSION,
            ts: now_ms(),
            kind,
            from: from.as_str(),
            event,
            to: to.as_str(),
            ctx,
            effectors,
        }
    }

    fn to_line(&self) -> Option<Vec<u8>> {
        let mut line = serde_json::to_vec(self).ok()?;
        line.push(b'\n');
        Some(line)
    }
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct FrameCtx {
    pub lid_closed: bool,
    pub ext_mon_count: u32,
    pub inhibitor: bool,
    pub locked: bool,
    pub on_ac: bool,
    pub low_battery: bool,
    pub power_base: String,
    pub desired_profile: String,
    pub applied_profile: String,
    pub active_profile: String,
}

impl FrameCtx {
    pub fn from_context(ctx: &Context) -> Self {
        let base = power_base_state(ctx.on_ac_settled, ctx.ext_mon_count, ctx.low_battery);
        let desired = ctx
            .power_override
            .unwrap_or_else(|| ctx.power_policy.for_base(base));
        Self {
            lid_closed: ctx.lid_closed,
            ext_mon_count: ctx.ext_mon_count,
            inhibitor: ctx.inhibitor(),
            locked: ctx.locked,
            on_ac: ctx.on_ac_settled,
            low_battery: ctx.low_battery,
            power_base: base.as_str().to_string(),
            desired_profile: desired.as_str().to_string(),
            applied_profile: ctx
                .power_applied
                .map(|p| p.as_str().to_string())
                .unwrap_or_default(),
            active_profile: ctx.current_profile.clone().unwrap_or_default(),
        }
    }

    fn fingerprint(&self) -> u64 {
        let mut h = std::collections::hash_map::DefaultHasher::new();
        self.lid_closed.hash(&mut h);
        self.ext_mon_count.hash(&mut h);
        self.inhibitor.hash(&mut h);
        self.locked.hash(&mut h);
        self.on_ac.hash(&mut h);
        self.low_battery.hash(&mut h);
        self.power_base.hash(&mut h);
        self.desired_profile.hash(&mut h);
        self.applied_profile.hash(&mut h);
        self.active_profile.hash(&mut h);
        h.finish()
    }
}

pub struct TelemetryEmitter {
    sock_path: PathBuf,
    listener: Option<UnixListener>,
    clients: Vec<UnixStream>,
    last_fp: Option<u64>,
}

impl TelemetryEmitter {
    pub fn new() -> Self {
        Self::bind(paths::telemetry_sock_path())
    }

    fn bind(sock_path: PathBuf) -> Self {
        let listener = bind_listener(&sock_path);
        Self {
            sock_path,
            listener,
            clients: Vec::new(),
            last_fp: None,
        }
    }

    pub fn emit_help(
        &mut self,
        ctx: &Context,
        kind: &'static str,
        event: &'static str,
        from: State,
        to: State,
        effectors: Vec<&'static str>,
    ) {
        self.emit_if_changed(&TelemetryFrame::new(
            FrameCtx::from_context(ctx),
            kind,
            event,
            from,
            to,
            effectors,
        ));
    }

    pub async fn next_client(&self) -> UnixStream {
        let Some(listener) = self.listener.as_ref() else {
            return std::future::pending().await;
        };
        loop {
            let accepted = match listener.accept().await {
                Ok((stream, _)) => stream.into_std(),
                Err(e) => Err(e),
            };
            match accepted {
                Ok(stream) => return stream,
                Err(e) => {
                    warn!("telemetry: accept failed: {e}");
                    tokio::time::sleep(ACCEPT_RETRY).await;
                }
            }
        }
    }

    pub fn welcome(&mut self, client: UnixStream, ctx: &Context) {
        self.add_client(client, FrameCtx::from_context(ctx), ctx.state);
    }

    fn add_client(&mut self, mut client: UnixStream, ctx: FrameCtx, state: State) {
        self.clients.retain_mut(is_connected);
        let frame =
            TelemetryFrame::new(ctx, "snapshot", "ClientConnected", state, state, Vec::new());
        if let Some(line) = frame.to_line()
            && client.write_all(&line).is_ok()
        {
            if self.clients.len() >= MAX_CLIENTS {
                self.clients.remove(0);
            }
            self.clients.push(client);
            self.last_fp = None;
        }
    }

    fn emit_if_changed(&mut self, frame: &TelemetryFrame) {
        let mut h = std::collections::hash_map::DefaultHasher::new();
        frame.kind.hash(&mut h);
        frame.from.hash(&mut h);
        frame.event.hash(&mut h);
        frame.to.hash(&mut h);
        for e in &frame.effectors {
            e.hash(&mut h);
        }
        let fp = frame.ctx.fingerprint() ^ h.finish();
        if self.last_fp == Some(fp) {
            return;
        }
        if let Some(line) = frame.to_line() {
            self.clients.retain_mut(|c| c.write_all(&line).is_ok());
            self.last_fp = Some(fp);
        }
    }
}

fn is_connected(client: &mut UnixStream) -> bool {
    match client.read(&mut [0; 64]) {
        Ok(n) => n > 0,
        Err(e) => e.kind() == std::io::ErrorKind::WouldBlock,
    }
}

impl Drop for TelemetryEmitter {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.sock_path);
    }
}

fn now_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

fn bind_listener(path: &PathBuf) -> Option<UnixListener> {
    if !path.is_absolute() {
        return None;
    }
    let _ = std::fs::remove_file(path);
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let listener = UnixListener::bind(path).ok()?;
    debug!("telemetry: listening on {}", path.display());
    Some(listener)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_serialization_roundtrip() {
        let frame = TelemetryFrame {
            version: TELEMETRY_VERSION,
            ts: 1719100000000,
            kind: "transition",
            from: "LID_OPEN",
            event: "LidClose",
            to: "COUNTDOWN",
            ctx: FrameCtx {
                lid_closed: true,
                ext_mon_count: 0,
                inhibitor: false,
                locked: false,
                on_ac: true,
                low_battery: false,
                power_base: "ac".into(),
                desired_profile: "balanced".into(),
                applied_profile: "balanced".into(),
                active_profile: "ultrawide".into(),
            },
            effectors: vec!["start_grace_timer"],
        };

        let json = serde_json::to_string(&frame).expect("serialize");
        assert!(json.contains("\"version\":2"));
        assert!(json.contains("\"kind\":\"transition\""));
        assert!(json.contains("\"from\":\"LID_OPEN\""));
        assert!(json.contains("\"event\":\"LidClose\""));
        assert!(json.contains("\"to\":\"COUNTDOWN\""));
        assert!(json.contains("\"lid_closed\":true"));
        assert!(json.contains("\"ext_mon_count\":0"));
        assert!(json.contains("\"power_base\":\"ac\""));
        assert!(json.contains("\"active_profile\":\"ultrawide\""));
        assert!(json.contains("\"effectors\":[\"start_grace_timer\"]"));

        let val: serde_json::Value = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(val["version"], 2);
        assert_eq!(val["ts"], 1719100000000u64);
        assert_eq!(val["kind"], "transition");
    }

    #[test]
    fn fingerprint_ignores_identical_ctx() {
        let a = FrameCtx {
            lid_closed: false,
            ext_mon_count: 2,
            inhibitor: false,
            locked: false,
            on_ac: true,
            low_battery: false,
            power_base: "docked-ac".into(),
            desired_profile: "balanced".into(),
            applied_profile: "balanced".into(),
            active_profile: "dual".into(),
        };
        let b = a.clone();
        assert_eq!(a.fingerprint(), b.fingerprint());
    }

    fn ctx(locked: bool) -> FrameCtx {
        FrameCtx {
            lid_closed: false,
            ext_mon_count: 2,
            inhibitor: false,
            locked,
            on_ac: true,
            low_battery: false,
            power_base: "docked-ac".into(),
            desired_profile: "balanced".into(),
            applied_profile: "balanced".into(),
            active_profile: "dual".into(),
        }
    }

    fn tick(locked: bool) -> TelemetryFrame {
        TelemetryFrame::new(
            ctx(locked),
            "snapshot",
            "ReconcileTick",
            State::LidOpen,
            State::LidOpen,
            Vec::new(),
        )
    }

    fn emitter(name: &str) -> TelemetryEmitter {
        let file = format!("hyprstate-telemetry-{}-{name}.sock", std::process::id());
        TelemetryEmitter::bind(std::env::temp_dir().join(file))
    }

    async fn connect(telem: &mut TelemetryEmitter, locked: bool) -> UnixStream {
        let client = UnixStream::connect(&telem.sock_path).expect("connect");
        client.set_nonblocking(true).expect("nonblocking");
        let accepted = tokio::time::timeout(Duration::from_secs(5), telem.next_client())
            .await
            .expect("accept without a state change");
        telem.add_client(accepted, ctx(locked), State::LidOpen);
        client
    }

    fn received(client: &mut UnixStream) -> Vec<serde_json::Value> {
        let mut buf = [0; 8192];
        let n = client.read(&mut buf).unwrap_or(0);
        buf[..n]
            .split(|b| *b == b'\n')
            .filter(|line| !line.is_empty())
            .map(|line| serde_json::from_slice(line).expect("json line"))
            .collect()
    }

    #[tokio::test]
    async fn new_client_gets_current_state_without_a_change() {
        let mut telem = emitter("greet");
        telem.emit_if_changed(&tick(true));
        let mut client = connect(&mut telem, true).await;
        let frames = received(&mut client);
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0]["kind"], "snapshot");
        assert_eq!(frames[0]["to"], "LID_OPEN");
        assert_eq!(frames[0]["ctx"]["locked"], true);
    }

    #[tokio::test]
    async fn every_client_gets_changes_and_no_repeats() {
        let mut telem = emitter("many");
        let mut first = connect(&mut telem, false).await;
        let mut second = connect(&mut telem, false).await;
        received(&mut first);
        received(&mut second);
        telem.emit_if_changed(&tick(true));
        telem.emit_if_changed(&tick(true));
        assert_eq!(received(&mut first).len(), 1);
        assert_eq!(received(&mut second).len(), 1);
    }

    #[tokio::test]
    async fn closed_clients_are_dropped_when_another_connects() {
        let mut telem = emitter("closed");
        drop(connect(&mut telem, false).await);
        let _open = connect(&mut telem, false).await;
        assert_eq!(telem.clients.len(), 1);
    }

    #[tokio::test]
    async fn state_that_returns_to_the_last_frame_reaches_a_newer_client() {
        let mut telem = emitter("return");
        telem.emit_if_changed(&tick(false));
        let mut client = connect(&mut telem, true).await;
        received(&mut client);
        telem.emit_if_changed(&tick(false));
        let frames = received(&mut client);
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0]["ctx"]["locked"], false);
    }

    #[tokio::test]
    async fn oldest_client_makes_room_at_the_limit() {
        let mut telem = emitter("limit");
        let mut clients = Vec::new();
        for _ in 0..=MAX_CLIENTS {
            clients.push(connect(&mut telem, false).await);
        }
        assert_eq!(telem.clients.len(), MAX_CLIENTS);
        for client in &mut clients {
            received(client);
        }
        telem.emit_if_changed(&tick(true));
        assert!(received(&mut clients[0]).is_empty());
        assert_eq!(received(&mut clients[MAX_CLIENTS]).len(), 1);
    }
}
