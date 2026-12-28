//! `prev` は record link でなく plain string（record-link traversal は migration の部分適用で壊れやすい）。

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::Result;
use serde::{Deserialize, Serialize};
use surrealdb::Surreal;
use surrealdb::engine::any::Any;
use tokio::sync::{Mutex, Notify};

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn new_message_id() -> String {
    uuid::Uuid::now_v7().to_string()
}

fn missing_parent_body(mut body: serde_json::Value, prev: &str) -> serde_json::Value {
    // 呼び手の同名フィールドを上書きしない。object 化は wire API の入口で済んでいる。
    if let Some(obj) = body.as_object_mut() {
        let mut key = "reply_to_missing_prev".to_string();
        while obj.contains_key(&key) {
            key.push('_');
        }
        obj.insert(key, prev.into());
    }
    body
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct WireMessage {
    pub id: String,
    #[serde(default)]
    pub prev: Option<String>,
    pub from: String,
    pub to: Vec<String>,
    pub body: serde_json::Value,
    pub created_at: u64,
    #[serde(default)]
    pub local_seq: u64,
    /// body の利用者フィールドと区別する、ローカル保存時の救済証跡。
    #[serde(skip)]
    pub(crate) rescued_from: Option<String>,
    /// 宛先の記録とローカル配送先を分離する。旧 row の NONE は従来どおり全宛先。
    #[serde(skip)]
    pub(crate) delivery_to: Option<Vec<String>>,
    /// 短い明示 node handle を repo / lane と取り違えないための住所文脈。
    #[serde(skip)]
    pub(crate) federation_hosts: Vec<String>,
}

impl WireMessage {
    /// 予約名（現行 + 旧世代）の lead alias を正規形へ畳む。予約名は `validate_sub_name` が sub 名として禁止しているので実 sub と衝突しない。
    /// store 境界で畳むのは、入口だけだと `expand_reply_recipients` が既存 row の alias 入り to を新 row に継いで増殖させるため。
    pub(crate) fn normalize_wire_addr(addr: &str) -> String {
        fn is_lead_alias(lane: &str) -> bool {
            lane == vp_paths::ROOT_LANE_NAME || vp_paths::LEGACY_ROOT_LANE_NAMES.contains(&lane)
        }
        fn is_lane_segment(seg: &str) -> bool {
            matches!(seg, "lane" | "sub" | "wing")
        }
        fn normalize_once(trimmed: &str) -> String {
            // `@` の無いものと形式外文字列は write 境界では触らない（照会境界の `canonicalize_query_agent` が統合する）。
            if !trimmed.contains('@') || trimmed.chars().any(char::is_whitespace) {
                return trimmed.to_string();
            }
            if let Some(rest) = trimmed.strip_prefix("agent@") {
                let parts: Vec<&str> = rest.split('/').collect();
                return match parts.as_slice() {
                    [repo] if !repo.is_empty() => format!("agent@{repo}"),
                    [repo, lane] if !repo.is_empty() && !lane.is_empty() => {
                        if is_lead_alias(lane) {
                            format!("agent@{repo}")
                        } else {
                            format!("agent@{repo}/{lane}")
                        }
                    }
                    [repo, seg, lane]
                        if !repo.is_empty() && is_lane_segment(seg) && !lane.is_empty() =>
                    {
                        if is_lead_alias(lane) {
                            format!("agent@{repo}")
                        } else {
                            format!("agent@{repo}/{lane}")
                        }
                    }
                    _ => {
                        if let Some((base, lane)) = trimmed.rsplit_once('/')
                            && is_lead_alias(lane)
                        {
                            let candidate = base
                                .rsplit_once('/')
                                .filter(|(b, seg)| b.contains('@') && is_lane_segment(seg))
                                .map(|(b, _)| b)
                                .unwrap_or(base);
                            if normalize_once(candidate) == candidate {
                                return candidate.to_string();
                            }
                        }
                        trimmed.to_string()
                    }
                };
            }
            if let Some((base, lane)) = trimmed.rsplit_once('/')
                && base.contains('@')
                && is_lead_alias(lane)
            {
                let candidate = base
                    .rsplit_once('/')
                    .filter(|(b, seg)| b.contains('@') && is_lane_segment(seg))
                    .map(|(b, _)| b)
                    .unwrap_or(base);
                if normalize_once(candidate) == candidate {
                    return candidate.to_string();
                }
            }
            trimmed.to_string()
        }
        let trimmed = addr.trim();
        if crate::lane::session_registry::SessionId::is_valid_str(trimmed) {
            return trimmed.to_string();
        }
        if let Some(crate::lane::session_registry::SessionHandle::AgentCode { agent, code }) =
            crate::lane::session_registry::SessionHandle::parse(trimmed)
        {
            return format!("{agent}@{code}");
        }
        if let Some((actor, location)) = trimmed.split_once('@')
            && let Some((host, local)) = location.split_once('/')
            && host.contains('.')
        {
            let local = Self::normalize_wire_addr(&format!("{actor}@{local}"));
            if let Some((_, local)) = local.split_once('@') {
                return format!("{actor}@{host}/{local}");
            }
        }
        // World の別名は代表だけ。daemon/worker、machine/worker 等の sub や他 actor は触らない。
        if !trimmed.chars().any(char::is_whitespace) {
            let rest = trimmed.strip_prefix("agent@").unwrap_or(trimmed);
            if !rest.contains('@') {
                let parts: Vec<&str> = rest.split('/').collect();
                let (host, local) = if parts.len() > 1 && parts[0].contains('.') {
                    (Some(parts[0]), &parts[1..])
                } else {
                    (None, parts.as_slice())
                };
                if let Some((repo, suffix)) = local.split_first()
                    && crate::resolve::WORLD_REPO_ALIASES.contains(repo)
                {
                    let root = match suffix {
                        [] => true,
                        [lane] => is_lead_alias(lane),
                        [seg, lane] => is_lane_segment(seg) && is_lead_alias(lane),
                        _ => false,
                    };
                    if root {
                        return match host {
                            Some(host) => format!("agent@{host}/world"),
                            None => "agent@world".into(),
                        };
                    }
                }
            }
        }
        normalize_once(trimmed)
    }

    pub(crate) fn canonicalize_query_agent(addr: &str) -> String {
        fn is_lead_alias(lane: &str) -> bool {
            lane == vp_paths::ROOT_LANE_NAME || vp_paths::LEGACY_ROOT_LANE_NAMES.contains(&lane)
        }
        fn is_lane_segment(seg: &str) -> bool {
            matches!(seg, "lane" | "sub" | "wing")
        }
        let norm = Self::normalize_wire_addr(addr);
        if norm.is_empty()
            || norm == "agent"
            || norm == "vp-cli"
            || crate::lane::session_registry::SessionId::is_valid_str(&norm)
            || crate::lane::session_registry::SessionHandle::parse(&norm).is_some()
            || norm.contains('@')
            || norm.contains(':')
            || norm.chars().any(char::is_whitespace)
            || norm.starts_with('/')
            || norm.ends_with('/')
            || norm.contains("//")
        {
            return norm;
        }
        let parts: Vec<&str> = norm.split('/').collect();
        match parts.as_slice() {
            [repo] if !repo.is_empty() => format!("agent@{repo}"),
            [repo, lane] if !repo.is_empty() && !lane.is_empty() => {
                if is_lead_alias(lane) {
                    format!("agent@{repo}")
                } else {
                    format!("agent@{repo}/{lane}")
                }
            }
            [repo, seg, lane] if !repo.is_empty() && is_lane_segment(seg) && !lane.is_empty() => {
                if is_lead_alias(lane) {
                    format!("agent@{repo}")
                } else {
                    format!("agent@{repo}/{lane}")
                }
            }
            _ => norm,
        }
    }

    pub(crate) fn wire_addr_aliases(addr: &str) -> (String, Vec<String>) {
        let canonical = Self::canonicalize_query_agent(addr);
        let mut set = std::collections::BTreeSet::new();
        set.insert(canonical.clone());
        let world_host = canonical.strip_prefix("agent@").and_then(|rest| {
            if rest == "world" {
                Some("")
            } else {
                rest.strip_suffix("/world")
                    .filter(|h| h.contains('.') && !h.contains('/'))
            }
        });
        if let Some(host) = world_host {
            for repo in std::iter::once(crate::resolve::WORLD_REPO_NAME)
                .chain(crate::resolve::WORLD_REPO_ALIASES.iter().copied())
            {
                let location = if host.is_empty() {
                    repo.to_string()
                } else {
                    format!("{host}/{repo}")
                };
                let mut bases = vec![format!("agent@{location}")];
                if host.is_empty() {
                    bases.push(location);
                }
                for base in bases {
                    set.insert(base.clone());
                    for root in std::iter::once(vp_paths::ROOT_LANE_NAME)
                        .chain(vp_paths::LEGACY_ROOT_LANE_NAMES.iter().copied())
                    {
                        set.insert(format!("{base}/{root}"));
                        for seg in ["lane", "sub", "wing"] {
                            set.insert(format!("{base}/{seg}/{root}"));
                        }
                    }
                }
            }
            // 旧形式の候補も、canonicalize と同値になるものだけ query に含める。
            set.retain(|a| Self::canonicalize_query_agent(a) == canonical);
            return (canonical, set.into_iter().collect());
        }
        let mut push_cand = |cand: String| {
            if Self::canonicalize_query_agent(&cand) == canonical {
                set.insert(cand);
            }
        };
        if let Some(rest) = canonical.strip_prefix("agent@") {
            let parts: Vec<&str> = rest.split('/').collect();
            match parts.as_slice() {
                [repo] if !repo.is_empty() => {
                    push_cand((*repo).to_string());
                    for root_name in std::iter::once(vp_paths::ROOT_LANE_NAME)
                        .chain(vp_paths::LEGACY_ROOT_LANE_NAMES.iter().copied())
                    {
                        push_cand(format!("{repo}/{root_name}"));
                        push_cand(format!("agent@{repo}/{root_name}"));
                        for seg in ["lane", "sub", "wing"] {
                            push_cand(format!("{repo}/{seg}/{root_name}"));
                            push_cand(format!("agent@{repo}/{seg}/{root_name}"));
                        }
                    }
                }
                [repo, sub] if !repo.is_empty() && !sub.is_empty() => {
                    push_cand(format!("{repo}/{sub}"));
                    for seg in ["lane", "sub", "wing"] {
                        push_cand(format!("{repo}/{seg}/{sub}"));
                        push_cand(format!("agent@{repo}/{seg}/{sub}"));
                    }
                }
                _ => {}
            }
        }
        (canonical, set.into_iter().collect())
    }

    pub(crate) fn normalize_with_hosts(addr: &str, hosts: &[String]) -> String {
        if let Some((actor, location)) = addr.trim().split_once('@')
            && let Some((host, local)) = location.split_once('/')
            && (host.contains('.') || hosts.iter().any(|known| known == host))
        {
            let local = Self::normalize_wire_addr(&format!("{actor}@{local}"));
            if let Some((_, local)) = local.split_once('@') {
                return format!("{actor}@{host}/{local}");
            }
        }
        Self::normalize_wire_addr(addr)
    }

    pub(crate) fn canonical_with_hosts(addr: &str, hosts: &[String]) -> String {
        let normalized = Self::normalize_with_hosts(addr, hosts);
        if normalized.contains('@') {
            normalized
        } else {
            Self::canonicalize_query_agent(&normalized)
        }
    }

    pub fn new_root(from: impl Into<String>, to: Vec<String>, body: serde_json::Value) -> Self {
        Self::new_with_hosts(&from.into(), to, body, None, Vec::new())
    }

    pub fn new_reply(
        from: impl Into<String>,
        to: Vec<String>,
        body: serde_json::Value,
        prev_id: impl Into<String>,
    ) -> Self {
        Self::new_with_hosts(&from.into(), to, body, Some(prev_id.into()), Vec::new())
    }

    fn new_with_hosts(
        from: &str,
        to: Vec<String>,
        body: serde_json::Value,
        prev: Option<String>,
        federation_hosts: Vec<String>,
    ) -> Self {
        let from = Self::normalize_with_hosts(from, &federation_hosts);
        let from_canon = Self::canonical_with_hosts(&from, &federation_hosts);
        let mut seen = std::collections::HashSet::new();
        let to = to
            .iter()
            .map(|a| Self::normalize_with_hosts(a, &federation_hosts))
            .filter(|a| {
                let canonical = Self::canonical_with_hosts(a, &federation_hosts);
                canonical != from_canon && seen.insert(canonical)
            })
            .collect();
        Self {
            id: new_message_id(),
            prev,
            from,
            to,
            body,
            created_at: now_ms(),
            local_seq: 0,
            rescued_from: None,
            delivery_to: None,
            federation_hosts,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ParticipantStatus {
    Active,
    Muted,
    Left,
}

#[derive(Clone)]
pub struct WiremsgStore {
    db: Arc<Surreal<Any>>,
    seq: Arc<AtomicU64>,
    federation_insert: Arc<Mutex<()>>,
}

impl WiremsgStore {
    pub async fn new(db: Arc<Surreal<Any>>) -> Result<Self> {
        let max = Self::query_max_local_seq(&db).await?;
        Ok(Self {
            db,
            seq: Arc::new(AtomicU64::new(max)),
            federation_insert: Arc::new(Mutex::new(())),
        })
    }

    async fn query_max_local_seq(db: &Surreal<Any>) -> Result<u64> {
        let mut res = db
            .query("SELECT VALUE math::max(local_seq) FROM wire_messages GROUP ALL;")
            .await
            .map_err(|e| anyhow::anyhow!("wiremsg query_max_local_seq failed: {e}"))?;
        // `math::max ... GROUP ALL` は空 table で NONE（JSON null）を返しうるので 0 起点に倒す。
        let rows: Vec<serde_json::Value> = res
            .take(0)
            .map_err(|e| anyhow::anyhow!("wiremsg query_max_local_seq take failed: {e}"))?;
        Ok(rows.first().and_then(|v| v.as_u64()).unwrap_or(0))
    }

    pub fn db(&self) -> &Surreal<Any> {
        &self.db
    }

    pub async fn send_root(
        &self,
        from: &str,
        to: &[String],
        body: serde_json::Value,
    ) -> Result<WireMessage> {
        let mut msg = WireMessage::new_root(from, to.to_vec(), body);
        self.insert_message(&mut msg).await?;
        Ok(msg)
    }

    pub async fn send_reply(
        &self,
        from: &str,
        to: &[String],
        body: serde_json::Value,
        prev_id: &str,
    ) -> Result<WireMessage> {
        let prev_msg = self.get_message(prev_id).await?.ok_or_else(|| {
            anyhow::anyhow!("wiremsg send_reply: prev message '{prev_id}' not found")
        })?;

        let expanded_to = self
            .expand_reply_recipients(&prev_msg, from, to, &prev_msg.federation_hosts)
            .await?;

        let mut msg = WireMessage::new_with_hosts(
            from,
            expanded_to,
            body,
            Some(prev_id.into()),
            prev_msg.federation_hosts.clone(),
        );
        self.insert_message(&mut msg).await?;
        Ok(msg)
    }

    /// 配送先を確定してから routing する。受信 envelope は送信側で確定済みなので展開しない。
    pub(crate) async fn prepare_send(
        &self,
        from: &str,
        to: &[String],
        body: serde_json::Value,
        prev_id: Option<&str>,
        expand: bool,
        mut hosts: Vec<String>,
    ) -> Result<WireMessage> {
        if let Some(prev_id) = prev_id {
            if let Some(prev) = self.get_message(prev_id).await? {
                hosts.extend(prev.federation_hosts.iter().cloned());
                hosts.sort();
                hosts.dedup();
                let to = if expand {
                    self.expand_reply_recipients(&prev, from, to, &hosts)
                        .await?
                } else {
                    to.to_vec()
                };
                return Ok(WireMessage::new_with_hosts(
                    from,
                    to,
                    body,
                    Some(prev_id.into()),
                    hosts,
                ));
            }
            let mut rescued = WireMessage::new_with_hosts(
                from,
                to.to_vec(),
                missing_parent_body(body, prev_id),
                None,
                hosts,
            );
            rescued.rescued_from = Some(prev_id.to_string());
            return Ok(rescued);
        }
        Ok(WireMessage::new_with_hosts(
            from,
            to.to_vec(),
            body,
            None,
            hosts,
        ))
    }

    /// 指定 ID は一度だけ保存する。同じ内容の再着信は既存 row を返し、異なる内容は衝突として拒否。
    pub(crate) async fn save_prepared(&self, mut msg: WireMessage) -> Result<(WireMessage, bool)> {
        let _guard = self.federation_insert.lock().await;
        if let Some(existing) = self.get_message(&msg.id).await? {
            let same_content = existing.prev == msg.prev
                && existing.body == msg.body
                && existing.rescued_from == msg.rescued_from;
            // 初回の救済後に親が到着しても、再着信で root を reply に書き換えない。
            let is_rescue_of = |rescued: &WireMessage, original: &WireMessage| {
                rescued.prev.is_none()
                    && rescued.rescued_from.is_some()
                    && rescued.rescued_from == original.prev
                    && original.prev.as_deref().is_some_and(|prev| {
                        rescued.body == missing_parent_body(original.body.clone(), prev)
                    })
            };
            let rescued = is_rescue_of(&existing, &msg) || is_rescue_of(&msg, &existing);
            if existing.from == msg.from && existing.to == msg.to && (same_content || rescued) {
                return Ok((existing, false));
            }
            anyhow::bail!("wire message ID collision: {}", msg.id);
        }
        self.insert_message(&mut msg).await?;
        Ok((msg, true))
    }

    async fn expand_reply_recipients(
        &self,
        prev_msg: &WireMessage,
        from: &str,
        extra: &[String],
        hosts: &[String],
    ) -> Result<Vec<String>> {
        use std::collections::BTreeSet;

        // canonical query 空間で set 演算する — alias を素通しで継ぐと新 row に alias が増殖し、
        // remove(from) / remove(left) が alias と不一致になって送信者や離脱済 sublane が `reply.to` に残る。
        let mut set: BTreeSet<String> = BTreeSet::new();
        set.insert(WireMessage::canonical_with_hosts(&prev_msg.from, hosts));
        for t in &prev_msg.to {
            set.insert(WireMessage::canonical_with_hosts(t, hosts));
        }
        for e in extra {
            set.insert(WireMessage::canonical_with_hosts(e, hosts));
        }
        let root_id = self.walk_to_root(&prev_msg.id).await?;
        let left = self.left_agents(&root_id).await?;
        for l in &left {
            set.remove(&WireMessage::canonical_with_hosts(l, hosts));
        }
        set.remove(&WireMessage::canonical_with_hosts(from, hosts));
        Ok(set.into_iter().collect())
    }

    pub async fn fetch_unread(&self, agent: &str) -> Result<Vec<WireMessage>> {
        let (canonical, aliases) = WireMessage::wire_addr_aliases(agent);

        let cursor = self.get_cursor(&canonical).await?;
        self.messages_to_after(&aliases, cursor).await
    }

    /// cursor は `created_at` でなく厳密単調な `local_seq` で比べる（同一 ms 衝突や clock skew で取りこぼさない）。
    pub async fn recv(&self, agent: &str) -> Result<Vec<WireMessage>> {
        let (canonical, _) = WireMessage::wire_addr_aliases(agent);
        let unread = self.fetch_unread(&canonical).await?;
        if unread.is_empty() {
            return Ok(unread);
        }
        let max = unread.iter().map(|m| m.local_seq).max().unwrap_or(0);
        self.advance_cursor(&canonical, max).await?;
        Ok(unread)
    }

    pub async fn advance_cursor(&self, agent: &str, cursor: u64) -> Result<()> {
        let agent = &WireMessage::canonicalize_query_agent(agent);

        let now = now_ms();
        // SELECT→CREATE を UPSERT 1 文に畳んで並行 recv の二重 CREATE（unique 制約エラー）を防ぐ。
        // SET は既存値が NONE か cursor 未満のときだけ上げる（後退禁止）。
        self.db
            .query(
                "UPSERT agent_cursor
                     SET agent = $agent,
                         last_read = IF last_read = NONE OR last_read < $cursor
                                     THEN $cursor ELSE last_read END,
                         updated_at = $now
                     WHERE agent = $agent;",
            )
            .bind(("agent", agent.to_string()))
            .bind(("cursor", cursor))
            .bind(("now", now))
            .await
            .map_err(|e| anyhow::anyhow!("wiremsg advance_cursor upsert failed: {e}"))?
            .check()
            .map_err(|e| anyhow::anyhow!("wiremsg advance_cursor upsert check failed: {e}"))?;
        Ok(())
    }

    pub async fn latest_msg_for_agent(&self, agent: &str) -> Result<Option<WireMessage>> {
        let (_, aliases) = WireMessage::wire_addr_aliases(agent);

        let mut res = self
            .db
            .query(
                "SELECT * FROM wire_messages
                     WHERE from_addr INSIDE $aliases OR (to_addrs CONTAINSANY $aliases AND (delivery_to = NONE OR delivery_to CONTAINSANY $aliases))
                     ORDER BY local_seq DESC LIMIT 1;",
            )
            .bind(("aliases", aliases))
            .await
            .map_err(|e| anyhow::anyhow!("wiremsg latest_msg_for_agent failed: {e}"))?;
        let rows: Vec<serde_json::Value> = res
            .take(0)
            .map_err(|e| anyhow::anyhow!("wiremsg latest_msg_for_agent take failed: {e}"))?;
        match rows.first() {
            Some(row) => Ok(Some(Self::row_to_message(row)?)),
            None => Ok(None),
        }
    }

    pub async fn unread_count_by_thread(&self, agent: &str) -> Result<HashMap<String, u64>> {
        let (canonical, _) = WireMessage::wire_addr_aliases(agent);

        let unread = self.fetch_unread(&canonical).await?;
        let mut counts: HashMap<String, u64> = HashMap::new();
        for m in &unread {
            let root = self.walk_to_root(&m.id).await?;
            *counts.entry(root).or_insert(0) += 1;
        }
        Ok(counts)
    }

    pub async fn ack(&self, message_id: &str, agent: &str) -> Result<bool> {
        let (canonical, aliases) = WireMessage::wire_addr_aliases(agent);

        if self.get_message(message_id).await?.is_none() {
            anyhow::bail!("wiremsg ack: message not found: {message_id}");
        }

        let mut res = self
            .db
            .query("SELECT agent FROM wire_acks WHERE message_id = $id AND agent INSIDE $aliases LIMIT 1;")
            .bind(("id", message_id.to_string()))
            .bind(("aliases", aliases))
            .await
            .map_err(|e| anyhow::anyhow!("wiremsg ack select failed: {e}"))?;
        let existing: Vec<serde_json::Value> = res
            .take(0)
            .map_err(|e| anyhow::anyhow!("wiremsg ack select take failed: {e}"))?;
        if !existing.is_empty() {
            return Ok(false);
        }

        self.db
            .query(
                "CREATE wire_acks CONTENT {
                     message_id: $id, agent: $agent, acked_at: $now
                 };",
            )
            .bind(("id", message_id.to_string()))
            .bind(("agent", canonical))
            .bind(("now", now_ms()))
            .await
            .map_err(|e| anyhow::anyhow!("wiremsg ack create failed: {e}"))?
            .check()
            .map_err(|e| anyhow::anyhow!("wiremsg ack create check failed: {e}"))?;
        Ok(true)
    }

    /// nudger は `to` の全員が ack するまで再掲示するので、削除済 lane 宛の未 ack が残ると同報 command が他の受信者にも鳴り続ける。
    /// `to` は `expand_reply_recipients` が宛先継承に読むので書き換えず、`thread_participant` の例外表で離脱を表す。
    pub async fn leave_all_threads(&self, agent: &str) -> Result<usize> {
        let (canonical, aliases) = WireMessage::wire_addr_aliases(agent);

        let mut res = self
            .db
            .query("SELECT id FROM wire_messages WHERE (to_addrs CONTAINSANY $aliases AND (delivery_to = NONE OR delivery_to CONTAINSANY $aliases));")
            .bind(("aliases", aliases.clone()))
            .await
            .map_err(|e| anyhow::anyhow!("wiremsg leave_all_threads select failed: {e}"))?;
        let rows: Vec<serde_json::Value> = res
            .take(0)
            .map_err(|e| anyhow::anyhow!("wiremsg leave_all_threads take failed: {e}"))?;

        let mut roots: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
        for row in &rows {
            let id = Self::extract_record_local_id(&row["id"], "wire_messages");
            if id.is_empty() {
                continue;
            }
            if let Ok(root) = self.walk_to_root(&id).await {
                roots.insert(root);
            }
        }

        let mut left = 0usize;
        for root in &roots {
            // 既に例外行がある thread は触らない。mute は user の意思表示なので left に格上げしない。
            let existing = self.participant_status(root, &aliases).await?;
            if existing.is_some() {
                continue;
            }
            self.db
                .query(
                    "CREATE thread_participant CONTENT {
                         thread: $thread, agent: $agent, status: 'left', updated_at: $now
                     };",
                )
                .bind(("thread", root.clone()))
                .bind(("agent", canonical.clone()))
                .bind(("now", now_ms()))
                .await
                .map_err(|e| anyhow::anyhow!("wiremsg leave create failed: {e}"))?
                .check()
                .map_err(|e| anyhow::anyhow!("wiremsg leave create check failed: {e}"))?;
            left += 1;
        }
        Ok(left)
    }

    async fn participant_status(
        &self,
        thread: &str,
        aliases: &[String],
    ) -> Result<Option<ParticipantStatus>> {
        let mut res = self
            .db
            .query(
                "SELECT status FROM thread_participant
                     WHERE thread = $thread AND agent INSIDE $aliases LIMIT 1;",
            )
            .bind(("thread", thread.to_string()))
            .bind(("aliases", aliases.to_vec()))
            .await
            .map_err(|e| anyhow::anyhow!("wiremsg participant_status failed: {e}"))?;
        let rows: Vec<serde_json::Value> = res
            .take(0)
            .map_err(|e| anyhow::anyhow!("wiremsg participant_status take failed: {e}"))?;
        Ok(rows.first().and_then(|r| match r["status"].as_str() {
            Some("muted") => Some(ParticipantStatus::Muted),
            Some("left") => Some(ParticipantStatus::Left),
            _ => None,
        }))
    }

    pub async fn acks_for(&self, message_id: &str) -> Result<Vec<String>> {
        let mut res = self
            .db
            .query("SELECT agent FROM wire_acks WHERE message_id = $id ORDER BY agent;")
            .bind(("id", message_id.to_string()))
            .await
            .map_err(|e| anyhow::anyhow!("wiremsg acks_for failed: {e}"))?;
        let rows: Vec<serde_json::Value> = res
            .take(0)
            .map_err(|e| anyhow::anyhow!("wiremsg acks_for take failed: {e}"))?;
        Ok(rows
            .iter()
            .filter_map(|r| r.get("agent").and_then(|v| v.as_str()).map(String::from))
            .collect())
    }

    /// cursor を一切動かさない — GUI が覗いても lane の claude の未読を減らさない。
    pub async fn history_for_agent(&self, agent: &str, limit: u64) -> Result<Vec<WireMessage>> {
        let (_, aliases) = WireMessage::wire_addr_aliases(agent);

        // SurrealDB の LIMIT は bind 変数を受けないので整数直埋め（u64 なので injection 面は無い）。
        let query = format!(
            "SELECT * FROM wire_messages
                 WHERE (to_addrs CONTAINSANY $aliases AND (delivery_to = NONE OR delivery_to CONTAINSANY $aliases)) OR from_addr INSIDE $aliases
                 ORDER BY local_seq DESC LIMIT {limit};"
        );
        let mut res = self
            .db
            .query(query)
            .bind(("aliases", aliases))
            .await
            .map_err(|e| anyhow::anyhow!("wiremsg history_for_agent failed: {e}"))?;
        let rows: Vec<serde_json::Value> = res
            .take(0)
            .map_err(|e| anyhow::anyhow!("wiremsg history_for_agent take failed: {e}"))?;
        rows.iter().map(Self::row_to_message).collect()
    }

    pub async fn acked_ids_for_agent(&self, agent: &str, ids: &[String]) -> Result<Vec<String>> {
        let (_, aliases) = WireMessage::wire_addr_aliases(agent);

        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let mut res = self
            .db
            .query(
                "SELECT message_id FROM wire_acks
                     WHERE agent INSIDE $aliases AND message_id INSIDE $ids;",
            )
            .bind(("aliases", aliases))
            .bind(("ids", ids.to_vec()))
            .await
            .map_err(|e| anyhow::anyhow!("wiremsg acked_ids_for_agent failed: {e}"))?;
        let rows: Vec<serde_json::Value> = res
            .take(0)
            .map_err(|e| anyhow::anyhow!("wiremsg acked_ids_for_agent take failed: {e}"))?;
        let unique: std::collections::BTreeSet<String> = rows
            .iter()
            .filter_map(|r| {
                r.get("message_id")
                    .and_then(|v| v.as_str())
                    .map(String::from)
            })
            .collect();
        Ok(unique.into_iter().collect())
    }

    /// 離脱者の照合は message ごとに `walk_to_root` するので、コストは件数だけでなく thread の深さにも比例する。
    pub async fn unacked_commands(&self) -> Result<Vec<(WireMessage, Vec<String>)>> {
        let mut res = self
            .db
            .query(
                "SELECT * FROM wire_messages WHERE body.category = 'command' ORDER BY local_seq;",
            )
            .await
            .map_err(|e| anyhow::anyhow!("wiremsg unacked_commands failed: {e}"))?;
        let rows: Vec<serde_json::Value> = res
            .take(0)
            .map_err(|e| anyhow::anyhow!("wiremsg unacked_commands take failed: {e}"))?;

        let mut out = Vec::new();
        for row in &rows {
            let msg = Self::row_to_message(row)?;
            let from_canon = WireMessage::canonicalize_query_agent(&msg.from);
            let acked_canon: std::collections::HashSet<String> = self
                .acks_for(&msg.id)
                .await?
                .into_iter()
                .map(|a| WireMessage::canonicalize_query_agent(&a))
                .collect();
            // 離脱済 agent は pending に数えない（読む主体が居ない宛先を待つと同報 command が鳴り続ける）。
            // root 解決に失敗したら離脱者なしに倒す（全員を待つ安全側）。
            let left_canon: std::collections::HashSet<String> =
                match self.walk_to_root(&msg.id).await {
                    Ok(root) => self
                        .left_agents(&root)
                        .await
                        .unwrap_or_default()
                        .into_iter()
                        .map(|a| WireMessage::canonicalize_query_agent(&a))
                        .collect(),
                    Err(_) => std::collections::HashSet::new(),
                };
            let mut seen = std::collections::HashSet::new();
            let pending: Vec<String> = msg
                .to
                .iter()
                .filter(|a| {
                    msg.delivery_to
                        .as_ref()
                        .is_none_or(|local| local.contains(a))
                })
                .map(|a| WireMessage::canonicalize_query_agent(a))
                .filter(|ca| {
                    *ca != from_canon
                        && !acked_canon.contains(ca)
                        && !left_canon.contains(ca)
                        && seen.insert(ca.clone())
                })
                .collect();
            if !pending.is_empty() {
                out.push((msg, pending));
            }
        }
        Ok(out)
    }

    pub async fn pending_needs_user(&self, agent: &str) -> Result<Option<WireMessage>> {
        let (_, aliases) = WireMessage::wire_addr_aliases(agent);

        let mut res = self
            .db
            .query(
                "SELECT * FROM wire_messages
                     WHERE from_addr INSIDE $aliases AND body.kind = 'needs_user'
                     ORDER BY local_seq DESC;",
            )
            .bind(("aliases", aliases))
            .await
            .map_err(|e| anyhow::anyhow!("wiremsg pending_needs_user failed: {e}"))?;
        let rows: Vec<serde_json::Value> = res
            .take(0)
            .map_err(|e| anyhow::anyhow!("wiremsg pending_needs_user take failed: {e}"))?;

        for row in &rows {
            let msg = Self::row_to_message(row)?;
            let from_canon = WireMessage::canonicalize_query_agent(&msg.from);
            let acked_canon: std::collections::HashSet<String> = self
                .acks_for(&msg.id)
                .await?
                .into_iter()
                .map(|a| WireMessage::canonicalize_query_agent(&a))
                .collect();
            let left_canon: std::collections::HashSet<String> =
                match self.walk_to_root(&msg.id).await {
                    Ok(root) => self
                        .left_agents(&root)
                        .await
                        .unwrap_or_default()
                        .into_iter()
                        .map(|a| WireMessage::canonicalize_query_agent(&a))
                        .collect(),
                    Err(_) => std::collections::HashSet::new(),
                };
            let has_pending = msg.to.iter().any(|a| {
                let ca = WireMessage::canonicalize_query_agent(a);
                ca != from_canon && !acked_canon.contains(&ca) && !left_canon.contains(&ca)
            });
            if has_pending {
                return Ok(Some(msg));
            }
        }
        Ok(None)
    }

    async fn insert_message(&self, msg: &mut WireMessage) -> Result<()> {
        let seq = self.seq.fetch_add(1, Ordering::SeqCst) + 1;
        msg.local_seq = seq;
        self.db
            .query(
                r#"
                CREATE type::record('wire_messages', $id) CONTENT {
                    id: $id, prev: $prev,
                    from_addr: $from_addr, to_addrs: $to_addrs,
                    body: $body, created_at: $created_at, local_seq: $local_seq,
                    rescued_from: $rescued_from, delivery_to: $delivery_to, federation_hosts: $federation_hosts
                }
                "#,
            )
            .bind(("id", msg.id.clone()))
            .bind(("prev", msg.prev.clone()))
            .bind(("from_addr", msg.from.clone()))
            .bind(("to_addrs", msg.to.clone()))
            .bind(("body", msg.body.clone()))
            .bind(("created_at", msg.created_at))
            .bind(("local_seq", seq))
            .bind(("rescued_from", msg.rescued_from.clone()))
            .bind(("delivery_to", msg.delivery_to.clone()))
            .bind(("federation_hosts", msg.federation_hosts.clone()))
            .await
            .map_err(|e| anyhow::anyhow!("wiremsg insert_message failed: {e}"))?
            .check()
            .map_err(|e| anyhow::anyhow!("wiremsg insert_message check failed: {e}"))?;
        Ok(())
    }

    /// `WHERE id = $id` は返却 id が `wire_messages:<uuid>` 形式で bare uuid と一致しないので `type::record` で直引きする。
    pub(crate) async fn get_message(&self, id: &str) -> Result<Option<WireMessage>> {
        let mut res = self
            .db
            .query("SELECT * FROM type::record('wire_messages', $id);")
            .bind(("id", id.to_string()))
            .await
            .map_err(|e| anyhow::anyhow!("wiremsg get_message failed: {e}"))?;
        let rows: Vec<serde_json::Value> = res
            .take(0)
            .map_err(|e| anyhow::anyhow!("wiremsg get_message take failed: {e}"))?;
        match rows.first() {
            Some(row) => Ok(Some(Self::row_to_message(row)?)),
            None => Ok(None),
        }
    }

    const WALK_MAX_DEPTH: usize = 10_000;

    async fn collect_prev_chain(&self, message_id: &str) -> Result<Vec<WireMessage>> {
        let mut chain: Vec<WireMessage> = Vec::new();
        let mut current = message_id.to_string();
        for _ in 0..Self::WALK_MAX_DEPTH {
            let msg = match self.get_message(&current).await? {
                Some(m) => m,
                None => break,
            };
            let prev = msg.prev.clone();
            chain.push(msg);
            match prev {
                None => break,
                Some(p) => current = p,
            }
        }
        Ok(chain)
    }

    pub async fn walk_to_root(&self, message_id: &str) -> Result<String> {
        let chain = self.collect_prev_chain(message_id).await?;
        Ok(chain
            .last()
            .map(|m| m.id.clone())
            .unwrap_or_else(|| message_id.to_string()))
    }

    pub async fn ancestor_chain(&self, message_id: &str) -> Result<Vec<WireMessage>> {
        let mut chain = self.collect_prev_chain(message_id).await?;
        if chain.is_empty() {
            anyhow::bail!("wiremsg ancestor_chain: message '{message_id}' not found");
        }
        chain.reverse();
        Ok(chain)
    }

    async fn messages_to_after(
        &self,
        aliases: &[String],
        cursor: Option<u64>,
    ) -> Result<Vec<WireMessage>> {
        let mut res = match cursor {
            Some(c) => {
                self.db
                    .query(
                        "SELECT * FROM wire_messages
                             WHERE (to_addrs CONTAINSANY $aliases AND (delivery_to = NONE OR delivery_to CONTAINSANY $aliases)) AND local_seq > $cursor
                             ORDER BY local_seq ASC;",
                    )
                    .bind(("aliases", aliases.to_vec()))
                    .bind(("cursor", c))
                    .await
            }
            None => {
                self.db
                    .query(
                        "SELECT * FROM wire_messages
                             WHERE (to_addrs CONTAINSANY $aliases AND (delivery_to = NONE OR delivery_to CONTAINSANY $aliases))
                             ORDER BY local_seq ASC;",
                    )
                    .bind(("aliases", aliases.to_vec()))
                    .await
            }
        }
        .map_err(|e| anyhow::anyhow!("wiremsg messages_to_after failed: {e}"))?;
        let rows: Vec<serde_json::Value> = res
            .take(0)
            .map_err(|e| anyhow::anyhow!("wiremsg messages_to_after take failed: {e}"))?;
        rows.iter().map(Self::row_to_message).collect()
    }

    pub async fn get_cursor(&self, agent: &str) -> Result<Option<u64>> {
        let agent = &WireMessage::canonicalize_query_agent(agent);
        let mut res = self
            .db
            .query("SELECT last_read FROM agent_cursor WHERE agent = $agent LIMIT 1;")
            .bind(("agent", agent.to_string()))
            .await
            .map_err(|e| anyhow::anyhow!("wiremsg get_cursor failed: {e}"))?;
        let rows: Vec<serde_json::Value> = res
            .take(0)
            .map_err(|e| anyhow::anyhow!("wiremsg get_cursor take failed: {e}"))?;
        Ok(rows.first().and_then(|row| row["last_read"].as_u64()))
    }

    async fn left_agents(&self, root_id: &str) -> Result<std::collections::HashSet<String>> {
        let mut res = self
            .db
            .query(
                "SELECT agent FROM thread_participant
                     WHERE thread = $thread AND status = 'left';",
            )
            .bind(("thread", root_id.to_string()))
            .await
            .map_err(|e| anyhow::anyhow!("wiremsg left_agents failed: {e}"))?;
        let rows: Vec<serde_json::Value> = res
            .take(0)
            .map_err(|e| anyhow::anyhow!("wiremsg left_agents take failed: {e}"))?;
        Ok(rows
            .iter()
            .filter_map(|row| row["agent"].as_str().map(|s| s.to_string()))
            .filter(|s| !s.is_empty())
            .collect())
    }

    fn extract_record_local_id(id_value: &serde_json::Value, table: &str) -> String {
        if let Some(s) = id_value.as_str() {
            let prefix = format!("{table}:");
            return s
                .strip_prefix(&prefix)
                .unwrap_or(s)
                .trim_matches('`')
                .to_string();
        }
        id_value["id"]
            .as_str()
            .or_else(|| id_value["String"].as_str())
            .unwrap_or_default()
            .to_string()
    }

    fn row_to_message(row: &serde_json::Value) -> Result<WireMessage> {
        let id = Self::extract_record_local_id(&row["id"], "wire_messages");
        let to = row["to_addrs"]
            .as_array()
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(|s| s.to_string()))
                    .collect()
            })
            .unwrap_or_default();
        Ok(WireMessage {
            id,
            prev: row["prev"].as_str().map(|s| s.to_string()),
            from: row["from_addr"].as_str().unwrap_or_default().to_string(),
            to,
            body: row["body"].clone(),
            created_at: row["created_at"].as_u64().unwrap_or_default(),
            local_seq: row["local_seq"].as_u64().unwrap_or_default(),
            rescued_from: row["rescued_from"].as_str().map(str::to_string),
            delivery_to: row["delivery_to"].as_array().map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect()
            }),
            federation_hosts: row["federation_hosts"]
                .as_array()
                .map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default(),
        })
    }
}

/// `notify_waiters` は permit を貯めず今の待機者しか起こさない。取りこぼさないよう `wire_recv` は
/// `enter_wait` → `notified()` で future を先に生成 → store を再 poll → 未読が無ければその future を await、の順を守ること。
#[derive(Clone, Default)]
pub struct WireNotifier {
    waiters: Arc<Mutex<HashMap<String, Arc<Notify>>>>,
    /// drop 時に非 async で減算するため std::sync::Mutex
    waiter_counts: Arc<std::sync::Mutex<HashMap<String, usize>>>,
}

pub(crate) struct WireWaiterGuard {
    agent: String,
    counts: Arc<std::sync::Mutex<HashMap<String, usize>>>,
}

impl Drop for WireWaiterGuard {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.counts.lock()
            && let Some(cnt) = guard.get_mut(&self.agent)
        {
            *cnt = cnt.saturating_sub(1);
            if *cnt == 0 {
                guard.remove(&self.agent);
            }
        }
    }
}

impl WireNotifier {
    pub fn new() -> Self {
        Self::default()
    }

    pub async fn handle(&self, agent: &str) -> Arc<Notify> {
        // recv と send で綴りが違っても同じ Notify を掴むよう canonical に集約する。
        let agent = WireMessage::canonicalize_query_agent(agent);
        let mut guard = self.waiters.lock().await;
        guard
            .entry(agent)
            .or_insert_with(|| Arc::new(Notify::new()))
            .clone()
    }

    pub(crate) async fn enter_wait(&self, agent: &str) -> (Arc<Notify>, WireWaiterGuard) {
        let canonical = WireMessage::canonicalize_query_agent(agent);
        let notify = self.handle(&canonical).await;
        if let Ok(mut counts) = self.waiter_counts.lock() {
            *counts.entry(canonical.clone()).or_insert(0) += 1;
        }
        (
            notify,
            WireWaiterGuard {
                agent: canonical,
                counts: self.waiter_counts.clone(),
            },
        )
    }

    pub async fn notify(&self, agent: &str) -> bool {
        let canonical = WireMessage::canonicalize_query_agent(agent);
        let had_waiter = self
            .waiter_counts
            .lock()
            .ok()
            .is_some_and(|g| g.get(&canonical).copied().unwrap_or(0) > 0);
        let notify = self.handle(&canonical).await;
        notify.notify_waiters();
        had_waiter
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn make_test_store() -> WiremsgStore {
        let db = surrealdb::engine::any::connect("mem://")
            .await
            .expect("kv-mem connect");
        db.use_ns("vp").use_db("vp").await.expect("use_ns/db");
        db.query(
            r#"
            DEFINE TABLE wire_messages SCHEMAFULL;
            DEFINE FIELD id ON wire_messages TYPE string;
            DEFINE FIELD prev ON wire_messages TYPE option<string>;
            DEFINE FIELD rescued_from ON wire_messages TYPE option<string>;
            DEFINE FIELD delivery_to ON wire_messages TYPE option<array<string>>;
            DEFINE FIELD federation_hosts ON wire_messages TYPE option<array<string>>;
            DEFINE FIELD from_addr ON wire_messages TYPE string;
            DEFINE FIELD to_addrs ON wire_messages TYPE array<string>;
            DEFINE FIELD body ON wire_messages TYPE object FLEXIBLE;
            DEFINE FIELD created_at ON wire_messages TYPE number;
            DEFINE FIELD local_seq ON wire_messages TYPE number;
            DEFINE INDEX wire_to_seq_idx ON wire_messages FIELDS to_addrs, local_seq;

            DEFINE TABLE agent_cursor SCHEMAFULL;
            DEFINE FIELD agent ON agent_cursor TYPE string;
            DEFINE FIELD last_read ON agent_cursor TYPE option<number>;
            DEFINE FIELD updated_at ON agent_cursor TYPE number;
            DEFINE INDEX agent_cursor_uniq ON agent_cursor FIELDS agent UNIQUE;

            DEFINE TABLE thread_participant SCHEMAFULL;
            DEFINE FIELD thread ON thread_participant TYPE string;
            DEFINE FIELD agent ON thread_participant TYPE string;
            DEFINE FIELD status ON thread_participant TYPE string DEFAULT 'active';
            DEFINE FIELD updated_at ON thread_participant TYPE number;
            DEFINE INDEX thread_participant_uniq ON thread_participant FIELDS thread, agent UNIQUE;
            DEFINE INDEX thread_participant_agent_idx ON thread_participant FIELDS agent, status;

            DEFINE TABLE wire_acks SCHEMAFULL;
            DEFINE FIELD message_id ON wire_acks TYPE string;
            DEFINE FIELD agent ON wire_acks TYPE string;
            DEFINE FIELD acked_at ON wire_acks TYPE number;
            DEFINE INDEX wire_acks_uniq ON wire_acks FIELDS message_id, agent UNIQUE;
            "#,
        )
        .await
        .expect("schema query")
        .check()
        .expect("schema check");

        WiremsgStore::new(Arc::new(db))
            .await
            .expect("WiremsgStore::new")
    }

    fn body(text: &str) -> serde_json::Value {
        serde_json::json!({ "text": text })
    }

    async fn mark_left(store: &WiremsgStore, root_id: &str, agent: &str) {
        store
            .db()
            .query(
                "CREATE thread_participant CONTENT {
                     thread: $thread, agent: $agent, status: 'left', updated_at: 0
                 };",
            )
            .bind(("thread", root_id.to_string()))
            .bind(("agent", agent.to_string()))
            .await
            .expect("create left")
            .check()
            .expect("create left check");
    }

    #[test]
    fn wire_message_root_has_no_prev() {
        let msg = WireMessage::new_root("a@vp", vec!["b@vp".into()], body("hi"));
        assert!(msg.prev.is_none(), "root の prev は None");
        assert_eq!(msg.local_seq, 0, "INSERT 前は local_seq = 0");
    }

    #[test]
    fn wire_message_reply_carries_prev() {
        let reply = WireMessage::new_reply("a@vp", vec!["b@vp".into()], body("re"), "parent-id");
        assert_eq!(reply.prev.as_deref(), Some("parent-id"), "prev = 返信先 id");
        assert_eq!(reply.local_seq, 0, "INSERT 前は local_seq = 0");
    }

    #[tokio::test]
    async fn send_root_recipient_sees_root_message() {
        let store = make_test_store().await;
        let root = store
            .send_root("alice@vp", &["bob@vp".to_string()], body("hello bob"))
            .await
            .expect("send_root");

        let unread = store.fetch_unread("bob@vp").await.expect("fetch bob");
        assert_eq!(unread.len(), 1, "起点 message が未読で 1 件届く");
        assert_eq!(unread[0].id, root.id);
        assert_eq!(unread[0].body, body("hello bob"));
    }

    #[tokio::test]
    async fn send_root_sender_does_not_see_own_message() {
        let store = make_test_store().await;
        store
            .send_root("alice@vp", &["bob@vp".to_string()], body("hello"))
            .await
            .expect("send_root");

        let unread = store.fetch_unread("alice@vp").await.expect("fetch alice");
        assert!(unread.is_empty(), "送信者は自分の root message を読まない");
    }

    #[tokio::test]
    async fn local_seq_is_strictly_monotonic() {
        let store = make_test_store().await;
        let m1 = store
            .send_root("alice@vp", &["bob@vp".to_string()], body("1"))
            .await
            .expect("m1");
        let m2 = store
            .send_root("alice@vp", &["bob@vp".to_string()], body("2"))
            .await
            .expect("m2");
        let m3 = store
            .send_reply("alice@vp", &["bob@vp".to_string()], body("3"), &m1.id)
            .await
            .expect("m3");
        assert_eq!(m1.local_seq, 1, "1 件目の local_seq は 1");
        assert_eq!(m2.local_seq, 2, "2 件目の local_seq は 2");
        assert_eq!(m3.local_seq, 3, "3 件目 (reply) の local_seq は 3");
    }

    #[tokio::test]
    async fn new_store_restores_seq_from_max_local_seq() {
        let store = make_test_store().await;
        store
            .send_root("alice@vp", &["bob@vp".to_string()], body("a"))
            .await
            .expect("a");
        let m2 = store
            .send_root("alice@vp", &["bob@vp".to_string()], body("b"))
            .await
            .expect("b");
        assert_eq!(m2.local_seq, 2);

        let restored = WiremsgStore::new(store.db.clone())
            .await
            .expect("restore store");
        let m3 = restored
            .send_root("alice@vp", &["bob@vp".to_string()], body("c"))
            .await
            .expect("c");
        assert_eq!(
            m3.local_seq, 3,
            "再構築 store は max local_seq から採番を継ぐ"
        );
    }

    #[tokio::test]
    async fn new_store_starts_seq_at_one_when_empty() {
        let store = make_test_store().await;
        let first = store
            .send_root("alice@vp", &["bob@vp".to_string()], body("first"))
            .await
            .expect("first");
        assert_eq!(
            first.local_seq, 1,
            "空 accumulation の最初の message は seq 1"
        );
    }

    #[tokio::test]
    async fn cursor_advances_and_message_not_redelivered() {
        let store = make_test_store().await;
        store
            .send_root("alice@vp", &["bob@vp".to_string()], body("once"))
            .await
            .expect("send_root");

        let unread = store.fetch_unread("bob@vp").await.expect("fetch 1");
        assert_eq!(unread.len(), 1);

        let last = unread.last().unwrap();
        store
            .advance_cursor("bob@vp", last.local_seq)
            .await
            .expect("advance");

        let again = store.fetch_unread("bob@vp").await.expect("fetch 2");
        assert!(
            again.is_empty(),
            "cursor 前進後は同じ message を再配信しない"
        );
    }

    #[tokio::test]
    async fn recv_fetches_then_advances_cursor() {
        let store = make_test_store().await;
        store
            .send_root("alice@vp", &["bob@vp".to_string()], body("once"))
            .await
            .expect("send_root");

        let first = store.recv("bob@vp").await.expect("recv 1");
        assert_eq!(first.len(), 1, "未読 1 件");

        let second = store.recv("bob@vp").await.expect("recv 2");
        assert!(second.is_empty(), "recv 後は cursor が前進し再配信されない");
    }

    #[tokio::test]
    async fn recv_drains_multiple_threads_with_single_cursor() {
        let store = make_test_store().await;
        store
            .send_root("alice@vp", &["bob@vp".to_string()], body("t1"))
            .await
            .expect("t1");
        store
            .send_root("carol@vp", &["bob@vp".to_string()], body("t2"))
            .await
            .expect("t2");

        let first = store.recv("bob@vp").await.expect("recv 1");
        assert_eq!(first.len(), 2, "2 thread 分の未読");

        let second = store.recv("bob@vp").await.expect("recv 2");
        assert!(second.is_empty(), "単一 cursor 前進で再配信なし");
    }

    #[tokio::test]
    async fn same_millisecond_messages_not_lost_with_local_seq() {
        let store = make_test_store().await;
        let fixed_ts = 1_700_000_000_000u64;
        for i in 0..3 {
            let mut msg = WireMessage::new_root(
                "alice@vp",
                vec!["bob@vp".to_string()],
                body(&format!("m{i}")),
            );
            msg.created_at = fixed_ts;
            store.insert_message(&mut msg).await.expect("insert");
        }
        let unread = store.fetch_unread("bob@vp").await.expect("fetch");
        assert_eq!(unread.len(), 3, "同一 ms の 3 件すべてが未読で見える");
        assert!(
            unread.iter().all(|m| m.created_at == fixed_ts),
            "3 件は created_at 同値"
        );
        let seqs: Vec<u64> = unread.iter().map(|m| m.local_seq).collect();
        assert_eq!(seqs, vec![1, 2, 3], "local_seq で厳密に区別される");

        store.advance_cursor("bob@vp", 1).await.expect("advance 1");
        let rest = store.fetch_unread("bob@vp").await.expect("fetch rest");
        assert_eq!(
            rest.len(),
            2,
            "同一 ms でも cursor 後続の 2 件を取りこぼさない"
        );
        assert_eq!(rest[0].local_seq, 2);
        assert_eq!(rest[1].local_seq, 3);
    }

    #[tokio::test]
    async fn reply_delivered_to_thread_participants() {
        let store = make_test_store().await;
        let root = store
            .send_root("alice@vp", &["bob@vp".to_string()], body("q"))
            .await
            .expect("send_root");

        let _ = store.recv("bob@vp").await.expect("bob recv root");

        let reply = store
            .send_reply("alice@vp", &["bob@vp".to_string()], body("a"), &root.id)
            .await
            .expect("send_reply");
        assert_eq!(reply.prev.as_deref(), Some(root.id.as_str()), "prev = root");

        let bob_unread = store.fetch_unread("bob@vp").await.expect("bob fetch 2");
        assert_eq!(bob_unread.len(), 1, "reply 1 件が未読で届く");
        assert_eq!(bob_unread[0].id, reply.id);
    }

    #[tokio::test]
    async fn reply_sender_does_not_see_own_reply() {
        let store = make_test_store().await;
        let root = store
            .send_root("alice@vp", &["bob@vp".to_string()], body("q"))
            .await
            .expect("send_root");
        store
            .send_reply("alice@vp", &["bob@vp".to_string()], body("a"), &root.id)
            .await
            .expect("send_reply");

        let alice_unread = store.fetch_unread("alice@vp").await.expect("alice fetch");
        assert!(
            alice_unread.is_empty(),
            "送信者は自分の reply を未読として見ない (to に居ないため)"
        );
    }

    #[tokio::test]
    async fn reply_expands_carrying_forward_prev_participants() {
        let store = make_test_store().await;
        let root = store
            .send_root(
                "alice@vp",
                &["bob@vp".to_string(), "carol@vp".to_string()],
                body("root"),
            )
            .await
            .expect("send_root");

        let reply = store
            .send_reply("bob@vp", &[], body("reply"), &root.id)
            .await
            .expect("send_reply");
        assert!(reply.to.contains(&"alice@vp".to_string()), "alice に展開");
        assert!(reply.to.contains(&"carol@vp".to_string()), "carol に展開");
        assert!(
            !reply.to.contains(&"bob@vp".to_string()),
            "from は to に含めない"
        );

        let carol_unread = store.fetch_unread("carol@vp").await.expect("carol fetch");
        assert!(
            carol_unread.iter().any(|m| m.id == reply.id),
            "reply-all 展開で carol が reply を受信"
        );
    }

    #[tokio::test]
    async fn reply_participants_carry_forward_across_chain() {
        let store = make_test_store().await;
        let root = store
            .send_root("alice@vp", &["bob@vp".to_string()], body("root"))
            .await
            .expect("root");
        let reply1 = store
            .send_reply("bob@vp", &["carol@vp".to_string()], body("r1"), &root.id)
            .await
            .expect("reply1");
        assert!(reply1.to.contains(&"alice@vp".to_string()));
        assert!(reply1.to.contains(&"carol@vp".to_string()));
        let reply2 = store
            .send_reply("carol@vp", &[], body("r2"), &reply1.id)
            .await
            .expect("reply2");
        assert!(
            reply2.to.contains(&"alice@vp".to_string()),
            "alice が枝を伝播して reply2 に残る"
        );
        assert!(
            reply2.to.contains(&"bob@vp".to_string()),
            "bob が枝を伝播して reply2 に残る"
        );
        assert!(!reply2.to.contains(&"carol@vp".to_string()), "from は除外");
    }

    #[tokio::test]
    async fn reply_new_participant_sees_messages_from_join() {
        let store = make_test_store().await;
        let root = store
            .send_root("alice@vp", &["bob@vp".to_string()], body("root"))
            .await
            .expect("send_root");

        let reply = store
            .send_reply(
                "alice@vp",
                &["bob@vp".to_string(), "carol@vp".to_string()],
                body("reply"),
                &root.id,
            )
            .await
            .expect("send_reply");

        let carol_unread = store.fetch_unread("carol@vp").await.expect("carol fetch");
        assert_eq!(
            carol_unread.len(),
            1,
            "途中参加者は参加時点以降の message のみ受信"
        );
        assert_eq!(carol_unread[0].id, reply.id, "受信するのは reply");
        assert!(
            !carol_unread.iter().any(|m| m.id == root.id),
            "参加前の root は受信しない"
        );
    }

    #[tokio::test]
    async fn reply_to_missing_message_errors() {
        let store = make_test_store().await;
        let result = store
            .send_reply("a@vp", &["b@vp".to_string()], body("x"), "nonexistent-id")
            .await;
        assert!(result.is_err(), "存在しない prev は Err");
    }

    #[tokio::test]
    async fn walk_to_root_of_root_is_self() {
        let store = make_test_store().await;
        let root = store
            .send_root("alice@vp", &["bob@vp".to_string()], body("root"))
            .await
            .expect("root");
        let resolved = store.walk_to_root(&root.id).await.expect("walk");
        assert_eq!(resolved, root.id, "root の root は自身");
    }

    #[tokio::test]
    async fn walk_to_root_traverses_prev_chain() {
        let store = make_test_store().await;
        let root = store
            .send_root("alice@vp", &["bob@vp".to_string()], body("root"))
            .await
            .expect("root");
        let r1 = store
            .send_reply("bob@vp", &[], body("r1"), &root.id)
            .await
            .expect("r1");
        let r2 = store
            .send_reply("alice@vp", &[], body("r2"), &r1.id)
            .await
            .expect("r2");
        assert_eq!(
            store.walk_to_root(&r2.id).await.expect("walk r2"),
            root.id,
            "多段 reply の root は thread の起点"
        );
        assert_eq!(store.walk_to_root(&r1.id).await.expect("walk r1"), root.id,);
    }

    #[tokio::test]
    async fn ancestor_chain_of_root_is_self_only() {
        let store = make_test_store().await;
        let root = store
            .send_root("alice@vp", &["bob@vp".to_string()], body("root"))
            .await
            .expect("root");
        let chain = store.ancestor_chain(&root.id).await.expect("chain");
        assert_eq!(chain.len(), 1, "root の系譜は自身のみ");
        assert_eq!(chain[0].id, root.id);
    }

    #[tokio::test]
    async fn ancestor_chain_returns_root_first_chronological() {
        let store = make_test_store().await;
        let root = store
            .send_root("alice@vp", &["bob@vp".to_string()], body("root"))
            .await
            .expect("root");
        let r1 = store
            .send_reply("bob@vp", &[], body("r1"), &root.id)
            .await
            .expect("r1");
        let r2 = store
            .send_reply("alice@vp", &[], body("r2"), &r1.id)
            .await
            .expect("r2");

        let chain = store.ancestor_chain(&r2.id).await.expect("chain");
        let ids: Vec<&str> = chain.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(
            ids,
            vec![root.id.as_str(), r1.id.as_str(), r2.id.as_str()],
            "系譜は root 先頭・指定 message 末尾の chronological 順"
        );
        assert!(
            chain[0].local_seq < chain[1].local_seq && chain[1].local_seq < chain[2].local_seq,
            "root-first は local_seq 昇順と整合"
        );
    }

    #[tokio::test]
    async fn ancestor_chain_from_middle_excludes_descendants() {
        let store = make_test_store().await;
        let root = store
            .send_root("alice@vp", &["bob@vp".to_string()], body("root"))
            .await
            .expect("root");
        let r1 = store
            .send_reply("bob@vp", &[], body("r1"), &root.id)
            .await
            .expect("r1");
        let _r2 = store
            .send_reply("alice@vp", &[], body("r2"), &r1.id)
            .await
            .expect("r2");

        let chain = store.ancestor_chain(&r1.id).await.expect("chain");
        let ids: Vec<&str> = chain.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(
            ids,
            vec![root.id.as_str(), r1.id.as_str()],
            "中間 message の系譜は root→自身のみ (子孫は含まない)"
        );
    }

    #[tokio::test]
    async fn ancestor_chain_missing_message_errors() {
        let store = make_test_store().await;
        let result = store.ancestor_chain("nonexistent-id").await;
        assert!(result.is_err(), "存在しない message は Err");
    }

    #[tokio::test]
    async fn ancestor_chain_broken_prev_returns_collected_so_far() {
        let store = make_test_store().await;
        let root = store
            .send_root("alice@vp", &["bob@vp".to_string()], body("root"))
            .await
            .expect("root");
        let r1 = store
            .send_reply("bob@vp", &[], body("r1"), &root.id)
            .await
            .expect("r1");
        store
            .db()
            .query("DELETE type::record('wire_messages', $id);")
            .bind(("id", root.id.clone()))
            .await
            .expect("delete root")
            .check()
            .expect("delete root check");

        let chain = store.ancestor_chain(&r1.id).await.expect("chain");
        let ids: Vec<&str> = chain.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(
            ids,
            vec![r1.id.as_str()],
            "prev chain 断裂時は辿れた分のみ返す (防御的)"
        );
    }

    #[tokio::test]
    async fn ancestor_chain_does_not_touch_cursor() {
        let store = make_test_store().await;
        let root = store
            .send_root("alice@vp", &["bob@vp".to_string()], body("root"))
            .await
            .expect("root");
        let r1 = store
            .send_reply("alice@vp", &["bob@vp".to_string()], body("r1"), &root.id)
            .await
            .expect("r1");

        let before = store.fetch_unread("bob@vp").await.expect("before");
        assert_eq!(before.len(), 2, "ancestor_chain 呼出前は未読 2 件");

        let _ = store.ancestor_chain(&r1.id).await.expect("chain 1");
        let _ = store.ancestor_chain(&r1.id).await.expect("chain 2");

        let after = store.fetch_unread("bob@vp").await.expect("after");
        assert_eq!(
            after.len(),
            2,
            "ancestor_chain は read-only — cursor を前進させない"
        );
    }

    #[tokio::test]
    async fn reply_expansion_excludes_left() {
        let store = make_test_store().await;
        let root = store
            .send_root(
                "alice@vp",
                &["bob@vp".to_string(), "carol@vp".to_string()],
                body("root"),
            )
            .await
            .expect("send_root");

        mark_left(&store, &root.id, "carol@vp").await;

        let reply = store
            .send_reply("bob@vp", &[], body("reply"), &root.id)
            .await
            .expect("send_reply");
        assert!(
            !reply.to.contains(&"carol@vp".to_string()),
            "left した agent は reply-all 展開から除外される"
        );
        assert!(reply.to.contains(&"alice@vp".to_string()), "alice は残る");
    }

    #[tokio::test]
    async fn left_agent_drains_pre_leave_unread_but_not_new_replies() {
        let store = make_test_store().await;
        let root = store
            .send_root("alice@vp", &["bob@vp".to_string()], body("root"))
            .await
            .expect("send_root");

        mark_left(&store, &root.id, "bob@vp").await;

        let unread = store.fetch_unread("bob@vp").await.expect("fetch");
        assert_eq!(
            unread.len(),
            1,
            "leave 前から to に入っていた未読は drain できる (recv 側 filter 廃止)"
        );
        assert_eq!(unread[0].id, root.id);

        let reply = store
            .send_reply("alice@vp", &[], body("reply"), &root.id)
            .await
            .expect("send_reply");
        assert!(
            !reply.to.contains(&"bob@vp".to_string()),
            "left した agent は以後の reply の to に入らない"
        );

        let after = store.fetch_unread("bob@vp").await.expect("fetch after");
        assert_eq!(after.len(), 1, "left 後の reply は to に入らず届かない");
        assert_eq!(
            after[0].id, root.id,
            "届くのは leave 前から to の root のみ"
        );
    }

    #[tokio::test]
    async fn fetch_unread_spans_multiple_threads_sorted() {
        let store = make_test_store().await;
        let t1 = store
            .send_root("alice@vp", &["bob@vp".to_string()], body("t1"))
            .await
            .expect("t1");
        let t2 = store
            .send_root("carol@vp", &["bob@vp".to_string()], body("t2"))
            .await
            .expect("t2");
        assert_ne!(t1.id, t2.id, "別 thread (root id が異なる)");

        let unread = store.fetch_unread("bob@vp").await.expect("fetch");
        assert_eq!(unread.len(), 2, "2 thread 分の未読");
        assert!(
            unread[0].local_seq < unread[1].local_seq,
            "local_seq 昇順で整列"
        );
    }

    #[tokio::test]
    async fn fetch_unread_no_messages_is_empty() {
        let store = make_test_store().await;
        let unread = store.fetch_unread("stranger@vp").await.expect("fetch");
        assert!(unread.is_empty());
    }

    #[tokio::test]
    async fn unread_count_by_thread_derives_per_thread() {
        let store = make_test_store().await;
        let t1 = store
            .send_root("alice@vp", &["bob@vp".to_string()], body("t1-root"))
            .await
            .expect("t1");
        store
            .send_reply(
                "alice@vp",
                &["bob@vp".to_string()],
                body("t1-reply"),
                &t1.id,
            )
            .await
            .expect("t1 reply");
        let t2 = store
            .send_root("carol@vp", &["bob@vp".to_string()], body("t2-root"))
            .await
            .expect("t2");

        let counts = store
            .unread_count_by_thread("bob@vp")
            .await
            .expect("unread count");
        assert_eq!(counts.get(&t1.id).copied(), Some(2), "t1 は 2 件");
        assert_eq!(counts.get(&t2.id).copied(), Some(1), "t2 は 1 件");

        let _ = store.recv("bob@vp").await.expect("drain");
        let after = store
            .unread_count_by_thread("bob@vp")
            .await
            .expect("unread count after");
        assert!(after.is_empty(), "drain 後は未読 thread なし");
    }

    #[tokio::test]
    async fn advance_cursor_does_not_regress() {
        let store = make_test_store().await;
        store
            .send_root("alice@vp", &["bob@vp".to_string()], body("x"))
            .await
            .expect("send_root");

        store
            .advance_cursor("bob@vp", 1_000_000)
            .await
            .expect("advance big");
        store
            .advance_cursor("bob@vp", 1)
            .await
            .expect("advance small");

        let unread = store.fetch_unread("bob@vp").await.expect("fetch");
        assert!(unread.is_empty(), "cursor は後退しない");
    }

    #[tokio::test]
    async fn advance_cursor_creates_row_if_absent() {
        let store = make_test_store().await;
        store
            .send_root("alice@vp", &["bob@vp".to_string()], body("x"))
            .await
            .expect("send_root");

        store
            .advance_cursor("bob@vp", 1_000_000)
            .await
            .expect("advance creates row");

        let unread = store.fetch_unread("bob@vp").await.expect("fetch");
        assert!(unread.is_empty(), "cursor 行が作成され未読が drain される");
    }

    #[tokio::test]
    async fn advance_cursor_concurrent_is_atomic() {
        let store = make_test_store().await;
        store
            .send_root("alice@vp", &["bob@vp".to_string()], body("x"))
            .await
            .expect("send_root");

        let s1 = store.clone();
        let s2 = store.clone();
        let h1 = tokio::spawn(async move { s1.advance_cursor("bob@vp", 5).await });
        let h2 = tokio::spawn(async move { s2.advance_cursor("bob@vp", 7).await });
        let (r1, r2) = (h1.await.expect("join1"), h2.await.expect("join2"));
        assert!(r1.is_ok(), "並行 advance #1 が unique 制約で失敗しない");
        assert!(r2.is_ok(), "並行 advance #2 が unique 制約で失敗しない");

        let mut res = store
            .db()
            .query("SELECT count() FROM agent_cursor WHERE agent = 'bob@vp' GROUP ALL;")
            .await
            .expect("count query");
        let rows: Vec<serde_json::Value> = res.take(0).expect("count take");
        let count = rows.first().and_then(|r| r["count"].as_u64()).unwrap_or(0);
        assert_eq!(count, 1, "agent_cursor 行は per-agent 1 つだけ");
    }

    #[tokio::test]
    async fn wire_notifier_future_before_notify_is_caught() {
        let notifier = WireNotifier::new();
        let handle = notifier.handle("bob@vp").await;
        let fut = handle.notified();
        tokio::pin!(fut);
        notifier.notify("bob@vp").await;
        tokio::time::timeout(std::time::Duration::from_millis(500), fut)
            .await
            .expect("future 生成後の notify は捕捉される");
    }

    #[tokio::test]
    async fn wire_notifier_isolated_per_agent() {
        let notifier = WireNotifier::new();
        let handle = notifier.handle("bob@vp").await;
        let fut = handle.notified();
        tokio::pin!(fut);
        notifier.notify("carol@vp").await;
        let result = tokio::time::timeout(std::time::Duration::from_millis(150), fut).await;
        assert!(result.is_err(), "別 agent への notify では起床しない");
    }

    #[tokio::test]
    async fn ack_records_and_is_idempotent() {
        let store = make_test_store().await;
        let msg = store
            .send_root(
                "agent@vp",
                &["agent@nexus".to_string()],
                body("command やって"),
            )
            .await
            .expect("send_root");

        assert!(
            store.ack(&msg.id, "agent@nexus").await.expect("初回 ack"),
            "初回 ack は新規 = true"
        );
        assert!(
            !store.ack(&msg.id, "agent@nexus").await.expect("再 ack"),
            "同一 (message, agent) の再 ack は冪等 = false"
        );

        let acked = store.acks_for(&msg.id).await.expect("acks_for");
        assert_eq!(acked, vec!["agent@nexus".to_string()]);
    }

    #[tokio::test]
    async fn ack_unknown_message_errors() {
        let store = make_test_store().await;
        assert!(store.ack("no-such-id", "agent@nexus").await.is_err());
    }

    #[tokio::test]
    async fn leaving_agent_drops_out_of_pending() {
        let store = make_test_store().await;
        let cmd = store
            .send_root(
                "agent@vp",
                &["agent@vpcode/lead".to_string(), "agent@vp/gone".to_string()],
                serde_json::json!({"category": "command", "text": "設計これで進めます"}),
            )
            .await
            .expect("command send");

        store.ack(&cmd.id, "agent@vpcode/lead").await.expect("ack");
        let pending = store.unacked_commands().await.expect("unacked");
        assert_eq!(
            pending[0].1,
            vec!["agent@vp/gone".to_string()],
            "前提: 消える側が未 ack で残り、nudge が止まらない"
        );

        let left = store
            .leave_all_threads("agent@vp/gone")
            .await
            .expect("leave");
        assert_eq!(left, 1, "参加していた 1 thread から離脱");

        assert!(
            store.unacked_commands().await.expect("unacked").is_empty(),
            "離脱した宛先は待たない = nudge が止まる"
        );

        assert_eq!(
            store
                .leave_all_threads("agent@vp/gone")
                .await
                .expect("leave 2"),
            0,
            "既に離脱済なら数えない"
        );

        let msg = store
            .get_message(&cmd.id)
            .await
            .expect("get")
            .expect("exists");
        assert!(
            msg.to.contains(&"agent@vp/gone".to_string()),
            "宛先の履歴は消さない（誰に送ったかは事実として残る）"
        );
    }

    #[tokio::test]
    async fn unacked_commands_lists_pending_recipients() {
        let store = make_test_store().await;
        let cmd = store
            .send_root(
                "agent@vp",
                &["agent@nexus".to_string(), "agent@vp/w1".to_string()],
                serde_json::json!({"category": "command", "text": "やって"}),
            )
            .await
            .expect("command send");
        store
            .send_root(
                "agent@vp",
                &["agent@nexus".to_string()],
                serde_json::json!({"category": "event", "text": "info"}),
            )
            .await
            .expect("event send");

        let pending = store.unacked_commands().await.expect("unacked");
        assert_eq!(pending.len(), 1, "command のみ (event は対象外)");
        assert_eq!(pending[0].0.id, cmd.id);
        assert_eq!(
            pending[0].1,
            vec!["agent@nexus".to_string(), "agent@vp/w1".to_string()],
            "未 ack の受信者全員 (送信者は含まない)"
        );

        store.ack(&cmd.id, "agent@nexus").await.expect("ack 1");
        let pending = store.unacked_commands().await.expect("unacked 2");
        assert_eq!(pending[0].1, vec!["agent@vp/w1".to_string()]);
        store.ack(&cmd.id, "agent@vp/w1").await.expect("ack 2");
        assert!(
            store
                .unacked_commands()
                .await
                .expect("unacked 3")
                .is_empty()
        );
    }

    /// 予約名の全世代を畳めるのは `validate_sub_name` が作成禁止にしているから — 予約を外すならここも見直す。
    #[tokio::test]
    async fn world_daemon_share_inbox_thread_and_ack_ledger() {
        let store = make_test_store().await;
        let msg = store
            .send_root("agent@repo", &["agent@daemon".into()], body("world task"))
            .await
            .unwrap();
        let received = store.recv("agent@world").await.unwrap();
        assert_eq!(received.len(), 1);
        assert_eq!(received[0].id, msg.id);
        assert!(store.recv("daemon/lane/lead").await.unwrap().is_empty());
        assert!(store.ack(&msg.id, "agent@daemon").await.unwrap());
        assert!(!store.ack(&msg.id, "agent@world").await.unwrap());
        let reply = store
            .send_reply("agent@daemon", &[], body("done"), &msg.id)
            .await
            .unwrap();
        assert_eq!(reply.from, "agent@world");
        assert_eq!(reply.prev.as_deref(), Some(msg.id.as_str()));
        assert_eq!(reply.to, vec!["agent@repo"]);
    }

    #[test]
    fn world_daemon_addresses_share_canonical_identity() {
        for alias in [
            "daemon",
            "daemon/lead",
            "daemon/lane/main",
            "agent@daemon",
            "agent@daemon/root",
            "agent@daemon/lane/conductor",
        ] {
            assert_eq!(
                WireMessage::canonicalize_query_agent(alias),
                "agent@world",
                "{alias}"
            );
        }
        for alias in [
            "agent@host.local/daemon",
            "agent@host.local/daemon/lane/lead",
        ] {
            assert_eq!(
                WireMessage::normalize_wire_addr(alias),
                "agent@host.local/world"
            );
        }
        let (_, aliases) = WireMessage::wire_addr_aliases("agent@world");
        assert!(aliases.contains(&"agent@daemon".to_string()));
        assert!(aliases.contains(&"daemon/lane/root".to_string()));
        assert_eq!(
            WireMessage::canonicalize_query_agent("agent@daemon/worker"),
            "agent@daemon/worker"
        );
    }

    #[tokio::test]
    async fn world_machine_share_inbox_thread_and_ack_ledger() {
        let store = make_test_store().await;
        let msg = store
            .send_root("agent@repo", &["agent@machine".into()], body("world task"))
            .await
            .unwrap();
        let received = store.recv("agent@world").await.unwrap();
        assert_eq!(received.len(), 1);
        assert_eq!(received[0].id, msg.id);
        assert!(store.recv("machine/lane/lead").await.unwrap().is_empty());
        assert!(store.ack(&msg.id, "agent@machine").await.unwrap());
        assert!(!store.ack(&msg.id, "agent@world").await.unwrap());
        assert!(!store.ack(&msg.id, "agent@daemon").await.unwrap());
        let reply = store
            .send_reply("agent@machine", &[], body("done"), &msg.id)
            .await
            .unwrap();
        assert_eq!(reply.from, "agent@world");
        assert_eq!(reply.prev.as_deref(), Some(msg.id.as_str()));
        assert_eq!(reply.to, vec!["agent@repo"]);
    }

    #[test]
    fn world_machine_addresses_share_canonical_identity() {
        for alias in [
            "machine",
            "machine/lead",
            "machine/lane/main",
            "agent@machine",
            "agent@machine/root",
            "agent@machine/lane/conductor",
        ] {
            assert_eq!(
                WireMessage::canonicalize_query_agent(alias),
                "agent@world",
                "{alias}"
            );
        }
        for alias in [
            "agent@host.local/machine",
            "agent@host.local/machine/lane/lead",
        ] {
            assert_eq!(
                WireMessage::normalize_wire_addr(alias),
                "agent@host.local/world"
            );
        }
        let (_, aliases) = WireMessage::wire_addr_aliases("agent@world");
        assert!(aliases.contains(&"agent@machine".to_string()));
        assert!(aliases.contains(&"machine/lane/root".to_string()));
        assert_eq!(
            WireMessage::canonicalize_query_agent("agent@machine/worker"),
            "agent@machine/worker"
        );
    }

    #[test]
    fn normalize_wire_addr_folds_only_reserved_aliases() {
        let n = WireMessage::normalize_wire_addr;
        assert_eq!(n("agent@creo-ui/lead"), "agent@creo-ui");
        assert_eq!(n("agent@creo-ui/main"), "agent@creo-ui");
        assert_eq!(n("agent@nexus/root"), "agent@nexus");
        assert_eq!(n("agent@vp/conductor"), "agent@vp");
        assert_eq!(n("agent@creo-ui/lane/lead"), "agent@creo-ui");
        assert_eq!(n("agent@creo-ui/sub/main"), "agent@creo-ui");
        assert_eq!(n("agent@creo-ui/wing/root"), "agent@creo-ui");
        assert_eq!(n("agent@creo-ui/lane/sub1"), "agent@creo-ui/sub1");
        assert_eq!(n("agent@creo-ui/sub/sub1"), "agent@creo-ui/sub1");
        assert_eq!(n("agent@vp/sampler"), "agent@vp/sampler");
        assert_eq!(n("agent@vp/lane"), "agent@vp/lane");
        assert_eq!(
            n("agent@mako.chronista.club/vp/lane/lead"),
            "agent@mako.chronista.club/vp"
        );
        assert_eq!(
            n("bob@mako.chronista.club/vp/lane/lead"),
            "bob@mako.chronista.club/vp"
        );
        assert_eq!(
            n("agent@mako.chronista.club/vp/sub/objrec"),
            "agent@mako.chronista.club/vp/objrec"
        );
        assert_eq!(n("agent@vp"), "agent@vp");
        assert_eq!(n("bob@vp"), "bob@vp");
        assert_eq!(n("vp-cli"), "vp-cli");
        assert_eq!(n("agent"), "agent");
        assert_eq!(n("foo/lead"), "foo/lead");
    }

    #[test]
    fn wire_addr_aliases_forms_disjoint_equivalence_classes() {
        let (lead_canon, lead_aliases) = WireMessage::wire_addr_aliases("creo-memories");
        assert_eq!(lead_canon, "agent@creo-memories");
        for expected in [
            "creo-memories",
            "agent@creo-memories",
            "creo-memories/lead",
            "creo-memories/lane/lead",
            "creo-memories/sub/lead",
            "creo-memories/wing/lead",
            "agent@creo-memories/lead",
            "agent@creo-memories/lane/lead",
            "agent@creo-memories/sub/main",
        ] {
            assert!(
                lead_aliases.contains(&expected.to_string()),
                "lead aliases missing {expected}: {lead_aliases:?}"
            );
        }
        for alias in &lead_aliases {
            assert_eq!(WireMessage::canonicalize_query_agent(alias), lead_canon);
        }
        assert!(!lead_aliases.contains(&"agent@creo-memories/lane".to_string()));
        assert!(!lead_aliases.contains(&"creo-memories/lane".to_string()));

        let (sub_lane_canon, sub_lane_aliases) =
            WireMessage::wire_addr_aliases("creo-memories/lane");
        assert_eq!(sub_lane_canon, "agent@creo-memories/lane");
        assert!(sub_lane_aliases.contains(&"creo-memories/lane".to_string()));
        assert!(sub_lane_aliases.contains(&"creo-memories/lane/lane".to_string()));
        for alias in &sub_lane_aliases {
            assert_eq!(WireMessage::canonicalize_query_agent(alias), sub_lane_canon);
            assert!(
                !lead_aliases.contains(alias),
                "lead と sublane 'lane' が交差してはならない: {alias}"
            );
        }

        assert_eq!(WireMessage::canonicalize_query_agent("vp-cli"), "vp-cli");
        assert_eq!(WireMessage::canonicalize_query_agent("agent"), "agent");
        assert_eq!(WireMessage::canonicalize_query_agent("bob@vp"), "bob@vp");

        for special in [
            "agent@vp-cli",
            "agent@agent",
            "agent@host:8080",
            "agent@a@b",
            "agent@mako.chronista.club/main/lead",
            "agent@mako.chronista.club/main/lane/lead",
            "bob@mako.chronista.club/main/lead",
            "agent@vp /lead",
            "agent@vp /lane/lead",
            "agent@vp/ /lead",
            "bob@mako.chronista.club/vp /lead",
            "creo-memories /lead",
            "foo bar",
        ] {
            let norm1 = WireMessage::normalize_wire_addr(special);
            let norm2 = WireMessage::normalize_wire_addr(&norm1);
            assert_eq!(
                norm2, norm1,
                "normalize_wire_addr must be idempotent: {special}"
            );

            let (canon, aliases) = WireMessage::wire_addr_aliases(special);
            assert_eq!(
                WireMessage::canonicalize_query_agent(&canon),
                canon,
                "canonicalize_query_agent must be idempotent: {special}"
            );
            for alias in &aliases {
                assert_eq!(
                    WireMessage::canonicalize_query_agent(alias),
                    canon,
                    "equivalence-class violation for {special}: alias={alias}"
                );
            }
        }
        let (_, vp_cli_aliases) = WireMessage::wire_addr_aliases("agent@vp-cli");
        assert!(
            !vp_cli_aliases.contains(&"vp-cli".to_string()),
            "agent@vp-cli が CLI 送信元 'vp-cli' を巻き込んではならない"
        );
    }

    #[tokio::test]
    async fn alias_addressed_command_is_cleared_by_bare_ack() {
        let store = make_test_store().await;
        let cmd = store
            .send_root(
                "agent@anycreative.tech/main",
                &["agent@creo-ui/main".to_string()],
                serde_json::json!({"category": "command", "text": "task"}),
            )
            .await
            .expect("send");
        store.ack(&cmd.id, "agent@creo-ui").await.expect("ack");
        assert!(
            store.unacked_commands().await.expect("unacked").is_empty(),
            "bare ack が alias 宛の pending を消す（main は予約名なので同一 agent）"
        );
    }

    #[tokio::test]
    async fn bare_agent_sees_alias_addressed_unread() {
        let store = make_test_store().await;
        store
            .send_root(
                "agent@vp",
                &["agent@creo-ui/main".to_string()],
                serde_json::json!({"category": "event", "text": "hi"}),
            )
            .await
            .expect("send");
        let unread = store.fetch_unread("agent@creo-ui").await.expect("fetch");
        assert_eq!(unread.len(), 1, "alias 宛は bare の自分宛として読める");
    }

    #[tokio::test]
    async fn reply_does_not_keep_senders_alias_in_recipients() {
        let store = make_test_store().await;
        let root = store
            .send_root(
                "agent@vp",
                &["agent@nexus/lead".to_string()],
                serde_json::json!({"category": "command", "text": "task"}),
            )
            .await
            .expect("send root");
        let reply = store
            .send_reply(
                "agent@nexus",
                &[],
                serde_json::json!({"category": "event", "text": "done"}),
                &root.id,
            )
            .await
            .expect("reply");
        assert!(
            !reply.to.contains(&"agent@nexus/lead".to_string())
                && !reply.to.contains(&"agent@nexus".to_string()),
            "送信者は alias 綴りでも to に残らない: {:?}",
            reply.to
        );
    }

    #[tokio::test]
    async fn unacked_commands_ignores_uncategorized() {
        let store = make_test_store().await;
        store
            .send_root(
                "agent@vp",
                &["agent@nexus".to_string()],
                body("no category"),
            )
            .await
            .expect("send");
        assert!(store.unacked_commands().await.expect("unacked").is_empty());
    }

    #[tokio::test]
    async fn pending_needs_user_returns_latest_and_clears_on_ack() {
        let store = make_test_store().await;
        let sub = "agent@vp/feat";

        store
            .send_root(
                sub,
                &["agent@vp".to_string()],
                serde_json::json!({"kind": "question", "category": "command", "text": "相談"}),
            )
            .await
            .expect("question send");
        assert!(
            store
                .pending_needs_user(sub)
                .await
                .expect("pending 0")
                .is_none(),
            "question は needs_user 判定に載らない"
        );

        let old = store
            .send_root(
                sub,
                &["agent@vp".to_string()],
                serde_json::json!({"kind": "needs_user", "category": "command", "text": "A or B?"}),
            )
            .await
            .expect("needs_user send 1");
        let newer = store
            .send_root(
                sub,
                &["agent@vp".to_string()],
                serde_json::json!({"kind": "needs_user", "category": "command", "text": "C も?"}),
            )
            .await
            .expect("needs_user send 2");

        let pending = store
            .pending_needs_user(sub)
            .await
            .expect("pending 1")
            .expect("Some");
        assert_eq!(pending.id, newer.id, "最新の未 ack needs_user が返る");

        store.ack(&newer.id, "agent@vp").await.expect("ack newer");
        let pending = store
            .pending_needs_user(sub)
            .await
            .expect("pending 2")
            .expect("Some");
        assert_eq!(pending.id, old.id, "残った未 ack needs_user が返る");

        store.ack(&old.id, "agent@vp").await.expect("ack old");
        assert!(
            store
                .pending_needs_user(sub)
                .await
                .expect("pending 3")
                .is_none()
        );
    }

    #[tokio::test]
    async fn pending_needs_user_scopes_by_sender() {
        let store = make_test_store().await;
        store
            .send_root(
                "agent@vp/other",
                &["agent@vp".to_string()],
                serde_json::json!({"kind": "needs_user", "category": "command", "text": "x"}),
            )
            .await
            .expect("send");
        assert!(
            store
                .pending_needs_user("agent@vp/feat")
                .await
                .expect("pending")
                .is_none(),
            "他 sub の needs_user は載らない"
        );
    }

    #[tokio::test]
    async fn non_at_alias_reply_ack_needs_user_and_leave_stay_consistent() {
        let store = make_test_store().await;

        let root = store
            .send_root(
                "agent@vantage-point",
                &[
                    "creo-memories/lane/lead".to_string(),
                    "creo-memories/lane/sub1".to_string(),
                ],
                serde_json::json!({"category": "command", "text": "check"}),
            )
            .await
            .expect("send root");
        let left_count = store
            .leave_all_threads("agent@creo-memories/sub1")
            .await
            .expect("leave sub1");
        assert_eq!(left_count, 1, "非 `@` 宛先の thread からも離脱できる");

        let pending = store.unacked_commands().await.expect("unacked 1");
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].1, vec!["agent@creo-memories".to_string()]);

        let _ = store.recv("agent@creo-memories").await.expect("recv root");
        let reply = store
            .send_reply(
                "agent@creo-memories",
                &[],
                serde_json::json!({"category": "event", "text": "done"}),
                &root.id,
            )
            .await
            .expect("send reply");
        assert_eq!(
            reply.to,
            vec!["agent@vantage-point".to_string()],
            "返信者自身の別名も離脱済 sub1 も除外され相手のみ残る"
        );
        assert!(
            store
                .fetch_unread("agent@creo-memories")
                .await
                .expect("self unread")
                .is_empty(),
            "返信者自身に自分の reply が未読配送されない"
        );

        assert!(
            store
                .ack(&root.id, "creo-memories/lane/lead")
                .await
                .expect("ack via alias")
        );
        assert!(
            !store
                .ack(&root.id, "agent@creo-memories")
                .await
                .expect("re-ack via canonical"),
            "別エイリアス経由の再 ack は冪等 false"
        );
        let acked_ids = store
            .acked_ids_for_agent("creo-memories", std::slice::from_ref(&root.id))
            .await
            .expect("acked_ids");
        assert_eq!(acked_ids, vec![root.id.clone()]);
        assert!(
            store
                .unacked_commands()
                .await
                .expect("unacked 2")
                .is_empty(),
            "lead の ack で command pending が解消される"
        );

        let nu = store
            .send_root(
                "creo-memories/lane/sub2",
                &["creo-memories/lane/lead".to_string()],
                serde_json::json!({"kind": "needs_user", "category": "command", "text": "help"}),
            )
            .await
            .expect("send needs_user");
        assert_eq!(
            store
                .pending_needs_user("agent@creo-memories/sub2")
                .await
                .expect("pending nu")
                .map(|m| m.id),
            Some(nu.id.clone())
        );
        store
            .ack(&nu.id, "agent@creo-memories")
            .await
            .expect("lead acks needs_user");
        assert!(
            store
                .pending_needs_user("agent@creo-memories/sub2")
                .await
                .expect("cleared nu")
                .is_none(),
            "canonical lead の ack で AwaitingUser が解消される"
        );

        assert_eq!(
            store
                .latest_msg_for_agent("agent@creo-memories/sub2")
                .await
                .expect("latest")
                .map(|m| m.id),
            Some(nu.id.clone())
        );
        let hist = store
            .history_for_agent("creo-memories", 10)
            .await
            .expect("history");
        assert_eq!(hist.len(), 3, "root + reply + needs_user の 3 件");

        let notifier = WireNotifier::new();
        let handle = notifier.handle("agent@creo-memories").await;
        let notified = handle.notified();
        tokio::pin!(notified);
        notifier.notify("creo-memories/lane/lead").await;
        tokio::time::timeout(std::time::Duration::from_millis(200), notified)
            .await
            .expect("alias 宛の notify で canonical 待機者が起床する");
    }

    #[test]
    fn canonicalize_query_agent_preserves_session_entids_and_handles_without_agent_prefix() {
        assert_eq!(
            WireMessage::canonicalize_query_agent("ses_1CXK2Q8WPAUUueD7jdRJCt"),
            "ses_1CXK2Q8WPAUUueD7jdRJCt"
        );
        assert_eq!(WireMessage::canonicalize_query_agent("agy@JCt"), "agy@JCt");
        assert_eq!(
            WireMessage::canonicalize_query_agent("agy@RJCt"),
            "agy@RJCt"
        );
        assert_eq!(
            WireMessage::canonicalize_query_agent("AGY@ses_1CXK2Q8WPAUUueD7jdRJCt"),
            "agy@1CXK2Q8WPAUUueD7jdRJCt"
        );
        // 既存の役割アドレスと裸 repo 名の正規化は不変
        assert_eq!(
            WireMessage::canonicalize_query_agent("vantage-point"),
            "agent@vantage-point"
        );
        assert_eq!(
            WireMessage::canonicalize_query_agent("agent@vantage-point/lane/lead"),
            "agent@vantage-point"
        );
    }
}
