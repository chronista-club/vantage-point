//! Hub Room を購読し、内蔵 Machine Agent（`agent@world`）で `@` 宛てのメッセージに返信する橋渡し。
//!
//! 契約の正本は chronista-hub の `hub_protocol.kdl`（channel `rooms`）。設計は design 105。
//! - data: [`RoomMessage`] / [`MachineIdentity`] / [`Addressing`]
//! - calculations: [`addressing`] / [`reply_text`] / [`machine_agent_body`] / 各 request payload
//! - actions: [`RoomCursors`]（state file）/ [`run_room_bridge`]（購読・wire 配送・返信の書き戻し）

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::{Mutex, Notify};
use tokio_util::sync::CancellationToken;

use crate::capability::{WireNotifier, WiremsgStore};

/// Room からの依頼を送り、Machine Agent の返信を受ける bridge の wire アドレス。
/// `agent@` でも engine 名でもないので、lane / session への配送対象にならない（返信が自分に戻るだけ）。
pub const BRIDGE_ADDR: &str = "hub-room@world";
/// 依頼の宛先。World runtime の Machine Agent の正本アドレス（`world.rs`）。
pub const MACHINE_AGENT_ADDR: &str = "agent@world";
/// 全マシン宛ての予約 target。
const ALL_MACHINES_TARGET: &str = "agent@machine";
/// Hub の `SendMessage` が受け付ける本文の上限（trim 後の文字数、chronista-hub `send_room_message`）。
pub const HUB_BODY_MAX_CHARS: usize = 4000;
/// 依頼からこの時間を過ぎた返信は Room に出さない（root の `created_at` で判定。返信待ちをメモリに持たない）。
pub const REPLY_TTL: Duration = Duration::from_secs(60 * 60);
/// 在籍 Room の同期周期。
pub const ROOM_SYNC_INTERVAL: Duration = Duration::from_secs(45);
/// 通知を取りこぼしても返信を拾うための保険の周期。
const REPLY_POLL_INTERVAL: Duration = Duration::from_secs(10);

// ───────────────────────────── data ─────────────────────────────

/// Hub の `RoomMessage`（camelCase）。表示用 field は使わないものを読まない。
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RoomMessage {
    pub msg_id: String,
    pub room_id: String,
    pub seq: u64,
    pub sender_kind: String,
    pub sender_id: String,
    #[serde(default)]
    pub body: Option<String>,
    #[serde(default)]
    pub target: Option<String>,
    #[serde(default)]
    pub deleted: bool,
    #[serde(default)]
    pub sender_handle: Option<String>,
}

/// このマシンを指す名前。`handle` は `resolve_handle`（例 `mito-mac.local`）、`short_host` はその `.` より前。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MachineIdentity {
    handle: String,
    short_host: Option<String>,
}

impl MachineIdentity {
    pub fn new(handle: &str) -> Self {
        let handle = handle.trim().to_lowercase();
        let short_host = handle
            .split_once('.')
            .map(|(short, _)| short.to_string())
            .filter(|s| !s.is_empty());
        Self { handle, short_host }
    }

    pub fn handle(&self) -> &str {
        &self.handle
    }

    fn names(&self) -> impl Iterator<Item = &str> {
        std::iter::once(self.handle.as_str())
            .chain(self.short_host.as_deref())
            .filter(|n| !n.is_empty())
    }
}

/// どの宛て方で自機が呼ばれたか。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Addressing {
    /// `agent@machine` / 本文先頭 `@machine`。在籍する全マシンが各自応答する。
    AllMachines,
    /// 自機の handle / short host を名指し。
    ThisMachine,
}

impl Addressing {
    fn as_str(self) -> &'static str {
        match self {
            Self::AllMachines => "all_machines",
            Self::ThisMachine => "this_machine",
        }
    }
}

// ───────────────────────────── calculations ─────────────────────────────

/// 自機が応答すべきメッセージか。ループ防止（削除済み・Machine 発言）を最優先で弾く。
pub fn addressing(msg: &RoomMessage, me: &MachineIdentity) -> Option<Addressing> {
    if msg.deleted || msg.sender_kind.eq_ignore_ascii_case("machine") {
        return None;
    }
    // target があればそれだけで決める（本文の名指しには倒さない。他マシン宛ての誤爆を防ぐ）。
    if let Some(target) = msg
        .target
        .as_deref()
        .map(str::trim)
        .filter(|t| !t.is_empty())
    {
        let target = target.to_lowercase();
        if target == ALL_MACHINES_TARGET {
            return Some(Addressing::AllMachines);
        }
        let bare = target
            .strip_prefix("agent@")
            .or_else(|| target.strip_prefix('@'))
            .unwrap_or(&target);
        return me
            .names()
            .any(|n| n == bare)
            .then_some(Addressing::ThisMachine);
    }
    // 本文の先頭トークン（空白区切り）が `@name` に完全一致するときだけ。
    let token = msg
        .body
        .as_deref()?
        .split_whitespace()
        .next()?
        .to_lowercase();
    let name = token.strip_prefix('@')?;
    if name == "machine" {
        return Some(Addressing::AllMachines);
    }
    me.names()
        .any(|n| n == name)
        .then_some(Addressing::ThisMachine)
}

/// Machine Agent の返信 body から Room に投稿する本文を取り出す。受領だけの `ack` は投稿しない。
pub fn reply_text(body: &Value) -> Option<String> {
    if body
        .get("kind")
        .and_then(Value::as_str)
        .is_some_and(|k| k.trim().eq_ignore_ascii_case("ack"))
    {
        return None;
    }
    ["message", "text", "body"]
        .iter()
        .filter_map(|key| body.get(*key).and_then(Value::as_str))
        .map(str::trim)
        .find(|t| !t.is_empty())
        .map(clamp_hub_body)
}

/// Hub の上限に収まるよう文字数で切る（切ったら末尾に省略記号）。
pub fn clamp_hub_body(text: &str) -> String {
    if text.chars().count() <= HUB_BODY_MAX_CHARS {
        return text.to_string();
    }
    let mut out: String = text.chars().take(HUB_BODY_MAX_CHARS - 1).collect();
    out.push('…');
    out
}

/// `SendMessage` 失敗時などに出す、Hub の in-band error（`{"error": "..."}`）。
fn hub_error(v: &Value) -> Option<&str> {
    v.get("error").and_then(Value::as_str)
}

fn ensure_ok(v: &Value, what: &str) -> Result<()> {
    match hub_error(v) {
        Some(e) => anyhow::bail!("hub が {what} を拒否: {e}"),
        None => Ok(()),
    }
}

/// `rooms.GetRoom` の request。
pub fn get_room_request(room_id: &str) -> Value {
    json!({ "room_id": room_id })
}

/// `rooms.SubscribeRoom` の request。初回（cursor 無し）は `after_seq` を送らず、Hub に最新 seq から始めさせる。
pub fn subscribe_request(room_id: &str, after_seq: Option<u64>) -> Value {
    match after_seq {
        Some(seq) => json!({ "room_id": room_id, "after_seq": seq }),
        None => json!({ "room_id": room_id }),
    }
}

/// `rooms.SendMessage` の request（snake_case）。Machine として話すので `as_machine` に自機の node_id。
pub fn send_message_request(room_id: &str, body: &str, as_machine: &str) -> Value {
    json!({ "room_id": room_id, "body": body, "as_machine": as_machine })
}

/// `ListRooms` の 1 件。購読判断と Machine Agent への文脈に要るものだけ。
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RoomSummary {
    pub room_id: String,
    #[serde(default)]
    pub name: String,
}

pub fn parse_room_list(v: &Value) -> Result<Vec<RoomSummary>> {
    ensure_ok(v, "ListRooms")?;
    let rooms = v.get("rooms").cloned().unwrap_or_else(|| json!([]));
    serde_json::from_value(rooms).context("ListRooms の rooms を読めない")
}

/// `GetRoom` の `machines`（在籍 Machine の node_id 一覧）。
pub fn parse_room_machines(v: &Value) -> Result<Vec<String>> {
    ensure_ok(v, "GetRoom")?;
    let machines = v
        .get("machines")
        .cloned()
        .context("GetRoom の応答に machines が無い")?;
    serde_json::from_value(machines).context("GetRoom の machines を読めない")
}

/// `SubscribeRoom` の応答。成功は snapshot、購読直前に権限を失っていれば revoked。
#[derive(Debug)]
pub enum SubscribeReply {
    Snapshot {
        last_seq: u64,
        messages: Vec<RoomMessage>,
    },
    Revoked,
}

pub fn parse_subscribe_reply(v: Value) -> Result<SubscribeReply> {
    ensure_ok(&v, "SubscribeRoom")?;
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Snapshot {
        last_seq: u64,
        #[serde(default)]
        messages: Vec<RoomMessage>,
    }
    match v.get("event").and_then(Value::as_str) {
        Some("snapshot") => {
            let s: Snapshot =
                serde_json::from_value(v).context("SubscribeRoom の snapshot を読めない")?;
            Ok(SubscribeReply::Snapshot {
                last_seq: s.last_seq,
                messages: s.messages,
            })
        }
        Some("revoked") => Ok(SubscribeReply::Revoked),
        other => anyhow::bail!("SubscribeRoom の応答が想定外（event={other:?}）"),
    }
}

/// 購読チャネルに届く Event。
#[derive(Debug)]
pub enum RoomStreamEvent {
    Message(RoomMessage),
    Revoked,
    /// `message_deleted` や未知の Event。cursor にも触れない。
    Ignored,
}

pub fn parse_stream_event(method: &str, payload: Value) -> Result<RoomStreamEvent> {
    match method {
        "message" => Ok(RoomStreamEvent::Message(
            serde_json::from_value(payload).context("message Event を読めない")?,
        )),
        "revoked" => Ok(RoomStreamEvent::Revoked),
        _ => Ok(RoomStreamEvent::Ignored),
    }
}

/// `(node, room, seq)` から決まる wire id。同じ発言を二重に配送しても store が 1 件に畳む（`save_prepared`）。
pub fn dispatch_wire_id(node_id: &str, room_id: &str, seq: u64) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(format!("hub-room\0{node_id}\0{room_id}\0{seq}").as_bytes());
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    uuid::Builder::from_random_bytes(bytes)
        .into_uuid()
        .to_string()
}

/// Machine Agent への依頼 body。Room の文脈と「reply_to で返せば Room に出る」ことを明示する。
pub fn machine_agent_body(
    msg: &RoomMessage,
    room_name: &str,
    addressing: Addressing,
    own_handle: &str,
) -> Value {
    let who = msg
        .sender_handle
        .as_deref()
        .map(|h| format!("@{h}"))
        .unwrap_or_else(|| msg.sender_id.clone());
    let scope = match addressing {
        Addressing::AllMachines => "在籍する全マシン宛て（各マシンがそれぞれ返事します）",
        Addressing::ThisMachine => "このマシン宛て",
    };
    let hint = format!(
        "Chronista Hub の Room「{room_name}」で {who} から{scope}に届いたメッセージです（{own_handle} の Machine Agent として応答）。\
         この wire に wire_send(reply_to=この message の id) で返信すると、body.message の文字列がそのまま Room に投稿されます\
         （{HUB_BODY_MAX_CHARS} 字まで、kind=\"ack\" は投稿しない）。返信は何通でも可、{} 分を過ぎた返信は投稿しません。処理後は wire_ack してください。",
        REPLY_TTL.as_secs() / 60
    );
    json!({
        "category": "command",
        "kind": "request",
        "source": "hub_room",
        "message": msg.body.clone().unwrap_or_default(),
        "hub_room": {
            "room_id": msg.room_id,
            "room_name": room_name,
            "seq": msg.seq,
            "msg_id": msg.msg_id,
            "sender_id": msg.sender_id,
            "sender_handle": msg.sender_handle,
            "target": msg.target,
            "addressing": addressing.as_str(),
        },
        "reply_hint": hint,
    })
}

/// 返信の thread root から書き戻し先の Room を決める。bridge が起こした依頼で、TTL 内のものだけ。
pub fn room_target_from_root(
    root_from: &str,
    root_body: &Value,
    root_created_at_ms: u64,
    now_ms: u64,
) -> Option<String> {
    if root_from != BRIDGE_ADDR
        || root_body.get("source").and_then(Value::as_str) != Some("hub_room")
    {
        return None;
    }
    if now_ms.saturating_sub(root_created_at_ms) > REPLY_TTL.as_millis() as u64 {
        return None;
    }
    root_body
        .pointer("/hub_room/room_id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .map(str::to_string)
}

// ───────────────────────────── cursor（state file） ─────────────────────────────

/// Room ごとの最終処理済み seq。daemon 再起動・再接続をまたいで過去ログへの多重返信を防ぐ。
#[derive(Debug, Default)]
pub struct RoomCursors {
    path: Option<PathBuf>,
    rooms: BTreeMap<String, u64>,
}

#[derive(Serialize, Deserialize)]
struct CursorFile {
    version: u32,
    rooms: BTreeMap<String, u64>,
}

/// 既定の保存先（`<state_dir>/hub-room-cursors.json`。dev profile は vp-dev 側）。
pub fn default_cursor_path() -> PathBuf {
    vp_paths::vp_state_dir().join("hub-room-cursors.json")
}

impl RoomCursors {
    pub fn in_memory() -> Self {
        Self::default()
    }

    /// 無い・壊れているファイルは空として扱う（初回購読扱いになり、過去ログへは遡らない側に倒れる）。
    pub fn load(path: PathBuf) -> Self {
        let rooms = match std::fs::read(&path) {
            Ok(bytes) => match serde_json::from_slice::<CursorFile>(&bytes) {
                Ok(file) => file.rooms,
                Err(e) => {
                    tracing::warn!(path = %path.display(), "hub room cursor が読めない（空から始める）: {e}");
                    BTreeMap::new()
                }
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => BTreeMap::new(),
            Err(e) => {
                tracing::warn!(path = %path.display(), "hub room cursor を開けない（空から始める）: {e}");
                BTreeMap::new()
            }
        };
        Self {
            path: Some(path),
            rooms,
        }
    }

    pub fn get(&self, room_id: &str) -> Option<u64> {
        self.rooms.get(room_id).copied()
    }

    /// 初回購読の snapshot の `lastSeq` を起点にする。既にあれば触らない（巻き戻さない）。
    pub fn start_from_snapshot(&mut self, room_id: &str, last_seq: u64) {
        self.rooms.entry(room_id.to_string()).or_insert(last_seq);
    }

    pub fn should_handle(&self, room_id: &str, seq: u64) -> bool {
        self.get(room_id).is_none_or(|c| seq > c)
    }

    /// 前進だけ。進んだら true。
    pub fn advance(&mut self, room_id: &str, seq: u64) -> bool {
        if !self.should_handle(room_id, seq) {
            return false;
        }
        self.rooms.insert(room_id.to_string(), seq);
        true
    }

    /// 脱退・revoked した Room を忘れる。再参加は初回扱い（間の過去ログへは返信しない）。
    pub fn forget(&mut self, room_id: &str) -> bool {
        self.rooms.remove(room_id).is_some()
    }

    pub fn retain_rooms(&mut self, keep: &BTreeSet<String>) -> bool {
        let before = self.rooms.len();
        self.rooms.retain(|room, _| keep.contains(room));
        before != self.rooms.len()
    }

    /// 一時ファイルに書いて fsync → rename（途中で落ちても壊れた JSON を残さない）。
    pub fn save(&self) -> std::io::Result<()> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        let bytes = serde_json::to_vec_pretty(&CursorFile {
            version: 1,
            rooms: self.rooms.clone(),
        })
        .map_err(std::io::Error::other)?;
        atomic_write(path, &bytes)
    }
}

fn atomic_write(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)?;
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("hub-room-cursors.json");
    let tmp = parent.join(format!(".{name}.{}.tmp", std::process::id()));
    let written = (|| {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        std::fs::rename(&tmp, path)
    })();
    if written.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    written
}

// ───────────────────────────── actions ─────────────────────────────

/// Hub の rooms channel。実装は Unison（[`UnisonRoomsApi`]）、テストは fake。
#[async_trait::async_trait]
pub trait RoomsApi: Send + Sync {
    async fn list_rooms(&self) -> Result<Vec<RoomSummary>>;
    async fn room_machines(&self, room_id: &str) -> Result<Vec<String>>;
    async fn subscribe(
        &self,
        room_id: &str,
        after_seq: Option<u64>,
    ) -> Result<(SubscribeReply, Box<dyn RoomStream>)>;
    async fn send_message(&self, room_id: &str, body: &str, as_machine: &str) -> Result<()>;
}

/// 1 Room の購読ストリーム。`None` は相手が閉じた。
#[async_trait::async_trait]
pub trait RoomStream: Send {
    async fn next_event(&mut self) -> Result<Option<RoomStreamEvent>>;
    async fn close(&mut self) {}
}

/// 接続をまたいで共有する bridge の依存（cursor は再接続後も同じものを使う）。
pub struct RoomBridgeDeps {
    pub node_id: String,
    pub identity: MachineIdentity,
    pub store: WiremsgStore,
    pub notifier: WireNotifier,
    pub delivery_notify: Arc<Notify>,
    pub cursors: Mutex<RoomCursors>,
}

impl RoomBridgeDeps {
    pub fn new(
        node_id: String,
        handle: &str,
        store: WiremsgStore,
        notifier: WireNotifier,
        delivery_notify: Arc<Notify>,
        cursor_path: PathBuf,
    ) -> Self {
        Self {
            node_id,
            identity: MachineIdentity::new(handle),
            store,
            notifier,
            delivery_notify,
            cursors: Mutex::new(RoomCursors::load(cursor_path)),
        }
    }

    async fn with_cursors<R>(&self, f: impl FnOnce(&mut RoomCursors) -> (R, bool)) -> R {
        let mut cursors = self.cursors.lock().await;
        let (out, changed) = f(&mut cursors);
        if changed && let Err(e) = cursors.save() {
            tracing::warn!("hub room cursor の保存に失敗: {e}");
        }
        out
    }
}

/// 在籍 Room の購読と、Machine Agent の返信の書き戻しを、`cancel` まで回す。接続ごとに 1 つ。
pub async fn run_room_bridge(
    api: Arc<dyn RoomsApi>,
    deps: Arc<RoomBridgeDeps>,
    cancel: CancellationToken,
    sync_interval: Duration,
) {
    let pump = tokio::spawn(run_reply_pump(
        api.clone(),
        deps.clone(),
        cancel.child_token(),
    ));
    let mut running: HashMap<String, (CancellationToken, tokio::task::JoinHandle<()>)> =
        HashMap::new();
    loop {
        running.retain(|_, (_, handle)| !handle.is_finished());
        match tokio::select! {
            _ = cancel.cancelled() => break,
            r = enrolled_rooms(api.as_ref(), &deps.node_id) => r,
        } {
            Ok(desired) => {
                let keep: BTreeSet<String> = desired.keys().cloned().collect();
                running.retain(|room, (token, _)| {
                    let stay = keep.contains(room);
                    if !stay {
                        tracing::info!(room_id = %room, "hub room から脱退 — 購読を止める");
                        token.cancel();
                    }
                    stay
                });
                deps.with_cursors(|c| ((), c.retain_rooms(&keep))).await;
                for (room_id, name) in desired {
                    if running.contains_key(&room_id) {
                        continue;
                    }
                    let token = cancel.child_token();
                    let handle = tokio::spawn(run_room(
                        api.clone(),
                        deps.clone(),
                        room_id.clone(),
                        name,
                        token.clone(),
                    ));
                    running.insert(room_id, (token, handle));
                }
            }
            Err(e) => {
                tracing::warn!("hub room の在籍同期に失敗（購読は維持、次周期で再試行）: {e:#}")
            }
        }
        tokio::select! {
            _ = cancel.cancelled() => break,
            _ = tokio::time::sleep(sync_interval) => {}
        }
    }
    for (token, _) in running.values() {
        token.cancel();
    }
    let _ = pump.await;
}

/// 自機（node_id）が在籍する Room。Human としてだけ入っている Room には反応しない。
async fn enrolled_rooms(api: &dyn RoomsApi, node_id: &str) -> Result<BTreeMap<String, String>> {
    let mut out = BTreeMap::new();
    for room in api.list_rooms().await? {
        match api.room_machines(&room.room_id).await {
            Ok(machines) if machines.iter().any(|m| m == node_id) => {
                out.insert(room.room_id, room.name);
            }
            Ok(_) => {}
            Err(e) => {
                // 1 Room の失敗で同期全体を落とすと、脱退扱いで購読を止めてしまう。同期ごと失敗にする。
                return Err(e.context(format!("GetRoom({}) 失敗", room.room_id)));
            }
        }
    }
    Ok(out)
}

async fn run_room(
    api: Arc<dyn RoomsApi>,
    deps: Arc<RoomBridgeDeps>,
    room_id: String,
    room_name: String,
    cancel: CancellationToken,
) {
    let after = deps.cursors.lock().await.get(&room_id);
    let subscribed = tokio::select! {
        _ = cancel.cancelled() => return,
        r = api.subscribe(&room_id, after) => r,
    };
    let (reply, mut stream) = match subscribed {
        Ok(v) => v,
        Err(e) => {
            tracing::warn!(room_id = %room_id, "hub room の購読に失敗（次の同期で再試行）: {e:#}");
            return;
        }
    };
    match reply {
        SubscribeReply::Revoked => {
            on_revoked(&deps, &room_id).await;
            stream.close().await;
            return;
        }
        SubscribeReply::Snapshot { last_seq, messages } => {
            tracing::info!(room_id = %room_id, after = ?after, last_seq, "hub room を購読");
            if after.is_none() {
                // 初回は起動前の過去ログに返信しない。
                deps.with_cursors(|c| {
                    c.start_from_snapshot(&room_id, last_seq);
                    ((), true)
                })
                .await;
            } else {
                for msg in &messages {
                    handle_room_message(&deps, &room_name, msg).await;
                }
            }
        }
    }
    follow_room(&deps, &room_id, &room_name, stream.as_mut(), &cancel).await;
    // どの出口でも購読 channel を閉じる（revoked / 切断 / cancel）。
    stream.close().await;
}

/// 購読の Event を cancel・revoked・切断まで処理する。
async fn follow_room(
    deps: &RoomBridgeDeps,
    room_id: &str,
    room_name: &str,
    stream: &mut dyn RoomStream,
    cancel: &CancellationToken,
) {
    loop {
        let event = tokio::select! {
            _ = cancel.cancelled() => return,
            e = stream.next_event() => e,
        };
        match event {
            Ok(Some(RoomStreamEvent::Message(msg))) => {
                handle_room_message(deps, room_name, &msg).await
            }
            Ok(Some(RoomStreamEvent::Ignored)) => {}
            Ok(Some(RoomStreamEvent::Revoked)) => {
                on_revoked(deps, room_id).await;
                return;
            }
            Ok(None) => {
                tracing::info!(room_id = %room_id, "hub room の購読が閉じた（次の同期で張り直す）");
                return;
            }
            Err(e) => {
                tracing::warn!(room_id = %room_id, "hub room の購読でエラー（次の同期で張り直す）: {e:#}");
                return;
            }
        }
    }
}

async fn on_revoked(deps: &RoomBridgeDeps, room_id: &str) {
    tracing::info!(room_id = %room_id, "hub room の購読が revoked — cursor を捨てて閉じる");
    deps.with_cursors(|c| ((), c.forget(room_id))).await;
}

/// 1 件を処理する。未処理の seq だけ、宛先が自機なら Machine Agent へ配送し、cursor を進める。
pub(crate) async fn handle_room_message(deps: &RoomBridgeDeps, room_name: &str, msg: &RoomMessage) {
    if !deps
        .cursors
        .lock()
        .await
        .should_handle(&msg.room_id, msg.seq)
    {
        return;
    }
    if let Some(addr) = addressing(msg, &deps.identity) {
        let payload = json!({
            "id": dispatch_wire_id(&deps.node_id, &msg.room_id, msg.seq),
            "from": BRIDGE_ADDR,
            "to": [MACHINE_AGENT_ADDR],
            "body": machine_agent_body(msg, room_name, addr, deps.identity.handle()),
        });
        match crate::daemon::wire_ops::dispatch_wire(
            &deps.store,
            &deps.notifier,
            &deps.delivery_notify,
            "send",
            payload,
        )
        .await
        {
            Ok(v) => tracing::info!(
                room_id = %msg.room_id, seq = msg.seq, addressing = addr.as_str(),
                wire_id = %v["id"], duplicate = %v["duplicate"],
                "hub room → Machine Agent に配送"
            ),
            Err(e) => tracing::warn!(
                room_id = %msg.room_id, seq = msg.seq,
                "hub room → Machine Agent の配送に失敗: {e}"
            ),
        }
    }
    deps.with_cursors(|c| ((), c.advance(&msg.room_id, msg.seq)))
        .await;
}

async fn run_reply_pump(
    api: Arc<dyn RoomsApi>,
    deps: Arc<RoomBridgeDeps>,
    cancel: CancellationToken,
) {
    loop {
        // 取りこぼし防止: notified() を store の poll より先に用意する（WireNotifier の約束）。
        let (notify, _guard) = deps.notifier.enter_wait(BRIDGE_ADDR).await;
        let notified = notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if let Err(e) = pump_replies_once(api.as_ref(), &deps).await {
            tracing::warn!("Machine Agent の返信の取り出しに失敗: {e:#}");
        }
        tokio::select! {
            _ = cancel.cancelled() => return,
            _ = &mut notified => {}
            _ = tokio::time::sleep(REPLY_POLL_INTERVAL) => {}
        }
    }
}

/// bridge 宛ての未読を読み、Hub の依頼 thread への返信なら Room に書き戻す。読んだものは全部 ack する。
pub(crate) async fn pump_replies_once(api: &dyn RoomsApi, deps: &RoomBridgeDeps) -> Result<usize> {
    let messages = deps.store.recv(BRIDGE_ADDR).await?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    for msg in &messages {
        let target = match deps.store.walk_to_root(&msg.id).await {
            Ok(root_id) if root_id != msg.id => match deps.store.get_message(&root_id).await {
                Ok(Some(root)) => {
                    room_target_from_root(&root.from, &root.body, root.created_at, now)
                }
                _ => None,
            },
            _ => None,
        };
        match (target, reply_text(&msg.body)) {
            (Some(room_id), Some(text)) => {
                match api.send_message(&room_id, &text, &deps.node_id).await {
                    Ok(()) => {
                        tracing::info!(room_id = %room_id, wire_id = %msg.id, "Machine Agent の返信を hub room に投稿")
                    }
                    Err(e) => {
                        tracing::warn!(room_id = %room_id, wire_id = %msg.id, "hub room への返信投稿に失敗: {e:#}")
                    }
                }
            }
            (Some(room_id), None) => {
                tracing::debug!(room_id = %room_id, wire_id = %msg.id, "投稿する本文の無い返信（ack 等）— skip")
            }
            (None, _) => {
                tracing::debug!(wire_id = %msg.id, "hub room の依頼 thread ではない（または期限切れ）— skip")
            }
        }
        if let Err(e) = deps.store.ack(&msg.id, BRIDGE_ADDR).await {
            tracing::warn!(wire_id = %msg.id, "bridge の ack に失敗: {e}");
        }
    }
    Ok(messages.len())
}

// ───────────────────────────── Unison 実装 ─────────────────────────────

/// Register 済みの同じ接続で rooms channel を開く（Machine の verified は接続単位）。
pub struct UnisonRoomsApi {
    client: Arc<super::hub_client::HubClient>,
    rpc: unison::network::channel::UnisonChannel,
}

impl UnisonRoomsApi {
    pub async fn open(client: Arc<super::hub_client::HubClient>) -> Result<Self> {
        let rpc = client.open_channel("rooms").await?;
        Ok(Self { client, rpc })
    }

    async fn call(&self, method: &str, payload: &Value) -> Result<Value> {
        self.rpc
            .request::<Value, Value>(method, payload)
            .await
            .map_err(|e| anyhow::anyhow!("rooms.{method} 失敗: {e}"))
    }
}

#[async_trait::async_trait]
impl RoomsApi for UnisonRoomsApi {
    async fn list_rooms(&self) -> Result<Vec<RoomSummary>> {
        parse_room_list(&self.call("ListRooms", &json!({})).await?)
    }

    async fn room_machines(&self, room_id: &str) -> Result<Vec<String>> {
        parse_room_machines(&self.call("GetRoom", &get_room_request(room_id)).await?)
    }

    async fn subscribe(
        &self,
        room_id: &str,
        after_seq: Option<u64>,
    ) -> Result<(SubscribeReply, Box<dyn RoomStream>)> {
        // SubscribeRoom は channel 1 本に購読 1 つ（server の serve_rooms）。Room ごとに専用 channel。
        let channel = self.client.open_channel("rooms").await?;
        let reply = match channel
            .request::<Value, Value>("SubscribeRoom", &subscribe_request(room_id, after_seq))
            .await
        {
            Ok(v) => parse_subscribe_reply(v),
            Err(e) => Err(anyhow::anyhow!("rooms.SubscribeRoom 失敗: {e}")),
        };
        match reply {
            Ok(reply) => Ok((reply, Box::new(UnisonRoomStream(channel)))),
            Err(e) => {
                let _ = channel.close().await;
                Err(e)
            }
        }
    }

    async fn send_message(&self, room_id: &str, body: &str, as_machine: &str) -> Result<()> {
        let v = self
            .call(
                "SendMessage",
                &send_message_request(room_id, body, as_machine),
            )
            .await?;
        ensure_ok(&v, "SendMessage")
    }
}

struct UnisonRoomStream(unison::network::channel::UnisonChannel);

#[async_trait::async_trait]
impl RoomStream for UnisonRoomStream {
    async fn next_event(&mut self) -> Result<Option<RoomStreamEvent>> {
        loop {
            let msg = match self.0.recv().await {
                Ok(m) => m,
                Err(e) if e.is_normal_close() => return Ok(None),
                Err(e) => return Err(anyhow::anyhow!("rooms 購読の受信に失敗: {e}")),
            };
            if msg.msg_type != unison::network::MessageType::Event {
                continue;
            }
            let payload = msg
                .payload_as_value()
                .map_err(|e| anyhow::anyhow!("rooms Event の payload を読めない: {e}"))?;
            return parse_stream_event(&msg.method, payload).map(Some);
        }
    }

    async fn close(&mut self) {
        let _ = self.0.close().await;
    }
}

#[cfg(test)]
#[path = "hub_rooms_tests.rs"]
mod tests;
