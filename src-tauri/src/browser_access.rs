//! Desktop "Browser access" (pb-20261129-03): the desktop app serves the full web UI on `:4420`
//! to browsers (an iPad's Safari) that were paired from Settings, with no `patchbayd` flags.
//!
//! Two halves:
//! - [`Devices`]: named, revocable per-device credentials plus the short-lived pairing (QR + code)
//!   that mints them. Only a SHA-256 of each credential is stored, in `browser-devices.json` (0600).
//!   Possession of the desktop Settings screen is the approval, so a pairing has no second
//!   "pending" step; the desktop only names the device before the credential is issued.
//! - [`Hub`]: the listener. It follows the Mesh listen policy (`net_bind`: a wildcard never binds
//!   a public address), serves `web::router` on `listen`, and steps the loopback share server
//!   aside while it owns `:4420` (shares ride the same listener, still on the shared `web-token`).
//!
//! The shared `web-token` never unlocks the full UI here: `web.rs` checks a device credential.
//! Lifetime is this process: no helper outlives the app, and every listener task dies with it.

use std::collections::BTreeSet;
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::{Notify, broadcast};

use crate::AppState;
use crate::ipc::server::Events;
use crate::ipc::token_matches;
use crate::net_bind::{BindRetry, Binder, is_public, local_ips};

pub const ENABLED_KEY: &str = "browserAccess.enabled";
pub const LISTEN_KEY: &str = "browserAccess.listen";
pub const DEFAULT_LISTEN: &str = "0.0.0.0:4420";
const DEVICES_FILE: &str = "browser-devices.json";
/// How long a pairing (and, once scanned, the naming step) stays valid.
const PAIR_TTL: Duration = Duration::from_secs(120);
/// Wrong short codes tolerated before the pairing is thrown away.
const MAX_CODE_TRIES: u32 = 5;
const MAX_DEVICES: usize = 64;
/// No 0/O/1/I/L: the code is read off a screen and typed on a tablet.
const CODE_ALPHABET: &[u8] = b"ABCDEFGHJKMNPQRSTUVWXYZ23456789";

fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn hash(credential: &str) -> String {
    hex::encode(Sha256::digest(credential.as_bytes()))
}

#[derive(Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
struct Device {
    id: String,
    name: String,
    /// SHA-256 (hex) of the credential; the credential itself is only ever in the browser.
    hash: String,
    created_at: u64,
    last_seen: u64,
}

struct Claim {
    id: String,
    ua: String,
    /// The credential, once the desktop has named the device; handed over once.
    issued: Option<String>,
}

struct Pairing {
    code: String,
    secret: String,
    expires: SystemTime,
    tries: u32,
    claim: Option<Claim>,
    /// The bound address the user chose for this pairing: the QR and the typed address both use it.
    base: SocketAddr,
}

#[derive(Default)]
struct Inner {
    devices: Vec<Device>,
    pairing: Option<Pairing>,
    /// When `last_seen` was last written to disk, so a busy device doesn't rewrite the file.
    persisted_at: u64,
}

/// The paired browsers and the pairing in progress.
pub struct Devices {
    path: PathBuf,
    inner: Mutex<Inner>,
    /// Closes live sockets: `Some(id)` one device, `None` all of them.
    kick: broadcast::Sender<Option<String>>,
    /// Browser access is on. Off, no credential signs in (fail closed: off until `open`).
    enabled: AtomicBool,
    /// Bumped by every `open` and `close`: a connection made under an older epoch is refused.
    epoch: AtomicU64,
}

/// What the desktop shows while a pairing runs.
pub struct PairingView {
    pub code: String,
    pub secret: String,
    pub expires_at: u64,
    /// The browser that scanned or typed it (its user agent), waiting to be named.
    pub claimed_ua: Option<String>,
    /// The bound address the QR and the typed instructions name.
    pub base: SocketAddr,
}

#[derive(Debug, PartialEq, Eq)]
pub enum ClaimError {
    /// No pairing is open, or it expired, was used or ran out of tries.
    Closed,
    Wrong,
}

pub enum Poll {
    Waiting,
    Paired(String),
    Gone,
}

impl Devices {
    pub fn load(data_dir: &Path) -> Self {
        let path = data_dir.join(DEVICES_FILE);
        let devices = std::fs::read_to_string(&path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        Self {
            path,
            inner: Mutex::new(Inner { devices, ..Inner::default() }),
            kick: broadcast::channel(16).0,
            enabled: AtomicBool::new(false),
            epoch: AtomicU64::new(0),
        }
    }

    /// Write the device list. An error matters to remove and rotate: the old list on disk would
    /// sign the revoked browsers back in after a restart.
    fn save(&self, g: &mut Inner) -> std::io::Result<()> {
        g.persisted_at = now_ms();
        let json = serde_json::to_string_pretty(&g.devices)?;
        let tmp = self.path.with_extension("tmp");
        // A leftover temp file would keep its own (maybe wider) mode through the rename.
        let _ = std::fs::remove_file(&tmp);
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
        opts.open(&tmp)
            .and_then(|mut f| std::io::Write::write_all(&mut f, json.as_bytes()))
            .and_then(|_| std::fs::rename(&tmp, &self.path))
            .inspect_err(|e| tracing::warn!("could not save {}: {e}", self.path.display()))
    }

    pub fn subscribe_kick(&self) -> broadcast::Receiver<Option<String>> {
        self.kick.subscribe()
    }

    /// The device holding `credential`, marking it seen. `None` for anything else, including the
    /// shared web token.
    pub fn authenticate(&self, credential: &str) -> Option<String> {
        if !self.enabled.load(Ordering::SeqCst) || credential.is_empty() || credential.len() > 256 {
            return None;
        }
        let want = hash(credential);
        let mut g = lock(&self.inner);
        let now = now_ms();
        let mut found = None;
        // Every device is compared, so the time taken doesn't say which one matched.
        for d in g.devices.iter_mut() {
            if token_matches(&d.hash, &want) {
                d.last_seen = now;
                found = Some(d.id.clone());
            }
        }
        if found.is_some() && now.saturating_sub(g.persisted_at) > 60_000 {
            let _ = self.save(&mut g); // last-seen only
        }
        found
    }

    pub fn list(&self) -> Vec<Value> {
        lock(&self.inner)
            .devices
            .iter()
            .map(|d| json!({ "id": d.id, "name": d.name, "createdAt": d.created_at, "lastSeen": d.last_seen }))
            .collect()
    }

    /// Cut the device off now; an error says the removal did not reach disk.
    pub fn remove(&self, id: &str) -> std::io::Result<()> {
        let mut g = lock(&self.inner);
        g.devices.retain(|d| d.id != id);
        let saved = self.save(&mut g);
        let _ = self.kick.send(Some(id.to_owned()));
        saved
    }

    /// Sign every device out: each one has to pair again.
    pub fn rotate_all(&self) -> std::io::Result<()> {
        let mut g = lock(&self.inner);
        g.devices.clear();
        g.pairing = None;
        let saved = self.save(&mut g);
        let _ = self.kick.send(None);
        saved
    }

    /// A listener starts (or restarts): devices may sign in again, and every connection made
    /// under the previous listener is cut. Returns the new epoch for `live`.
    pub fn open(&self) -> u64 {
        let epoch = self.epoch.fetch_add(1, Ordering::SeqCst) + 1;
        self.enabled.store(true, Ordering::SeqCst);
        let _ = self.kick.send(None);
        epoch
    }

    /// Browser access switched off: no device signs in, every live connection is cut, the
    /// pairing ends. The paired devices are kept.
    pub fn close(&self) {
        self.enabled.store(false, Ordering::SeqCst);
        self.epoch.fetch_add(1, Ordering::SeqCst);
        lock(&self.inner).pairing = None;
        let _ = self.kick.send(None);
    }

    /// Whether a connection made under `epoch` may still be served.
    pub fn live(&self, epoch: u64) -> bool {
        self.enabled.load(Ordering::SeqCst) && self.epoch.load(Ordering::SeqCst) == epoch
    }

    /// Whether device `id`, signed in under `epoch`, may still run commands.
    pub fn authorized(&self, id: &str, epoch: u64) -> bool {
        let g = lock(&self.inner);
        self.live(epoch) && g.devices.iter().any(|d| d.id == id)
    }

    pub fn enabled(&self) -> bool {
        self.enabled.load(Ordering::SeqCst)
    }

    pub fn epoch(&self) -> u64 {
        self.epoch.load(Ordering::SeqCst)
    }

    /// A pairing on loopback, for tests that don't care about the address.
    #[cfg(test)]
    pub fn start_pairing(&self) -> PairingView {
        self.start_pairing_on(SocketAddr::from(([127, 0, 0, 1], 4420)))
    }

    /// Open a pairing for browsers that reach this computer at `base`, one of the bound addresses.
    pub fn start_pairing_on(&self, base: SocketAddr) -> PairingView {
        let pick = |n: usize| -> String {
            (0..n).map(|_| CODE_ALPHABET[rand::random::<usize>() % CODE_ALPHABET.len()] as char).collect()
        };
        let p = Pairing {
            code: pick(8),
            secret: hex::encode(rand::random::<[u8; 16]>()),
            expires: SystemTime::now() + PAIR_TTL,
            tries: 0,
            claim: None,
            base,
        };
        let view = view_of(&p);
        lock(&self.inner).pairing = Some(p);
        view
    }

    pub fn cancel_pairing(&self) {
        lock(&self.inner).pairing = None;
    }

    /// End a pairing no browser has claimed yet when its address is not in `addrs` any more: its
    /// QR and address lead nowhere, and it must not move to an address the user did not choose.
    fn drop_unreachable_pairing(&self, addrs: &[SocketAddr]) {
        let mut g = lock(&self.inner);
        if g.pairing.as_ref().is_some_and(|p| p.claim.is_none() && !addrs.contains(&p.base)) {
            g.pairing = None;
        }
    }

    /// The open pairing, if it hasn't expired.
    pub fn pairing(&self) -> Option<PairingView> {
        let mut g = lock(&self.inner);
        expire(&mut g);
        g.pairing.as_ref().map(view_of)
    }

    /// A browser presents the QR secret or the short code. One browser wins a pairing; everyone
    /// else (and a later try by the same one) gets `Closed`.
    pub fn claim(&self, given: &str, ua: &str) -> Result<String, ClaimError> {
        let mut g = lock(&self.inner);
        expire(&mut g);
        let p = g.pairing.as_mut().filter(|p| p.claim.is_none()).ok_or(ClaimError::Closed)?;
        let typed: String =
            given.chars().filter(|c| c.is_ascii_alphanumeric()).map(|c| c.to_ascii_uppercase()).collect();
        let ok = token_matches(given, &p.secret) | (typed.len() == p.code.len() && token_matches(&typed, &p.code));
        if !ok {
            p.tries += 1;
            if p.tries >= MAX_CODE_TRIES {
                g.pairing = None;
            }
            return Err(ClaimError::Wrong);
        }
        let id = hex::encode(rand::random::<[u8; 16]>());
        p.claim = Some(Claim { id: id.clone(), ua: ua.chars().take(200).collect(), issued: None });
        // Naming the device gets a fresh window of its own.
        p.expires = SystemTime::now() + PAIR_TTL;
        Ok(id)
    }

    /// The desktop names the claimed browser; its credential is issued to the next `poll`.
    pub fn finish(&self, name: &str) -> anyhow::Result<()> {
        let name = name.trim();
        anyhow::ensure!(!name.is_empty(), "give the device a name");
        let mut g = lock(&self.inner);
        expire(&mut g);
        anyhow::ensure!(g.devices.len() < MAX_DEVICES, "too many devices; remove one first");
        let waiting = g.pairing.as_ref().and_then(|p| p.claim.as_ref()).is_some_and(|c| c.issued.is_none());
        anyhow::ensure!(waiting, "no browser is waiting to be named");
        let credential = hex::encode(rand::random::<[u8; 32]>());
        let now = now_ms();
        g.devices.push(Device {
            id: hex::encode(rand::random::<[u8; 8]>()),
            name: name.chars().take(60).collect(),
            hash: hash(&credential),
            created_at: now,
            last_seen: now,
        });
        // The browser gets its credential only once the device is on disk.
        if let Err(e) = self.save(&mut g) {
            g.devices.pop();
            return Err(e.into());
        }
        if let Some(c) = g.pairing.as_mut().and_then(|p| p.claim.as_mut()) {
            c.issued = Some(credential);
        }
        Ok(())
    }

    /// The claiming browser asks whether it was named yet. The credential comes out once.
    pub fn poll(&self, claim_id: &str) -> Poll {
        let mut g = lock(&self.inner);
        expire(&mut g);
        let Some(p) = g.pairing.as_mut() else { return Poll::Gone };
        let Some(c) = p.claim.as_mut().filter(|c| token_matches(&c.id, claim_id)) else { return Poll::Gone };
        match c.issued.take() {
            Some(credential) => {
                g.pairing = None;
                Poll::Paired(credential)
            }
            None => Poll::Waiting,
        }
    }
}

fn expire(g: &mut Inner) {
    if g.pairing.as_ref().is_some_and(|p| p.expires <= SystemTime::now()) {
        g.pairing = None;
    }
}

fn view_of(p: &Pairing) -> PairingView {
    PairingView {
        code: p.code.clone(),
        secret: p.secret.clone(),
        expires_at: p.expires.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64),
        claimed_ua: p.claim.as_ref().filter(|c| c.issued.is_none()).map(|c| c.ua.clone()),
        base: p.base,
    }
}

/// The built web UI, by path (`index.html`, `assets/x.js`): bytes and mime type.
pub type Assets = Arc<dyn Fn(&str) -> Option<(Vec<u8>, String)> + Send + Sync>;

#[derive(Default)]
struct Status {
    running: bool,
    addrs: Vec<SocketAddr>,
    error: Option<String>,
}

/// The browser listener's controls. Lives in `AppState`; inert until the desktop `attach`es.
pub struct Hub {
    pub devices: Arc<Devices>,
    attached: OnceLock<(Events, Assets)>,
    stop: Mutex<Option<Arc<Notify>>>,
    /// Held through each `apply`, so two settings changes can't interleave: the listener always
    /// ends up matching the last saved settings.
    lifecycle: Mutex<()>,
    shares_stop: Mutex<Option<Arc<Notify>>>,
    status: Arc<Mutex<Status>>,
}

impl Hub {
    pub fn new(data_dir: &Path) -> Self {
        Self {
            devices: Arc::new(Devices::load(data_dir)),
            attached: OnceLock::new(),
            stop: Mutex::default(),
            lifecycle: Mutex::default(),
            shares_stop: Mutex::default(),
            status: Arc::default(),
        }
    }

    /// The desktop gives the hub what serving needs. A daemon never calls this, so every command
    /// below reports "unavailable" there.
    pub fn attach(&self, events: Events, assets: Assets) {
        let _ = self.attached.set((events, assets));
    }

    pub fn available(&self) -> bool {
        self.attached.get().is_some()
    }

    /// Registered by `shares::spawn`, so the share-only server can step aside for the full one.
    pub fn set_shares_stop(&self, stop: Arc<Notify>) {
        *lock(&self.shares_stop) = Some(stop);
    }

    fn stop_shares(&self) -> bool {
        match lock(&self.shares_stop).take() {
            Some(n) => {
                n.notify_one();
                true
            }
            None => false,
        }
    }

    /// Match the running listener to the saved settings: start, restart or stop it.
    pub fn apply(&self, state: &AppState) {
        let _one_at_a_time = lock(&self.lifecycle);
        if let Some(old) = lock(&self.stop).take() {
            old.notify_one();
        }
        let (enabled, listen) = settings(state);
        if !self.available() || !enabled {
            *lock(&self.status) = Status::default();
            state.browser.devices.close();
            if self.available() && lock(&self.shares_stop).is_none() {
                // The listener being stopped still holds the port for a moment.
                let state = state.clone();
                crate::api::spawn(async move {
                    tokio::time::sleep(Duration::from_millis(300)).await;
                    if lock(&state.browser.shares_stop).is_none() {
                        crate::shares::spawn(&state);
                    }
                });
            }
            return;
        }
        // Before the router is built: it serves only this epoch's connections.
        let epoch = self.devices.open();
        let stop = Arc::new(Notify::new());
        *lock(&self.stop) = Some(stop.clone());
        let state = state.clone();
        crate::api::spawn(async move {
            tokio::select! {
                _ = run(state, listen, epoch) => {}
                _ = stop.notified() => {}
            }
        });
    }

    pub fn status_json(&self, state: &AppState) -> Value {
        let (enabled, listen) = settings(state);
        let st = lock(&self.status);
        let urls: Vec<String> = st.addrs.iter().map(base_url).collect();
        let pairing = state.browser.devices.pairing().map(|p| {
            // One address for both ways in: the QR and the one typed next to the code.
            let address = base_url(&p.base);
            let url = format!("{address}#pair={}", p.secret);
            let qr = qr_svg(&url);
            json!({
                "code": format!("{}-{}", &p.code[..4], &p.code[4..]),
                "address": address, "url": url, "qr": qr, "expiresAt": p.expires_at,
                "claimed": p.claimed_ua.map(|ua| json!({ "ua": ua })),
            })
        });
        json!({
            "available": self.available(), "enabled": enabled, "listen": listen,
            "running": st.running, "error": st.error, "urls": urls,
            "devices": state.browser.devices.list(), "pairing": pairing,
        })
    }
}

/// Where a browser opens the UI on a bound address (IPv6 in brackets).
fn base_url(a: &SocketAddr) -> String {
    format!("http://{a}/")
}

/// The bound address a pairing uses: the one the user chose, which has to be bound right now, else
/// the first one another computer can reach, else loopback. A choice never binds anything.
fn pairing_base(addrs: &[SocketAddr], chosen: Option<&str>) -> Result<SocketAddr, String> {
    match chosen {
        Some(url) => addrs
            .iter()
            .find(|a| base_url(a) == url)
            .copied()
            .ok_or_else(|| format!("Browser access isn't listening on {url} any more. Choose another address.")),
        None => addrs
            .iter()
            .find(|a| !a.ip().is_loopback())
            .or(addrs.first())
            .copied()
            .ok_or_else(|| "Browser access isn't listening on any address yet.".to_owned()),
    }
}

/// The bound addresses this computer still has. A listener on one address named under Listen on
/// outlives its interface (it works again when the VPN is back), but until then nothing reaches it.
fn reachable(bound: Vec<SocketAddr>, local: &[IpAddr]) -> Vec<SocketAddr> {
    bound.into_iter().filter(|a| a.ip().is_loopback() || local.contains(&a.ip().to_canonical())).collect()
}

/// An SVG data URI of `text` as a QR code.
fn qr_svg(text: &str) -> Option<String> {
    let code = qrcode::QrCode::new(text.as_bytes()).ok()?;
    let svg = code.render::<qrcode::render::svg::Color>().min_dimensions(220, 220).build();
    Some(format!("data:image/svg+xml;base64,{}", base64_encode(svg.as_bytes())))
}

fn base64_encode(b: &[u8]) -> String {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.encode(b)
}

pub fn settings(state: &AppState) -> (bool, String) {
    let get = |k: &str| state.db.get_setting(k).ok().flatten().filter(|s| !s.trim().is_empty());
    (get(ENABLED_KEY).is_some_and(|v| v == "true"), get(LISTEN_KEY).unwrap_or_else(|| DEFAULT_LISTEN.to_owned()))
}

fn set_status(state: &AppState, f: impl FnOnce(&mut Status)) {
    let mut st = lock(&state.browser.status);
    f(&mut st);
    // Under the status lock, as in `pair_start`: a pairing can't start on an address leaving now.
    state.browser.devices.drop_unreachable_pairing(&st.addrs);
}

fn friendly(e: &anyhow::Error, port: u16) -> String {
    let in_use = e
        .chain()
        .filter_map(|c| c.downcast_ref::<std::io::Error>())
        .any(|io| io.kind() == std::io::ErrorKind::AddrInUse);
    if in_use {
        format!(
            "Port {port} is already in use by another program (patchbayd, perhaps). Quit it, or enter another \
             port under Listen on."
        )
    } else {
        format!("{e:#}")
    }
}

const PUBLIC_REFUSED: &str =
    "Browser access listens only on private, VPN or loopback addresses; this one is public.";

/// The listener loop: bind what the policy allows, follow interface changes, report in `status`.
async fn run(state: AppState, listen: String, epoch: u64) {
    let want: SocketAddr = match listen.trim().parse() {
        Ok(a) => a,
        Err(_) => {
            let msg = format!("\"{listen}\" is not an address like 0.0.0.0:4420");
            set_status(&state, |s| *s = Status { error: Some(msg), ..Status::default() });
            return;
        }
    };
    // Private, VPN and loopback addresses only; a wildcard binds those (net_bind).
    if is_public(want.ip()) {
        set_status(&state, |s| *s = Status { error: Some(PUBLIC_REFUSED.into()), ..Status::default() });
        return;
    }
    let hub = &state.browser;
    let Some((events, assets)) = hub.attached.get().cloned() else { return };
    let token = match crate::web_token::load_token(&state.data_dir, false) {
        Ok(t) => t,
        Err(e) => {
            let msg = format!("could not read the share token: {e:#}");
            set_status(&state, |s| *s = Status { error: Some(msg), ..Status::default() });
            return;
        }
    };
    let cfg = crate::web::Config {
        listen: want,
        ui: crate::web::Ui::Assets(assets),
        token,
        devices: Some(hub.devices.clone()),
    };
    let app = crate::web::router(state.clone(), events, cfg);
    // The loopback share server (or the listener this one replaces) owns the port until it lets go.
    hub.stop_shares();
    tokio::time::sleep(Duration::from_millis(300)).await;
    // A later apply switched off or restarted while this one was starting: it must not bind.
    // (The router took the epoch current when it was built; still live, that is `epoch`.)
    if !hub.devices.live(epoch) {
        return;
    }
    let share_addr = crate::shares::share_addr(&state);
    let mut binder = Binder::new(want);
    // One registry for every bound interface: the per-IP pre-auth cap and header-read timeout.
    let slots = crate::web::Slots::default();
    let mut retry = BindRetry::new();
    loop {
        let synced = binder
            .sync(|listener| {
                let app = app.clone();
                let slots = slots.clone();
                tokio::spawn(crate::web::serve_listener(listener, app, slots))
            })
            .await;
        let addrs: BTreeSet<SocketAddr> = binder.addrs().into_iter().collect();
        let failed = binder.failed();
        let shown = reachable(addrs.iter().copied().collect(), &local_ips());
        let error = match (&synced, failed.is_empty()) {
            (Err(e), _) => Some(friendly(e, want.port())),
            (Ok(()), false) => Some(format!(
                "Couldn't listen on {} (already in use or unavailable).",
                failed.iter().map(|a| a.to_string()).collect::<Vec<_>>().join(", ")
            )),
            (Ok(()), true) if shown.is_empty() => Some(format!(
                "This computer doesn't have the address {} right now. Reconnect its network or VPN; browsers can \
                 connect again once it is back.",
                want.ip()
            )),
            (Ok(()), true) => None,
        };
        set_status(&state, |s| {
            *s = Status { running: synced.is_ok(), addrs: shown, error }
        });
        // Shares keep working: when the full listener doesn't cover the share address (a listen
        // address that leaves out loopback, or a failed bind), the share-only server runs there.
        let covered = addrs.contains(&share_addr);
        let sharing = lock(&hub.shares_stop).is_some();
        if covered && sharing {
            hub.stop_shares();
        } else if !covered && !sharing {
            crate::shares::spawn(&state);
        }
        tokio::time::sleep(retry.wait(binder.missed(&synced))).await;
    }
}

/// Settings and device commands, called from `api.rs`.
pub mod cmd {
    use super::*;
    use crate::CmdResult;

    fn hub(state: &AppState) -> CmdResult<&Hub> {
        if !state.browser.available() {
            return Err(crate::CmdError(
                "Browser access runs in the desktop app itself; it is unavailable while patchbayd runs this folder.".into(),
            ));
        }
        Ok(&state.browser)
    }

    pub fn status(state: &AppState) -> CmdResult<Value> {
        Ok(state.browser.status_json(state))
    }

    pub fn set(state: &AppState, enabled: Option<bool>, listen: Option<String>) -> CmdResult<Value> {
        let hub = hub(state)?;
        if let Some(l) = &listen {
            let l = l.trim();
            let addr: SocketAddr =
                l.parse().map_err(|_| crate::CmdError(format!("\"{l}\" is not an address like 0.0.0.0:4420")))?;
            if addr.port() == 0 {
                return Err(crate::CmdError("enter a port, such as 0.0.0.0:4420".into()));
            }
            if is_public(addr.ip()) {
                return Err(crate::CmdError(PUBLIC_REFUSED.into()));
            }
            state.db.set_setting(LISTEN_KEY, l)?;
        }
        if let Some(on) = enabled {
            state.db.set_setting(ENABLED_KEY, if on { "true" } else { "false" })?;
        }
        hub.apply(state);
        Ok(hub.status_json(state))
    }

    /// `url`: the address the user chose, as `status` lists it.
    pub fn pair_start(state: &AppState, url: Option<String>) -> CmdResult<Value> {
        let hub = hub(state)?;
        {
            // With `apply`'s lock held, a switch-off can't slip between the check and the start.
            let _one_at_a_time = lock(&hub.lifecycle);
            if !hub.devices.enabled() {
                return Err(crate::CmdError("turn Browser access on first".into()));
            }
            // Held until the pairing exists, so its address can't leave in between (`set_status`).
            let st = lock(&hub.status);
            let base = pairing_base(&st.addrs, url.as_deref()).map_err(crate::CmdError)?;
            hub.devices.start_pairing_on(base);
        }
        Ok(hub.status_json(state))
    }

    pub fn pair_cancel(state: &AppState) -> CmdResult<Value> {
        let hub = hub(state)?;
        hub.devices.cancel_pairing();
        Ok(hub.status_json(state))
    }

    pub fn pair_finish(state: &AppState, name: String) -> CmdResult<Value> {
        let hub = hub(state)?;
        hub.devices.finish(&name)?;
        Ok(hub.status_json(state))
    }

    pub fn device_remove(state: &AppState, id: String) -> CmdResult<Value> {
        let hub = hub(state)?;
        hub.devices.remove(&id).map_err(|e| crate::CmdError(format!("removed for now, but couldn't save it: {e}")))?;
        Ok(hub.status_json(state))
    }

    pub fn rotate_all(state: &AppState) -> CmdResult<Value> {
        let hub = hub(state)?;
        hub.devices.rotate_all().map_err(|e| crate::CmdError(format!("signed out for now, but couldn't save it: {e}")))?;
        Ok(hub.status_json(state))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn devices() -> (Devices, crate::test_support::TestDir) {
        let dir = crate::test_support::TestDir::new("pb", "browser");
        let d = Devices::load(&dir);
        d.open();
        (d, dir)
    }

    /// Pair a browser end to end and return its credential.
    fn pair(d: &Devices, name: &str) -> String {
        let p = d.start_pairing();
        let claim = d.claim(&p.secret, "Safari on iPad").unwrap();
        assert!(matches!(d.poll(&claim), Poll::Waiting));
        d.finish(name).unwrap();
        match d.poll(&claim) {
            Poll::Paired(c) => c,
            _ => panic!("not paired"),
        }
    }

    #[test]
    fn a_paired_credential_authenticates_and_is_delivered_once() {
        let (d, _dir) = devices();
        let p = d.start_pairing();
        let claim = d.claim(&p.secret, "ua").unwrap();
        assert_eq!(d.pairing().unwrap().claimed_ua.as_deref(), Some("ua"));
        d.finish("iPad").unwrap();
        let Poll::Paired(cred) = d.poll(&claim) else { panic!("not paired") };
        assert!(d.authenticate(&cred).is_some());
        assert!(matches!(d.poll(&claim), Poll::Gone), "the credential is handed over once");
        assert!(d.authenticate("wrong").is_none());
        assert!(d.authenticate("").is_none());
    }

    #[test]
    fn a_pairing_is_single_use_and_the_code_works_like_the_secret() {
        let (d, _dir) = devices();
        let p = d.start_pairing();
        let typed = format!("{}-{}", &p.code[..4].to_lowercase(), &p.code[4..]);
        assert!(d.claim(&typed, "a").is_ok());
        assert_eq!(d.claim(&p.secret, "b"), Err(ClaimError::Closed), "second browser is refused");
    }

    #[test]
    fn wrong_codes_burn_the_pairing() {
        let (d, _dir) = devices();
        let p = d.start_pairing();
        for _ in 0..MAX_CODE_TRIES {
            assert_eq!(d.claim("WRONGCOD", "a"), Err(ClaimError::Wrong));
        }
        assert_eq!(d.claim(&p.secret, "a"), Err(ClaimError::Closed));
    }

    #[test]
    fn an_expired_pairing_cannot_be_claimed() {
        let (d, _dir) = devices();
        let p = d.start_pairing();
        lock(&d.inner).pairing.as_mut().unwrap().expires = SystemTime::now() - Duration::from_secs(1);
        assert_eq!(d.claim(&p.secret, "a"), Err(ClaimError::Closed));
        assert!(d.pairing().is_none());
    }

    #[test]
    fn remove_and_rotate_revoke_only_what_they_say() {
        let (d, dir) = devices();
        let (a, b) = (pair(&d, "A"), pair(&d, "B"));
        let mut kicks = d.subscribe_kick();
        let id_a = d.authenticate(&a).unwrap();
        d.remove(&id_a).unwrap();
        assert_eq!(kicks.try_recv().unwrap(), Some(id_a));
        assert!(d.authenticate(&a).is_none());
        assert!(d.authenticate(&b).is_some(), "others unchanged");
        assert_eq!(Devices::load(&dir).list().len(), 1, "saved");
        d.rotate_all().unwrap();
        assert_eq!(kicks.try_recv().unwrap(), None);
        assert!(d.authenticate(&b).is_none());
        assert!(Devices::load(&dir).list().is_empty());
    }

    #[test]
    fn only_a_hash_reaches_disk() {
        let (d, dir) = devices();
        let cred = pair(&d, "A");
        let file = std::fs::read_to_string(dir.join(DEVICES_FILE)).unwrap();
        assert!(!file.contains(&cred));
        let reloaded = Devices::load(&dir);
        assert!(reloaded.authenticate(&cred).is_none(), "off until a listener opens it");
        reloaded.open();
        assert!(reloaded.authenticate(&cred).is_some());
        // A wider leftover temp file must not carry its mode onto the saved list.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let tmp = dir.join(DEVICES_FILE).with_extension("tmp");
            std::fs::write(&tmp, "{}").unwrap();
            std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o644)).unwrap();
            pair(&d, "B");
            let mode = std::fs::metadata(dir.join(DEVICES_FILE)).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
    }

    /// An app state whose hub the desktop has attached (no window, no listener yet).
    fn attached_state(tag: &str) -> (crate::test_support::TestDir, AppState) {
        let dir = crate::test_support::short_dir(tag);
        std::fs::create_dir_all(&dir).unwrap();
        let db = Arc::new(crate::db::Db::open(&dir.join("db.sqlite")).unwrap());
        let mesh = crate::mesh::Mesh::new(db.clone(), dir.to_path_buf(), Arc::new(crate::mesh::keys::MemKeyStore::default())).unwrap();
        let state = AppState::new(db, dir.to_path_buf(), mesh, Arc::new(|_: &str, _: Value| {}));
        state.browser.attach(broadcast::channel(4).0, Arc::new(|_| None));
        (dir, state)
    }

    #[tokio::test]
    async fn a_public_address_is_refused_when_saved_and_when_started() {
        let (_dir, state) = attached_state("browser-public");
        let e = cmd::set(&state, None, Some("8.8.8.8:4420".into())).unwrap_err();
        assert!(e.0.contains("public"), "{}", e.0);
        assert!(cmd::set(&state, None, Some("192.168.1.5:4420".into())).is_ok());
        // A public address that reached the settings some other way still doesn't bind.
        let epoch = state.browser.devices.open();
        let ended = tokio::time::timeout(Duration::from_secs(3), run(state.clone(), "8.8.8.8:4420".into(), epoch)).await;
        assert!(ended.is_ok());
        assert!(lock(&state.browser.status).error.as_deref().is_some_and(|e| e.contains("public")));
    }

    fn sa(s: &str) -> SocketAddr {
        s.parse().unwrap()
    }

    fn bind_status(state: &AppState, addrs: &[&str]) {
        let addrs = addrs.iter().map(|a| sa(a)).collect();
        set_status(state, |s| *s = Status { running: true, addrs, error: None });
    }

    /// pb-20261212-22: the QR and the address typed by hand are the one the user chose, IPv4 or IPv6.
    #[test]
    fn a_pairing_uses_the_chosen_bound_address_for_the_qr_and_the_typed_address() {
        let (_dir, state) = attached_state("browser-choose");
        state.browser.devices.open();
        bind_status(&state, &["127.0.0.1:4420", "192.168.1.5:4420", "[fd00::7]:4420", "10.147.17.2:4420"]);
        for chosen in ["http://10.147.17.2:4420/", "http://[fd00::7]:4420/", "http://192.168.1.5:4420/", "http://127.0.0.1:4420/"] {
            let st = cmd::pair_start(&state, Some(chosen.into())).unwrap();
            assert!(st["urls"].as_array().unwrap().iter().any(|u| u == chosen), "it is one of the listed addresses");
            let p = &st["pairing"];
            assert_eq!(p["address"], chosen);
            let secret = state.browser.devices.pairing().unwrap().secret;
            assert_eq!(p["url"], format!("{chosen}#pair={secret}"));
            assert_eq!(p["qr"].as_str(), qr_svg(&format!("{chosen}#pair={secret}")).as_deref(), "the QR encodes that address");
        }
        // Nothing chosen: the first address another computer can reach, in any order, else loopback.
        assert_eq!(cmd::pair_start(&state, None).unwrap()["pairing"]["address"], "http://192.168.1.5:4420/");
        bind_status(&state, &["10.147.17.2:4420", "192.168.1.5:4420", "127.0.0.1:4420"]);
        assert_eq!(cmd::pair_start(&state, None).unwrap()["pairing"]["address"], "http://10.147.17.2:4420/");
        bind_status(&state, &["[::1]:4420"]);
        assert_eq!(cmd::pair_start(&state, None).unwrap()["pairing"]["address"], "http://[::1]:4420/");
    }

    /// Choosing an address only names one that is bound: it never binds, saves or falls back.
    #[test]
    fn a_pairing_refuses_an_address_that_is_not_bound() {
        let (_dir, state) = attached_state("browser-choose-refused");
        state.browser.devices.open();
        bind_status(&state, &["127.0.0.1:4420", "10.147.17.2:4420"]);
        for url in ["http://8.8.8.8:4420/", "http://192.168.1.5:4420/", "http://10.147.17.2:4421/", "http://0.0.0.0:4420/", "http://evil.example/", ""] {
            assert!(cmd::pair_start(&state, Some(url.into())).is_err(), "{url}");
            assert!(state.browser.devices.pairing().is_none(), "{url}");
        }
        assert_eq!(settings(&state).1, DEFAULT_LISTEN, "the listen setting is untouched");
        bind_status(&state, &[]);
        assert!(cmd::pair_start(&state, None).is_err(), "nothing is bound yet");
    }

    /// The chosen address disappears before a browser claims the pairing: the offer ends instead of
    /// moving to another address. Other addresses coming and going leave it alone.
    #[test]
    fn a_pairing_ends_when_its_address_disappears_before_a_claim() {
        let (_dir, state) = attached_state("browser-churn");
        let d = &state.browser.devices;
        d.open();
        bind_status(&state, &["10.147.17.2:4420", "192.168.1.5:4420"]);
        cmd::pair_start(&state, Some("http://10.147.17.2:4420/".into())).unwrap();
        bind_status(&state, &["10.147.17.2:4420"]);
        let secret = d.pairing().expect("another address leaving does not end it").secret;
        bind_status(&state, &["192.168.1.5:4420"]);
        assert!(state.browser.status_json(&state)["pairing"].is_null());
        assert_eq!(d.claim(&secret, "ua"), Err(ClaimError::Closed), "the old QR is dead");
        // Once claimed, the browser is only waiting for its name: a network blip does not end that.
        cmd::pair_start(&state, None).unwrap();
        let claim = d.claim(&d.pairing().unwrap().secret, "ua").unwrap();
        bind_status(&state, &[]);
        assert!(matches!(d.poll(&claim), Poll::Waiting));
    }

    /// Listen on names one VPN address: its listener outlives the interface, but it isn't offered.
    #[test]
    fn an_address_this_computer_lost_is_not_offered() {
        let bound = vec![sa("10.147.17.2:4420")];
        assert_eq!(reachable(bound.clone(), &["127.0.0.1".parse().unwrap(), "10.147.17.2".parse().unwrap()]), bound);
        assert!(reachable(bound, &["127.0.0.1".parse().unwrap(), "192.168.1.5".parse().unwrap()]).is_empty());
        assert_eq!(reachable(vec![sa("127.0.0.2:4420")], &[]).len(), 1, "loopback is always there");
    }

    /// The workaround in use: one explicit address under Listen on is the only one bound and offered.
    #[tokio::test]
    async fn an_explicit_listen_address_is_the_only_one_offered() {
        let (_dir, state) = attached_state("browser-explicit");
        let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let epoch = state.browser.devices.open();
        let task = tokio::spawn(run(state.clone(), format!("127.0.0.1:{port}"), epoch));
        let t0 = std::time::Instant::now();
        while !lock(&state.browser.status).running {
            assert!(t0.elapsed() < Duration::from_secs(5), "not listening");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let st = cmd::pair_start(&state, None).unwrap();
        let only = format!("http://127.0.0.1:{port}/");
        assert_eq!(st["urls"], json!([only]));
        assert_eq!(st["pairing"]["address"], only);
        assert!(st["error"].is_null());
        task.abort();
    }

    #[test]
    fn a_device_that_does_not_reach_disk_gets_no_credential() {
        let (d, dir) = devices();
        let p = d.start_pairing();
        let claim = d.claim(&p.secret, "ua").unwrap();
        std::fs::create_dir(dir.join(DEVICES_FILE).with_extension("tmp")).unwrap();
        assert!(d.finish("iPad").is_err());
        assert!(matches!(d.poll(&claim), Poll::Waiting), "no credential handed out");
        assert!(d.list().is_empty());
    }

    /// pb-20261204-38: a port held for a moment (the listener this one replaces drops its socket a moment after
    /// it is aborted) is bound again within seconds, not after a whole 10 s rescan.
    #[tokio::test]
    async fn a_port_held_for_a_moment_is_bound_again_within_seconds() {
        let (_dir, state) = attached_state("browser-retry");
        let holder = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = holder.local_addr().unwrap().port();
        let epoch = state.browser.devices.open();
        let task = tokio::spawn(run(state.clone(), format!("127.0.0.1:{port}"), epoch));
        tokio::time::sleep(Duration::from_millis(900)).await;
        assert!(!lock(&state.browser.status).running, "the port is held, so nothing listens yet");
        drop(holder);
        let t0 = std::time::Instant::now();
        while !lock(&state.browser.status).running {
            assert!(t0.elapsed() < Duration::from_secs(5), "still not listening {:?} after the port was freed", t0.elapsed());
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        task.abort();
    }

    /// A listener whose start was overtaken by a switch-off (or a restart) never binds.
    #[tokio::test]
    async fn a_listener_overtaken_by_a_switch_off_does_not_start() {
        let (_dir, state) = attached_state("browser-overtaken");
        let stale = state.browser.devices.open();
        state.browser.devices.close();
        let ended = tokio::time::timeout(Duration::from_secs(3), run(state.clone(), "127.0.0.1:0".into(), stale)).await;
        assert!(ended.is_ok(), "the overtaken listener returned instead of serving");
        assert!(!lock(&state.browser.status).running);
    }

    #[test]
    fn a_revocation_that_does_not_reach_disk_is_reported() {
        let (d, dir) = devices();
        let cred = pair(&d, "A");
        let id = d.authenticate(&cred).unwrap();
        // A directory where the temp file goes: the write fails.
        std::fs::create_dir(dir.join(DEVICES_FILE).with_extension("tmp")).unwrap();
        assert!(d.remove(&id).is_err(), "the caller hears the removal was not saved");
        assert!(d.authenticate(&cred).is_none(), "but it is cut off now");
        assert!(d.rotate_all().is_err());
    }

    #[test]
    fn switching_off_signs_every_device_out_until_it_is_on_again() {
        let (d, _dir) = devices();
        let cred = pair(&d, "A");
        let epoch = d.epoch();
        assert!(d.live(epoch) && d.authenticate(&cred).is_some());
        let id = d.authenticate(&cred).unwrap();
        assert!(d.authorized(&id, epoch) && !d.authorized("someone-else", epoch));
        let mut kicks = d.subscribe_kick();
        d.start_pairing();
        d.close();
        assert_eq!(kicks.try_recv().unwrap(), None, "live sockets are cut");
        assert!(d.authenticate(&cred).is_none(), "no sign-in while off");
        assert!(!d.live(epoch), "connections made before are refused");
        assert!(!d.authorized(&id, epoch), "and run no more commands");
        assert!(d.pairing().is_none());
        assert_eq!(d.list().len(), 1, "the paired devices are kept");
        let next = d.open();
        assert!(d.authenticate(&cred).is_some(), "on again, the device signs in");
        assert!(!d.live(epoch) && d.live(next), "but only on the new listener");
    }

    #[tokio::test]
    async fn a_port_owned_by_another_program_fails_clearly() {
        let taken = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = taken.local_addr().unwrap();
        let err = Binder::new(addr).sync(|_| tokio::spawn(async {})).await.unwrap_err();
        let msg = friendly(&err, addr.port());
        assert!(msg.contains("already in use") && msg.contains(&addr.port().to_string()), "{msg}");
    }

    #[test]
    fn finish_needs_a_waiting_browser_and_a_name() {
        let (d, _dir) = devices();
        assert!(d.finish("x").is_err());
        let p = d.start_pairing();
        d.claim(&p.secret, "a").unwrap();
        assert!(d.finish("  ").is_err());
    }
}
