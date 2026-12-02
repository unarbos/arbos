//! Shared relay state: db, config, per-room broadcast channels, box providers.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use bytes::Bytes;
use tokio::sync::{broadcast, Mutex, RwLock};

use arbos_core::wire::BoxState;

use crate::db::Db;

/// One subnet inference provider: OpenAI chat completions under `{base}/v1`, Anthropic messages
/// at `{base}/v1/messages`, cost reported in `usage.cost`.
#[derive(Clone)]
pub struct Subnet {
    pub name: &'static str,
    pub base: String,
    pub key: String,
    pub models: Arc<std::sync::Mutex<SubnetModels>>,
}

/// A provider's model list as last fetched for the catalog, and until when it is served
/// (`proxy::subnet_models`).
pub type SubnetModels = Option<(std::time::Instant, Vec<serde_json::Value>)>;

impl Subnet {
    /// The key leaves only over TLS: an `https://` base, or `http://` to this machine.
    pub fn base_ok(&self) -> bool {
        url::Url::parse(&self.base).is_ok_and(|u| {
            u.scheme() == "https"
                || u.scheme() == "http"
                    && matches!(u.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"))
        })
    }
}

/// The key is never printed.
impl std::fmt::Debug for Subnet {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Subnet")
            .field("name", &self.name)
            .field("base", &self.base)
            .field("key", &"…")
            .finish()
    }
}

#[derive(Clone)]
pub struct Config {
    pub public_url: String,
    pub data_dir: PathBuf,
    pub admin_token: Option<String>,
    pub openrouter_key: Option<String>,
    pub anthropic_key: Option<String>,
    pub openai_key: Option<String>,
    /// Bittensor subnet inference providers the relay holds a key for (`SAYGM_API_KEY`,
    /// `ENGY_API_KEY`). A model id that starts with a provider's name and a slash goes there.
    pub subnets: Vec<Subnet>,
    pub openai_base: String,
    /// Upstream for `/proxy/v1/images/generations` (OpenAI's own API; OpenRouter has no images endpoint).
    pub openai_images_base: String,
    /// Where `openai/*` chat models go when `OPENAI_API_KEY` exists (`ARBOS_OPENAI_DIRECT_BASE`,
    /// default `https://api.openai.com/v1`). OpenRouter's OpenAI route refuses our account
    /// ("blocked for a previous policy violation", 2026-10-20); the direct route is first-party.
    pub openai_direct_base: String,
    /// `ARBOS_OPENAI_ROUTE`: `direct` (default when a key exists), `openrouter`, or `auto`
    /// (= direct when `OPENAI_API_KEY` is set, else OpenRouter).
    pub openai_route: OpenAiRoute,
    pub anthropic_base: String,
    /// Snapshot new boxes are made from, from `ARBOS_DAYTONA_SNAPSHOT` (the variable keeps its
    /// name: the deploy worker and every live relay already use it). It names the agentd image
    /// version; `fleet::image_for_snapshot` turns it into a registry tag.
    pub default_snapshot: String,
    /// Directory served at `/bootstrap/{file}` to boxes (arbos-agentd binary, arbos-pi-ext.tar).
    pub bootstrap_dir: Option<PathBuf>,
    pub agentd_bin: PathBuf,
    pub local_box_image: String,
    pub box_idle_grace_ms: i64,
    /// `ARBOS_DEFAULT_PROVIDER`: where a user without a box gets one (`process|docker|gvisor|boxd`);
    /// unset = a local process. D89 sets `gvisor` on the relay host, which is where every new box
    /// goes now that Daytona is retired.
    pub default_provider: Option<String>,
    /// `ARBOS_BOXD_URL` and `ARBOS_BOXD_TOKEN_FILE`: the host's `arbos-boxd` daemon
    /// (docs/box-scaling.md §4.1). Unset = the `boxd` provider is off.
    pub boxd: Option<crate::boxd::Boxd>,
    /// Host fleet knobs (D89).
    pub fleet: crate::fleet::FleetCfg,
    /// `ARBOS_CONNECTORS_MOCK=1`: connectors answer with canned data (F1).
    pub connectors_mock: bool,
    /// `ARBOS_CHANNELS_MOCK=1`: channel sends land in `channel_outbox`; `/channels/mock/inbound` is open (F7).
    pub channels_mock: bool,
    /// `ARBOS_IMAGE_MOCK=1`: image generation answers with a labelled placeholder PNG (F10).
    pub image_mock: bool,
    /// Waits before the avatar generator's retries of a transient provider failure (timeout,
    /// 429, 5xx) on one model — 2 s then 5 s by default (`ARBOS_AVATAR_RETRY_MS=2000,5000`);
    /// tests set it empty or to zeros.
    pub avatar_retry_backoff_ms: Vec<u64>,
    /// How long one provider call for an avatar may take before it counts as a transient failure
    /// (`ARBOS_AVATAR_ATTEMPT_TIMEOUT_S`, default 40), and the whole generate's budget before a
    /// clean 504 (`ARBOS_AVATAR_TOTAL_TIMEOUT_S`, default 75). Jacob's "nuke vampire"
    /// (2026-10-26 17:4x UTC) hung on the provider past the apps' 30 s; the relay had no
    /// timeout at all, the client gave up, the dropped handler logged nothing.
    pub avatar_attempt_timeout: std::time::Duration,
    pub avatar_total_timeout: std::time::Duration,
    /// `ARBOS_VOICE_MOCK=1`: `/proxy/v1/audio/*` answer locally (F11).
    pub voice_mock: bool,
    /// OpenAI-compatible base for audio (STT/TTS); api.openai.com by default
    /// because OpenRouter carries no audio endpoints.
    pub openai_audio_base: String,
    /// `ARBOS_VAULT_MOCK=1`: two demo vault items and a local echo target (F8).
    pub vault_mock: bool,
    /// How devices sign in: GitHub OAuth (self-serve) or one-time pairing codes (self-hosters).
    pub auth_mode: AuthMode,
    pub github_client_id: Option<String>,
    pub github_client_secret: Option<String>,
    /// Extra origins `/auth/github/start` may send the browser to (`ARBOS_AUTH_REDIRECTS`,
    /// comma-separated). Each entry names one origin — `https://arbos.life` — and is compared
    /// whole: scheme, host and port. A path on an entry is ignored, and no entry is ever
    /// matched against the start of a redirect (`signin::redirect_allowed`).
    pub auth_redirects: Vec<String>,
    /// The cold wallet that takes TAO for credits (`ARBOS_DEPOSIT_ADDRESS`); unset, the relay
    /// takes no deposits (`deposits.rs`).
    pub deposit_address: Option<String>,
    /// The address every user's own deposit address is derived from (`ARBOS_DEPOSIT_ROOT`):
    /// a user is sent `<root>/arbos/deposit/<user id>`, worked out from this public key. Its secret is
    /// never here. Set, a deposit is credited by where it arrived, whoever sent it.
    pub deposit_root: Option<String>,
    /// A deposit above this many TAO is held for a person, never credited by the watcher
    /// (`ARBOS_DEPOSIT_MAX_TAO`).
    pub deposit_max_tao: f64,
    /// The most TAO the watcher credits in any 24 hours (`ARBOS_DEPOSIT_DAILY_MAX_TAO`).
    pub deposit_daily_max_tao: f64,
    /// The Bittensor node the deposit watcher reads (`ARBOS_CHAIN_RPC`).
    pub chain_rpc: String,
    /// Backprop's API key (`ARBOS_BACKPROP_API_KEY`): the subnet list and the stake quotes of
    /// the deposit screen. Unset, the screen offers TAO only. Nothing is credited from it.
    pub backprop_api_key: Option<String>,
    /// Credits a new GitHub account starts with (`ARBOS_DEFAULT_GRANT_USD`).
    pub default_grant_usd: f64,
    /// Soft per-user daily debit cap for new accounts (`ARBOS_DEFAULT_DAILY_CAP_USD`).
    /// The limit every new account starts with. One limit for the whole ledger; unlimited
    /// unless `ARBOS_DEFAULT_DAILY_CAP_USD` names a positive number.
    pub default_account_limit: crate::credits::SpendLimit,
    /// Relay-wide daily inference debit cap; reaching it trips the kill switch (`ARBOS_GLOBAL_DAILY_CAP_USD`).
    pub global_daily_cap_usd: f64,
    /// Relay-wide daily machine cost that only logs a warning (`ARBOS_GLOBAL_MACHINE_DAILY_CAP_USD`).
    pub global_machine_daily_cap_usd: f64,
    /// Machines always on (`ARBOS_ALWAYS_ON`, default on in GitHub mode): no idle auto-stop,
    /// a box per signed-in user from sign-in on, re-woken after a relay restart.
    pub always_on: bool,
    /// Our machine cost for a running box (`ARBOS_MACHINE_USD_PER_HOUR`).
    pub machine_usd_per_hour: f64,
    /// Our machine cost for a stopped box's disk (`ARBOS_MACHINE_STOPPED_USD_PER_DAY`).
    pub machine_stopped_usd_per_day: f64,
    /// `owner/repo` whose `edge` release feeds `GET /download/mac` (`ARBOS_RELEASES_REPO`).
    pub releases_repo: String,
    /// Tree avatar slugs in manifest order (`ARBOS_AVATAR_MANIFEST` / `ARBOS_AVATAR_SLUGS`).
    pub avatar_slugs: Vec<String>,
    /// Avatar colour palette in manifest order (`colors[]` / `ARBOS_AVATAR_COLORS`).
    pub avatar_colors: Vec<String>,
    /// Public site that fronts invite links (`ARBOS_SITE_URL`, default `https://arbos.life`):
    /// `<site>/i/<code>` is served by the relay's `GET /i/{code}`.
    pub site_url: String,
    /// `ARBOS_MULTI_CHAT=1`: agents may open extra chats/tabs (the "Projects ⇄" tab, box-created
    /// chats). Off by default: one chat per agent; a box asking for a new chat gets the primary one.
    pub multi_chat: bool,
}

/// How `openai/*` models reach OpenAI.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpenAiRoute {
    Auto,
    Direct,
    OpenRouter,
}

impl OpenAiRoute {
    pub fn parse(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "direct" | "openai" => OpenAiRoute::Direct,
            "openrouter" => OpenAiRoute::OpenRouter,
            _ => OpenAiRoute::Auto,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthMode {
    Github,
    Paircode,
}

impl AuthMode {
    pub fn as_str(self) -> &'static str {
        match self {
            AuthMode::Github => "github",
            AuthMode::Paircode => "paircode",
        }
    }
}

/// One frame to fan out to the other sockets in a room.
#[derive(Clone, Debug)]
pub struct RoomBroadcast {
    pub from_conn: u64,
    pub bytes: Bytes,
    /// Row seq for `ROW` frames; 0 for presence/status/error frames, which pass straight through.
    pub seq: i64,
}

/// A per-room value computed from the stored doc, valid for one `(head, floor)` — a checkpoint
/// changes the stored doc without moving the head, so both are part of the key.
pub type HeadCache<T> = std::sync::Mutex<Option<((i64, i64), T)>>;

/// Cached rebuild of a room's stored doc (checkpoint ∪ rows) at one `(head, floor)`. When the
/// head advances, only the new rows are imported; the first build runs off the socket task.
pub struct RoomDocCache {
    pub key: (i64, i64),
    pub doc: arbos_core::doc::ChatDoc,
    /// Every message of `doc` as `(id, sender)`, in list order, kept in step with it.
    ///
    /// The pre-image a push check needs: Loro's list diff reports a deletion as a count of
    /// removed entries and never the entries themselves, so without this the id of a deleted
    /// message is nowhere to be found. Rebuilding it per push is not an option — the projection
    /// costs ~15 ms at 2 000 messages and ~82 ms at 10 000 — so it is maintained from each
    /// diff instead.
    ///
    /// The sender travels with the id for the same reason the id does: once an update has
    /// removed a row, neither can be read back out of the doc, and `push_guard` needs the
    /// sender to tell a box's own unattributed row from a person's.
    pub message_ids: Vec<arbos_core::doc::MessageIdentity>,
}

/// When a room's checkpoint was last stored, and when each caller last asked for one. The
/// callers are the boxes that may reach the room, and entries older than the interval go at
/// the next request.
#[derive(Default)]
pub(crate) struct CheckpointTried {
    pub stored: Option<std::time::Instant>,
    pub callers: HashMap<String, std::time::Instant>,
}

pub struct Room {
    pub tx: broadcast::Sender<RoomBroadcast>,
    /// What each replica last told this relay about the room (room_health, #1470).
    pub replicas: crate::room_health::Replicas,
    /// `(head, rebuilt-doc verdict)` cache for `GET /chats/{id}/health`.
    pub health_cache: HeadCache<crate::room_health::DocHealth>,
    /// Rebuilt chat doc for covered-push checks and ROWS_DONE's version vector. Dropped when the
    /// room has no sockets left.
    pub doc_cache: std::sync::Mutex<Option<RoomDocCache>>,
    /// Held while a cold `doc_cache` is rebuilt, so the room's other readers wait for that
    /// build and do not each start their own.
    pub(crate) doc_build: tokio::sync::Mutex<()>,
    /// One speculative push owns the message preimage through durable admission.
    pub(crate) push_admission: tokio::sync::Mutex<()>,
    /// When a checkpoint was last asked for (`rooms::post_checkpoint` spaces the attempts).
    pub(crate) checkpoint_tried: std::sync::Mutex<CheckpointTried>,
    /// Box users (owners) with a live socket on this room: a row from a person reaches their
    /// agent live only through such a socket; without one the box is told to open the room
    /// (`boxes::after_person_row`, #2120).
    pub boxes: std::sync::Mutex<HashMap<String, u32>>,
}

impl Room {
    pub fn box_joined(&self, user_id: &str) {
        *self
            .boxes
            .lock()
            .unwrap()
            .entry(user_id.to_owned())
            .or_insert(0) += 1;
    }

    pub fn box_left(&self, user_id: &str) {
        let mut b = self.boxes.lock().unwrap();
        if let Some(n) = b.get_mut(user_id) {
            *n = n.saturating_sub(1);
            if *n == 0 {
                b.remove(user_id);
            }
        }
    }

    /// How many sockets `user_id`'s box holds on this room.
    ///
    /// One box serves every workspace of its user, and a people room is one shared room that
    /// several of those workspaces can each be an agent of — so the count, not the presence,
    /// is what says whether every one of them is on the room. The sockets themselves carry no
    /// workspace: a box dials `/room/people/{chat}` with a `Principal::Box { user_id }` and a
    /// device id that is the same across workspaces, so there is nothing here to key on but
    /// the owner.
    pub fn box_count(&self, user_id: &str) -> u32 {
        self.boxes
            .lock()
            .unwrap()
            .get(user_id)
            .copied()
            .unwrap_or(0)
    }
}

/// How the relay tells its room sockets that it is about to go down on purpose (a deploy, an
/// image-roll fallback restart, SIGTERM). `closing` flips to true once; every room socket then
/// sends a 1012 Service Restart close and ends, and `open_sockets` counts down so the restart
/// can drain before the process exits. A socket that arrives while closing is closed at once.
pub struct RestartSignal {
    planned: std::sync::Mutex<crate::restart_lifetime::State>,
    pub closing: tokio::sync::watch::Sender<bool>,
    pub open_sockets: std::sync::atomic::AtomicUsize,
    /// A planned restart is under way: no box upgrade or repair may start (#2262). Set and read
    /// under the `upgrading` lock so a run cannot slip in between the check and the restart.
    pub box_work_frozen: std::sync::atomic::AtomicBool,
    /// Users whose `create_box` is between its first row write and the new sandbox id landing
    /// in the row, with the start time (#2262: a restart in that window orphaned a sandbox).
    pub creating: std::sync::Mutex<HashMap<String, i64>>,
    /// One admission lease per user; weak entries do not retain idle users.
    creation_slots: std::sync::Mutex<HashMap<String, std::sync::Weak<tokio::sync::Mutex<()>>>>,
}

impl Default for RestartSignal {
    fn default() -> Self {
        Self {
            planned: std::sync::Mutex::new(crate::restart_lifetime::State::Serving(0)),
            closing: tokio::sync::watch::Sender::new(false),
            open_sockets: std::sync::atomic::AtomicUsize::new(0),
            box_work_frozen: std::sync::atomic::AtomicBool::new(false),
            creating: std::sync::Mutex::new(HashMap::new()),
            creation_slots: std::sync::Mutex::new(HashMap::new()),
        }
    }
}

impl RestartSignal {
    pub(crate) async fn admit_creation(self: &Arc<Self>, user_id: &str) -> CreationPermit {
        let slot = {
            let mut slots = self.creation_slots.lock().expect("creation admission lock");
            slots.retain(|_, slot| slot.strong_count() != 0);
            match slots.get(user_id).and_then(std::sync::Weak::upgrade) {
                Some(slot) => slot,
                None => {
                    let slot = Arc::new(tokio::sync::Mutex::new(()));
                    slots.insert(user_id.to_owned(), Arc::downgrade(&slot));
                    slot
                }
            }
        };
        CreationPermit {
            restart: self.clone(),
            user_id: user_id.to_owned(),
            _lease: slot.lock_owned().await,
        }
    }

    /// The guard owns cleanup before the first freeze/notice/drain await.
    pub(crate) fn begin_planned(self: &Arc<Self>) -> Option<PlannedRestart> {
        use crate::restart_lifetime::{transition, Event, State};
        let mut state = self.planned.lock().expect("planned restart lock");
        if self.is_closing() {
            return None;
        }
        let next = transition(*state, Event::Plan);
        if next == *state {
            return None;
        }
        let State::Planned { generation, .. } = next else {
            return None;
        };
        *state = next;
        Some(PlannedRestart {
            restart: self.clone(),
            generation,
        })
    }

    pub(crate) fn begin_shutdown(&self) {
        use crate::restart_lifetime::{transition, Event};
        let mut state = self.planned.lock().expect("planned restart lock");
        *state = transition(*state, Event::Shutdown);
    }

    pub fn is_closing(&self) -> bool {
        *self.closing.borrow()
    }

    pub fn box_work_frozen(&self) -> bool {
        self.box_work_frozen
            .load(std::sync::atomic::Ordering::SeqCst)
    }
}

/// An exact planned owner; a stale task may never thaw a replacement or shutdown.
pub(crate) struct PlannedRestart {
    restart: Arc<RestartSignal>,
    generation: u64,
}

impl PlannedRestart {
    pub(crate) fn advance(&self, phase: crate::restart_lifetime::Phase) -> bool {
        use crate::restart_lifetime::{transition, Event, State};
        let mut state = self.restart.planned.lock().expect("planned restart lock");
        let next = transition(
            *state,
            Event::Advance {
                generation: self.generation,
                phase,
            },
        );
        let advanced = next != *state
            && next
                == State::Planned {
                    generation: self.generation,
                    phase,
                };
        *state = next;
        advanced
    }

    pub(crate) fn release(&self) -> bool {
        use crate::restart_lifetime::{transition, Event};
        let mut state = self.restart.planned.lock().expect("planned restart lock");
        let next = transition(*state, Event::Release(self.generation));
        if next == *state {
            return false;
        }
        *state = next;
        self.restart.closing.send_replace(false);
        self.restart
            .box_work_frozen
            .store(false, std::sync::atomic::Ordering::SeqCst);
        true
    }
}

impl Drop for PlannedRestart {
    fn drop(&mut self) {
        self.release();
    }
}

/// Serializes the existence check and complete create for one user. A guard borrows the
/// permit, so cancelling a waiting caller cannot remove another creation's restart marker.
pub(crate) struct CreationPermit {
    restart: Arc<RestartSignal>,
    user_id: String,
    _lease: tokio::sync::OwnedMutexGuard<()>,
}

impl CreationPermit {
    pub(crate) fn user_id(&self) -> &str {
        &self.user_id
    }
}

/// Marks the admitted creation in flight, including cancellation, while its lease is held.
pub(crate) struct CreatingGuard<'a> {
    permit: &'a mut CreationPermit,
}

impl<'a> CreatingGuard<'a> {
    pub(crate) fn new(permit: &'a mut CreationPermit) -> Self {
        permit
            .restart
            .creating
            .lock()
            .expect("creating lock")
            .insert(permit.user_id.clone(), arbos_core::ids::now_ms());
        Self { permit }
    }
}

impl Drop for CreatingGuard<'_> {
    fn drop(&mut self) {
        if let Ok(mut markers) = self.permit.restart.creating.lock() {
            markers.remove(&self.permit.user_id);
        }
    }
}

#[derive(Clone)]
pub struct AppState {
    pub db: Db,
    pub cfg: Arc<Config>,
    pub http: reqwest::Client,
    pub rooms: Arc<RwLock<HashMap<String, Arc<Room>>>>,
    /// user_id → live state of the user's box as the relay believes it (STATUS frames, crdt-sync §8).
    pub box_states: Arc<RwLock<HashMap<String, (BoxState, i64)>>>,
    /// user_id → local child process (process provider only).
    pub local_children: Arc<Mutex<HashMap<String, tokio::process::Child>>>,
    /// user_id → (open box sockets, last disconnect ms).
    pub box_conns: Arc<Mutex<HashMap<String, (u32, i64)>>>,
    /// user_id → ms when the current wake started (for wake timing).
    pub wake_started: Arc<Mutex<HashMap<String, i64>>>,
    /// Told when a wake job is queued, so the runner takes it now and not at its next look.
    pub wake_kick: Arc<tokio::sync::Notify>,
    /// user_id → ms of the last client row; rows pushed while a box was dying must re-wake it.
    pub last_client_push: Arc<Mutex<HashMap<String, i64>>>,
    /// `POST /proxy/decisions` answers by request hash (`proxy::DecisionsCache`): every box in
    /// a people room asks the judge the same question about one message, and one answer for
    /// all of them is what makes their verdicts agree.
    pub decisions_cache: Arc<std::sync::Mutex<crate::proxy::DecisionsCache>>,
    /// Identical decision requests in flight at the same moment (the three agents of one box
    /// judge a message within milliseconds of each other): one per-key lock so the first
    /// call fills the cache and the rest read it, instead of three upstream calls with three
    /// different answers (2026-10-28 06:30: two takers for one "any of you" ask).
    pub decisions_inflight: Arc<Mutex<HashMap<String, Arc<Mutex<()>>>>>,
    /// user_id → wakes that produced no hello within the deadline (stale-box detector).
    pub stale_bounces: Arc<Mutex<HashMap<String, u32>>>,
    pub conn_seq: Arc<std::sync::atomic::AtomicU64>,
    /// Encrypts connector tokens and vault items at rest (F1, F8).
    pub relay_key: Arc<crate::connectors::crypto::RelayKey>,
    /// device_id → live `arbos-local` helper socket (F9).
    pub local_conns: crate::local::LocalConns,
    /// HS256 key for access tokens (`ARBOS_JWT_KEY`, else derived from the relay key).
    pub jwt_key: Arc<[u8; 32]>,
    /// `(fetched_at_ms, dmg_url)` for `GET /download/mac`.
    pub download_cache: Arc<Mutex<Option<(i64, String)>>>,
    /// user_id → box upgrade in progress (`POST /machine/upgrade`).
    pub upgrading: Arc<Mutex<HashMap<String, UpgradeStatus>>>,
    /// Hash of a just-rotated refresh token → (when, the pair it was rotated into). Within
    /// `signin::REFRESH_GRACE_MS` the old token gets that same pair again instead of counting
    /// as a replay, so concurrent refreshers from one device converge on one rotation.
    pub refresh_grace: Arc<Mutex<HashMap<String, (i64, serde_json::Value)>>>,
    /// Message notifications transport (APNs, a capture list in tests, or off).
    pub push: Arc<crate::push::Push>,
    /// device_id → the chat its presence says is on screen (suppresses that chat's pushes).
    pub focus: crate::notify::Focus,
    /// (chat_id, sender user) → when the row-level fallback last notified for it.
    pub fallback_sent: Arc<Mutex<HashMap<(String, String), i64>>>,
    /// Self-hosted LiveKit for calls (`LIVEKIT_*`); `None` = calls answer 503.
    pub livekit: Option<crate::livekit::LiveKit>,
    /// device_id → its last presence frame; `rooms::flush_presence` writes these to
    /// `devices.last_seen_at` in batches.
    pub presence_seen: Arc<Mutex<HashMap<String, i64>>>,
    /// user_id → when a device of theirs last talked to the relay (a presence frame or an
    /// authenticated request). `online` is answered from here first: the same stamps reach
    /// `devices.last_seen_at` only with the next presence flush, up to a minute later.
    pub user_seen: Arc<std::sync::Mutex<HashMap<String, i64>>>,
    /// project_id → what its agent is doing right now (agent-flow contract §3), in memory only.
    pub activity: Arc<Mutex<HashMap<String, ProjectActivity>>>,
    /// user_id → last HTTP call from that user's box (`/box/hello`, `/box/projects`,
    /// `/box/keepalive`). A box with no project opens no room socket; this is its heartbeat.
    pub box_http_seen: Arc<Mutex<HashMap<String, i64>>>,
    /// Users whose box said "turn running" in its last keepalive, with the time (D89: eviction skips them).
    pub turn_running: Arc<Mutex<HashMap<String, i64>>>,
    /// user_id → the last keepalive that said a turn was running. Unlike `turn_running` it stays
    /// once the turn ends: it ranks `boxd` boxes by use (`fleet::last_active_ms`).
    pub last_turn: Arc<Mutex<HashMap<String, i64>>>,
    /// Sandboxes evicted under host pressure (D89), with the time; only the user's own activity wakes them.
    pub evicted: Arc<Mutex<HashMap<String, i64>>>,
    /// Last host pressure sample (D89), for `/admin/fleet`.
    pub fleet_pressure: Arc<Mutex<Option<crate::fleet::Pressure>>>,
    /// Agent voice calls (Phase 2): caps and the LiveKit agent name.
    pub voice: Arc<crate::voice::VoiceCfg>,
    /// user_id → the box's `WS /box/voice` link (tool calls and transcript rows to agentd).
    pub voice_conns: crate::voice::VoiceConns,
    /// The snapshot new boxes are made from, switchable at runtime (`POST /admin/snapshot/default`)
    /// so an image roll no longer restarts the relay — every restart dropped every client's websocket
    /// (2026-10-22 18:5x: four restarts in 95 min, "Reconnecting…" banners in Jacob's chats).
    pub default_snapshot: Arc<std::sync::RwLock<String>>,
    /// Process start, for `healthz.uptime_s` (a restart storm shows as a short uptime).
    pub started_at: std::time::Instant,
    /// Planned-restart signal: room sockets close with 1012 when it flips (`restart.rs`).
    pub restart: Arc<RestartSignal>,
    /// Bumped once per device revocation (`signin::revoke_device_everywhere`). A live room
    /// socket resolved its principal at upgrade and never looks again, so without this a
    /// revoked device keeps reading and writing until it disconnects. The value is a counter
    /// rather than the device id: a watch channel keeps only the latest value, so two
    /// revocations in the same moment would hide one another. Watchers re-read
    /// `device_status`, which is the authority.
    pub revocations: Arc<tokio::sync::watch::Sender<u64>>,
    /// `call:project` → when the voice worker was last dispatched for it (no double dispatch).
    pub voice_dispatched: Arc<Mutex<HashMap<String, i64>>>,
    /// What the voice worker last reported about itself (`POST /voice/worker/hello`).
    pub voice_worker: Arc<Mutex<Option<serde_json::Value>>>,
    /// What landed in a chat while an agent call is live there (#1832): per (call, agent), the
    /// finished bubbles and human messages the voice worker long-polls into the call's context.
    pub voice_inbox: crate::voice::VoiceInbox,
    /// The image provider's last health probe (`images::probe_provider`, every 5 min and on
    /// `GET /admin/images/health?probe=1`); `healthz.images` reads it.
    pub image_health: Arc<Mutex<Option<crate::images::ImageHealth>>>,
    /// device_id → the app version it last reported (`X-Arbos-Client`), see `releases.rs`.
    pub client_seen: Arc<crate::releases::ClientSeen>,
    /// Chats on Matrix (D88): mode, homeserver tokens and the outbox wake-up.
    pub matrix: Arc<crate::matrix::Matrix>,
    /// Who is watching an agent access link's stream, and how to wake them. Holds the set of
    /// accounts with a live link, which the announce path reads before it does anything else —
    /// an account without a link pays one read lock and one `is_empty`.
    pub link_hub: Arc<crate::agent_link_stream::LinkHub>,
}

impl AppState {
    /// The snapshot new boxes are created from: the runtime override when set, else the configured one.
    pub fn default_snapshot(&self) -> String {
        let cur = self
            .default_snapshot
            .read()
            .map(|s| s.clone())
            .unwrap_or_default();
        if cur.is_empty() {
            self.cfg.default_snapshot.clone()
        } else {
            cur
        }
    }
}

/// The agent's current activity as the box last reported it.
#[derive(Clone, Debug, serde::Serialize)]
pub struct ProjectActivity {
    pub chat_id: String,
    pub text: String,
    pub at: i64,
    /// Background jobs in flight for the chip ("N tasks running"; duplex design §2.4):
    /// `{ id, title, state, step, elapsed_s }` each. Absent when none run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub jobs: Option<serde_json::Value>,
}

/// An activity older than this is stale (the box died mid-turn) and is not shown.
pub const ACTIVITY_TTL_MS: i64 = 20 * 60 * 1000;

/// One running box upgrade.
#[derive(Debug, Clone)]
pub struct UpgradeStatus {
    pub phase: String,
    pub since: i64,
    pub from_snapshot: Option<String>,
    pub to_snapshot: String,
}

impl AppState {
    pub async fn room(&self, name: &str) -> Arc<Room> {
        if let Some(r) = self.rooms.read().await.get(name) {
            return r.clone();
        }
        let mut w = self.rooms.write().await;
        w.entry(name.to_owned())
            .or_insert_with(|| {
                let (tx, _) = broadcast::channel(1024);
                Arc::new(Room {
                    tx,
                    replicas: Default::default(),
                    health_cache: std::sync::Mutex::new(None),
                    doc_cache: std::sync::Mutex::new(None),
                    doc_build: tokio::sync::Mutex::new(()),
                    push_admission: tokio::sync::Mutex::new(()),
                    checkpoint_tried: Default::default(),
                    boxes: std::sync::Mutex::new(HashMap::new()),
                })
            })
            .clone()
    }

    /// Tell every live socket that some device was revoked, so each one re-reads
    /// `device_status` and closes if it was the device in question (see [`AppState::revocations`]).
    pub fn note_device_revoked(&self) {
        self.revocations.send_modify(|n| *n = n.wrapping_add(1));
    }

    /// When this user was last seen: the stored stamp, moved forward by the one in memory.
    ///
    /// The stored stamp is over the user's live devices only and every sign-in writes one, so
    /// `None` means no device of theirs is signed in. The stamp in memory cannot say that (it
    /// outlives the device that made it, and signing out is itself a request), so alone it
    /// counts for nothing: a person whose last device signed out is offline at once.
    pub fn seen_at(&self, user_id: &str, stored: Option<i64>) -> Option<i64> {
        let live = self.user_seen.lock().unwrap().get(user_id).copied();
        stored.map(|at| at.max(live.unwrap_or(at)))
    }

    /// Is this device still a live session? `false` for a revoked row and for a row that is
    /// gone, so a socket cannot outlive the row it was authorised by.
    pub fn device_is_live(&self, device_id: &str) -> bool {
        matches!(self.db.device_status(device_id), Ok(Some((_, false))))
    }

    /// The user whose box serves a project.
    pub fn user_of(&self, project_id: &str) -> Option<String> {
        self.db
            .project(project_id)
            .ok()
            .flatten()
            .map(|p| p.user_id)
    }

    /// May this principal touch this project (by id or name)? Unknown projects: no.
    pub fn allows(&self, principal: &crate::auth::Principal, project_id: &str) -> bool {
        if let Some(chat_id) = project_id.strip_prefix(crate::people::PEOPLE_ACL_PREFIX) {
            return crate::people::room_access(self, principal, chat_id);
        }
        // A server's picture slot (`servers:{id}`): its non-banned members read it and may
        // upload into it; `PATCH /servers/{id} {image_key}` (admins) is what sets the picture.
        if let Some(server_id) = project_id.strip_prefix(crate::matrix::servers::SERVER_BLOB_PREFIX)
        {
            return match principal {
                crate::auth::Principal::Device { user_id, .. } => self
                    .db
                    .server_member(server_id, user_id)
                    .ok()
                    .flatten()
                    .is_some_and(|m| m.banned_at.is_none()),
                crate::auth::Principal::Admin => true,
                crate::auth::Principal::Box { .. } => false,
            };
        }
        // A person's own picture slot (`users:{id}`): the generated previews of the avatar
        // picker's Generate tab. Only that person's devices (and the admin) read it; `PUT
        // /me/avatar {image_key}` is what makes one of them the profile picture.
        if let Some(user_id) = project_id.strip_prefix(crate::images::USER_BLOB_PREFIX) {
            return match principal {
                crate::auth::Principal::Device { user_id: me, .. } => me == user_id,
                crate::auth::Principal::Admin => true,
                crate::auth::Principal::Box { .. } => false,
            };
        }
        match self.user_of(project_id) {
            Some(u) if principal.can_access_project(&u) => true,
            // Projects together (D72 step 3): a person the owner invited drives the project too.
            Some(_) => match principal {
                crate::auth::Principal::Device { user_id, .. } => {
                    let id = self
                        .db
                        .project(project_id)
                        .ok()
                        .flatten()
                        .map(|p| p.id)
                        .unwrap_or_else(|| project_id.to_owned());
                    self.db.is_project_member(&id, user_id).unwrap_or(false)
                }
                crate::auth::Principal::Box { .. } | crate::auth::Principal::Admin => false,
            },
            None => false,
        }
    }

    /// Owner-level access: the project's own user (any of their devices, their box) or the admin;
    /// guests of a shared project are not owners.
    pub fn owns(&self, principal: &crate::auth::Principal, project_id: &str) -> bool {
        match self.user_of(project_id) {
            Some(u) => principal.can_access_project(&u),
            None => false,
        }
    }

    pub async fn box_state(&self, user_id: &str) -> (BoxState, i64) {
        self.box_states
            .read()
            .await
            .get(user_id)
            .copied()
            .unwrap_or((BoxState::Asleep, 0))
    }

    /// Box state seen from one project (its user's box).
    pub async fn project_box_state(&self, project_id: &str) -> (BoxState, i64) {
        match self.user_of(project_id) {
            Some(u) => self.box_state(&u).await,
            None => (BoxState::Asleep, 0),
        }
    }

    pub async fn set_box_state(&self, user_id: &str, st: BoxState, detail: Option<&str>) {
        let now = arbos_core::ids::now_ms();
        let changed = {
            let mut w = self.box_states.write().await;
            let prev = w.get(user_id).map(|x| x.0);
            w.insert(user_id.to_owned(), (st, now));
            prev != Some(st)
        };
        if st == BoxState::Awake {
            self.wake_started.lock().await.remove(user_id);
        }
        let arbos = match st {
            BoxState::Awake => "awake",
            BoxState::Waking => "waking",
            BoxState::Asleep => "hibernated_light",
            BoxState::Error => "error",
        };
        // The project state column mirrors the user's box for every project of that user.
        for p in self.db.projects_of_user(user_id).unwrap_or_default() {
            let _ = self.db.set_project_state(&p.id, arbos);
            if st != BoxState::Awake {
                let _ = self.db.set_workspace_state(&p.id, "stopped");
            }
        }
        if changed {
            self.broadcast_status(user_id, st, detail).await;
        }
    }

    /// `STATUS` frame to every room of every project of the user (crdt-sync §7.4, 0x0c).
    pub async fn broadcast_status(&self, user_id: &str, st: BoxState, detail: Option<&str>) {
        let frame = arbos_core::wire::Frame::new(
            arbos_core::wire::FrameType::Status,
            serde_json::to_value(arbos_core::wire::StatusHeader {
                box_state: st,
                since: arbos_core::ids::now_ms(),
                detail: detail.map(str::to_owned),
            })
            .expect("status header"),
            Bytes::new(),
        )
        .encode();
        let prefixes: Vec<String> = self
            .db
            .projects_of_user(user_id)
            .unwrap_or_default()
            .into_iter()
            .map(|p| format!("{}/", p.id))
            .collect();
        let rooms = self.rooms.read().await;
        for (name, room) in rooms.iter() {
            if prefixes.iter().any(|p| name.starts_with(p)) {
                let _ = room.tx.send(RoomBroadcast {
                    from_conn: 0,
                    bytes: frame.clone(),
                    seq: 0,
                });
            }
        }
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    //! One relay state over a fresh temp SQLite file, for unit tests across modules.

    use std::collections::HashMap;
    use std::sync::atomic::AtomicU64;
    use std::sync::Arc;

    use tokio::sync::{Mutex, RwLock};

    use arbos_core::ids::ulid;

    use super::{AppState, AuthMode, Config, RestartSignal};
    use crate::connectors::crypto::RelayKey;
    use crate::db::Db;

    pub fn test_state(auth_mode: AuthMode) -> AppState {
        let dir = std::env::temp_dir().join(format!("arbos-credits-test-{}", ulid()));
        let db = Db::open(&dir.join("relay.db")).expect("db");
        let cfg = Config {
            public_url: "http://127.0.0.1:7707".into(),
            data_dir: dir,
            admin_token: Some("adm_test".into()),
            openrouter_key: None,
            anthropic_key: None,
            openai_key: None,
            subnets: Vec::new(),
            openai_base: String::new(),
            anthropic_base: String::new(),
            default_snapshot: String::new(),
            bootstrap_dir: None,
            agentd_bin: "arbos-agentd".into(),
            local_box_image: String::new(),
            box_idle_grace_ms: 0,
            default_provider: None,
            boxd: None,
            fleet: crate::fleet::FleetCfg::default(),
            connectors_mock: true,
            channels_mock: true,
            openai_images_base: String::new(),
            openai_direct_base: "https://api.openai.com/v1".into(),
            openai_route: super::OpenAiRoute::Auto,
            image_mock: false,
            avatar_retry_backoff_ms: Vec::new(),
            avatar_attempt_timeout: std::time::Duration::from_secs(40),
            avatar_total_timeout: std::time::Duration::from_secs(75),
            voice_mock: true,
            openai_audio_base: String::new(),
            vault_mock: false,
            auth_mode,
            github_client_id: Some("id".into()),
            github_client_secret: Some("secret".into()),
            auth_redirects: Vec::new(),
            deposit_address: None,
            deposit_root: None,
            deposit_max_tao: 25.0,
            deposit_daily_max_tao: 100.0,
            chain_rpc: String::new(),
            backprop_api_key: None,
            default_grant_usd: 100.0,
            default_account_limit: crate::credits::SpendLimit::Unlimited,
            global_daily_cap_usd: 500.0,
            global_machine_daily_cap_usd: 400.0,
            always_on: false,
            machine_usd_per_hour: 0.332,
            machine_stopped_usd_per_day: 0.013,
            releases_repo: "unarbos/arbos".into(),
            site_url: "https://arbos.life".into(),
            multi_chat: false,
            avatar_slugs: crate::avatar::DEFAULT_SLUGS
                .iter()
                .map(|s| (*s).to_owned())
                .collect(),
            avatar_colors: crate::avatar::DEFAULT_COLORS
                .iter()
                .map(|s| (*s).to_owned())
                .collect(),
        };
        AppState {
            db: db.clone(),
            cfg: Arc::new(cfg),
            http: reqwest::Client::new(),
            rooms: Arc::new(RwLock::new(HashMap::new())),
            box_states: Arc::new(RwLock::new(HashMap::new())),
            local_children: Arc::new(Mutex::new(HashMap::new())),
            box_conns: Arc::new(Mutex::new(HashMap::new())),
            wake_started: Arc::new(Mutex::new(HashMap::new())),
            wake_kick: Arc::default(),
            last_client_push: Arc::new(Mutex::new(HashMap::new())),
            decisions_cache: Arc::new(std::sync::Mutex::new(Default::default())),
            decisions_inflight: Arc::new(Mutex::new(HashMap::new())),
            conn_seq: Arc::new(AtomicU64::new(0)),
            relay_key: Arc::new(RelayKey::derive("test-key")),
            jwt_key: Arc::new(RelayKey::derive("test-key").subkey("jwt")),
            download_cache: Arc::new(Mutex::new(None)),
            upgrading: Arc::new(Mutex::new(HashMap::new())),
            stale_bounces: Arc::new(Mutex::new(HashMap::new())),
            local_conns: Arc::new(Mutex::new(HashMap::new())),
            refresh_grace: Arc::new(Mutex::new(HashMap::new())),
            push: Arc::new(crate::push::Push::capture(db.clone())),
            focus: Arc::new(Mutex::new(HashMap::new())),
            fallback_sent: Arc::new(Mutex::new(HashMap::new())),
            livekit: None,
            presence_seen: Arc::new(Mutex::new(HashMap::new())),
            user_seen: Arc::default(),
            activity: Arc::new(Mutex::new(HashMap::new())),
            box_http_seen: Arc::new(Mutex::new(HashMap::new())),
            turn_running: Arc::new(Mutex::new(HashMap::new())),
            last_turn: Arc::new(Mutex::new(HashMap::new())),
            evicted: Arc::new(Mutex::new(HashMap::new())),
            fleet_pressure: Arc::new(Mutex::new(None)),
            voice: Arc::new(crate::voice::VoiceCfg::default()),
            voice_conns: Arc::new(Mutex::new(HashMap::new())),
            default_snapshot: Arc::new(std::sync::RwLock::new(String::new())),
            started_at: std::time::Instant::now(),
            restart: Arc::new(RestartSignal::default()),
            revocations: Arc::new(tokio::sync::watch::Sender::new(0)),
            voice_dispatched: Arc::new(Mutex::new(HashMap::new())),
            voice_worker: Arc::new(Mutex::new(None)),
            voice_inbox: crate::voice::VoiceInbox::default(),
            image_health: Arc::new(Mutex::new(None)),
            client_seen: Arc::new(std::sync::Mutex::new(HashMap::new())),
            matrix: crate::matrix::Matrix::new(crate::matrix::Config::off()),
            link_hub: Arc::new(crate::agent_link_stream::LinkHub::default()),
        }
    }
}
