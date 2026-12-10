//! Editor Link の Controller peer（creo-inspector、`/link` に `role: "controller"` で来る相手）。
//! 型は creo-ui `editor-host/src/link.ts` の `LinkControllerInbound` / `LinkControllerOutbound` に合わせる。
//!
//! lock の順序: `lane_registry` → `daemon_cap` の async `RwLock` を 1 本ずつ読み終えてから、hub（sync `Mutex`）の
//! 写しを取る。両者を同時に握る経路は無い。

use serde::Deserialize;
use serde_json::{Value, json};

use crate::daemon::link::{HubView, Outbound};
use crate::daemon::server::DaemonState;
use crate::repo::lane::{LaneAddress, LaneInfo, LaneState, parse_address};

/// `hub_state.hub` の名札
pub(crate) const HUB_NAME: &str = "vp-daemon";
/// review を wire に載せるときの送り主
pub(crate) const REVIEW_FROM: &str = "creo-inspector@link";
pub(crate) const REVIEW_TOPIC: &str = "editor-link-review";

/// creo-ui `LinkControllerInbound`（hello は handshake で読み終えているので、2 通目以降は無視する）。
#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(tag = "t", rename_all = "snake_case")]
pub(crate) enum ControllerInbound {
    Hello {},
    Get,
    Focus {
        surface: String,
    },
    SurfaceCmd {
        #[serde(default)]
        surface: String,
        cmd: Outbound,
    },
    Review(ReviewRequest),
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ReviewRequest {
    #[serde(default)]
    pub(crate) surface: String,
    #[serde(default)]
    pub(crate) app: String,
    #[serde(default)]
    pub(crate) target_lane: Option<String>,
    #[serde(default)]
    pub(crate) note: String,
    #[serde(default)]
    pub(crate) selection: Option<Value>,
    #[serde(default)]
    pub(crate) changes: Vec<ReviewChange>,
}

/// creo-ui `LinkReviewChange`
#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ReviewChange {
    pub(crate) id: String,
    #[serde(default)]
    pub(crate) label: String,
    #[serde(default)]
    pub(crate) css_var: Option<String>,
    #[serde(default)]
    pub(crate) initial: Value,
    #[serde(default)]
    pub(crate) value: Value,
}

/// controller の 1 通に対する返し。`HubState` は送り手（WS の持ち主）が組み立てて送る。
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Reply {
    HubState,
    Send(Value),
}

/// lane registry の写し。`raw` は wire 配送（lane の起床判定）にそのまま渡す。
pub(crate) struct LaneView {
    pub(crate) raw: Vec<(String, LaneInfo)>,
    /// 稼働中の lane。repo 名 → root 優先 → 作成順、address の重複なし
    pub(crate) running: Vec<LaneAddress>,
    /// `daemon_cap` に記録された各 repo の active lane（稼働しているとは限らない）
    pub(crate) recorded: Vec<LaneAddress>,
}

impl LaneView {
    pub(crate) async fn collect(state: &DaemonState) -> Self {
        let raw: Vec<(String, LaneInfo)> = match state.lane_registry.as_ref() {
            Some(reg) => reg
                .read()
                .await
                .iter()
                .flat_map(|(k, v)| v.iter().map(move |l| (k.clone(), l.clone())))
                .collect(),
            None => Vec::new(),
        };
        let recorded = match state.daemon_cap.as_ref() {
            Some(cap) => cap
                .read()
                .await
                .active_lane_addresses()
                .await
                .iter()
                .filter_map(|a| parse_address(a))
                .collect(),
            None => Vec::new(),
        };
        let running = running_lanes(&raw);
        Self {
            raw,
            running,
            recorded,
        }
    }

    pub(crate) fn wire_addresses(&self) -> Vec<String> {
        self.running
            .iter()
            .map(LaneAddress::wire_agent_address)
            .collect()
    }
}

pub(crate) fn running_lanes(raw: &[(String, LaneInfo)]) -> Vec<LaneAddress> {
    let mut running: Vec<&LaneInfo> = raw
        .iter()
        .map(|(_, l)| l)
        .filter(|l| l.state == LaneState::Running)
        .collect();
    running.sort_by(|a, b| {
        (&a.address.repo, !a.address.is_root(), &a.created_at).cmp(&(
            &b.address.repo,
            !b.address.is_root(),
            &b.created_at,
        ))
    });
    let mut out: Vec<LaneAddress> = Vec::with_capacity(running.len());
    for lane in running {
        if !out
            .iter()
            .any(|a| a.wire_agent_address() == lane.address.wire_agent_address())
        {
            out.push(lane.address.clone());
        }
    }
    out
}

/// 面の名札を repo 名に寄せる形（小文字、空白の連なりは `-`）。`Vantage Point` → `vantage-point`。
fn normalize_label(label: &str) -> String {
    label
        .split_whitespace()
        .collect::<Vec<_>>()
        .join("-")
        .to_ascii_lowercase()
}

/// `label == repo`、または `repo` の直後が英数字でない prefix（`creo-ui-site` → `creo-ui`、`vp-app#0` は別名）。
fn label_matches(label: &str, repo: &str) -> bool {
    label == repo
        || label
            .strip_prefix(repo)
            .and_then(|rest| rest.chars().next())
            .is_some_and(|c| !c.is_ascii_alphanumeric())
}

/// vp-app の面は名札 `Vantage Point` / id `vp-app#<n>`。後者は repo 名と字面が違うので別名で寄せる。
const VP_APP_ALIAS: (&str, &str) = ("vp-app", "vantage-point");

/// 稼働 repo の中から面に対応するものを探す。名札（`app`）を先に、無ければ surface id。最長一致。
fn match_repo<'a>(app: &str, surface: &str, running: &'a [LaneAddress]) -> Option<&'a str> {
    for label in [app, surface] {
        let mut label = normalize_label(label);
        if label_matches(&label, VP_APP_ALIAS.0) {
            label = VP_APP_ALIAS.1.to_string();
        }
        if label.is_empty() {
            continue;
        }
        let best = running
            .iter()
            .map(|a| a.repo.as_str())
            .filter(|repo| label_matches(&label, &repo.to_ascii_lowercase()))
            .max_by_key(|repo| repo.len());
        if best.is_some() {
            return best;
        }
    }
    None
}

/// `activeLane` の解決。`active` = active surface の `(app, surface)`。
/// 1) 面に対応する稼働 repo があれば、その repo の記録 active lane（稼働中のとき）→ root lane → 最初の稼働 lane
/// 2) 無ければ記録 active lane のうち稼働中の最初 → 稼働 lane の先頭 → `None`
pub(crate) fn resolve_active_lane(
    active: Option<(&str, &str)>,
    running: &[LaneAddress],
    recorded: &[LaneAddress],
) -> Option<String> {
    let is_running = |a: &&LaneAddress| running.contains(a);
    if let Some((app, surface)) = active
        && let Some(repo) = match_repo(app, surface, running)
    {
        let pick = recorded
            .iter()
            .filter(is_running)
            .find(|a| a.repo == repo)
            .or_else(|| running.iter().find(|a| a.repo == repo && a.is_root()))
            .or_else(|| running.iter().find(|a| a.repo == repo));
        if let Some(addr) = pick {
            return Some(addr.wire_agent_address());
        }
    }
    recorded
        .iter()
        .find(is_running)
        .or_else(|| running.first())
        .map(LaneAddress::wire_agent_address)
}

/// `targetLane` を wire の宛先に。`agent@...` はそのまま、`<repo>/lane/<name>` 等は lane address として、
/// それ以外は repo 名として `agent@<repo>`。空なら `None`（= activeLane へ）。
pub(crate) fn normalize_target_lane(raw: &str) -> Option<String> {
    let t = raw.trim();
    if t.is_empty() {
        None
    } else if t.contains('@') {
        Some(t.to_string())
    } else if let Some(addr) = parse_address(t) {
        Some(addr.wire_agent_address())
    } else {
        Some(format!("agent@{t}"))
    }
}

/// hub の写しと lane から `activeLane` を出す（`hub_state` と review の宛先 fallback で同じ答えにする）。
pub(crate) fn active_lane(view: &HubView, lanes: &LaneView) -> Option<String> {
    let active = view
        .active
        .as_deref()
        .and_then(|id| view.surfaces.iter().find(|s| s.surface == id))
        .map(|s| (s.app.as_str(), s.surface.as_str()));
    resolve_active_lane(active, &lanes.running, &lanes.recorded)
}

/// creo-ui `LinkControllerOutbound` の `hub_state`。`view` は呼び手が取る（未送 event の回収と同じ lock で取るため）。
pub(crate) fn hub_state_value(view: HubView, lanes: &LaneView) -> Value {
    let active_lane = active_lane(&view, lanes);
    json!({
        "t": "hub_state",
        "hub": HUB_NAME,
        "activeSurface": view.active,
        "surfaces": view.surfaces,
        "lanes": lanes.wire_addresses(),
        "activeLane": active_lane,
    })
}

/// controller の 1 通を処理する。形の合わないものは捨てる（WS は切らない）。
pub(crate) async fn handle_command(
    state: &DaemonState,
    controller: &str,
    text: &str,
) -> Option<Reply> {
    let raw: Value = match serde_json::from_str(text) {
        Ok(v) => v,
        Err(_) => {
            tracing::debug!(
                "Editor Link: controller {controller} から JSON でない message を捨てた"
            );
            return None;
        }
    };
    let msg: ControllerInbound = match serde_json::from_value(raw.clone()) {
        Ok(m) => m,
        // 知っている命令の形違いは黙って捨てない: review は ack を待たれているので ok:false、操作系は hub_state で同期し直す
        Err(e) => {
            return match raw.get("t").and_then(Value::as_str) {
                Some("review") => Some(Reply::Send(review_nack(format!("invalid review: {e}")))),
                Some(t @ ("surface_cmd" | "focus")) => {
                    tracing::warn!(
                        "Editor Link: controller {controller} の {t} の形が合わない: {e}"
                    );
                    Some(Reply::HubState)
                }
                _ => {
                    tracing::debug!(
                        "Editor Link: controller {controller} の形の合わない message を捨てた: {e}"
                    );
                    None
                }
            };
        }
    };
    match msg {
        ControllerInbound::Hello {} => None,
        ControllerInbound::Get => Some(Reply::HubState),
        // 成功時は state_seq が進み、全 controller に hub_state が届く
        ControllerInbound::Focus { surface } => match state.link.focus(&surface) {
            Ok(_) => None,
            Err(e) => {
                tracing::warn!("Editor Link: controller {controller} の focus を適用できない: {e}");
                Some(Reply::HubState)
            }
        },
        ControllerInbound::SurfaceCmd { surface, cmd } => {
            match state.link.surface_cmd(Some(surface.as_str()), cmd) {
                Ok(_) => None,
                Err(e) => {
                    tracing::warn!(
                        "Editor Link: controller {controller} の surface_cmd を適用できない: {e}"
                    );
                    Some(Reply::HubState)
                }
            }
        }
        ControllerInbound::Review(req) => Some(Reply::Send(relay_review(state, &raw, &req).await)),
    }
}

fn review_nack(error: impl Into<String>) -> Value {
    json!({ "t": "review_ack", "ok": false, "error": error.into() })
}

/// review を対象 lane への wire（`command` / `request`）にする。返り値は controller への `review_ack`。
pub(crate) async fn relay_review(state: &DaemonState, raw: &Value, req: &ReviewRequest) -> Value {
    if req.changes.is_empty() && req.note.trim().is_empty() {
        return review_nack("review has neither note nor changes");
    }
    let lanes = LaneView::collect(state).await;
    let target = match req.target_lane.as_deref().and_then(normalize_target_lane) {
        Some(t) => t,
        None => match active_lane(&state.link.hub_view(), &lanes) {
            Some(t) => t,
            None => return review_nack("no target lane available"),
        },
    };
    let (Some(store), Some(notifier), Some(delivery)) = (
        state.wiremsg_store.as_ref(),
        state.wire_notifier.as_ref(),
        state.delivery_notify.as_deref(),
    ) else {
        return review_nack("wire store unavailable");
    };
    let mut review = serde_json::Map::new();
    for key in ["surface", "app", "note", "selection", "changes"] {
        if let Some(v) = raw.get(key) {
            review.insert(key.to_string(), v.clone());
        }
    }
    let payload = json!({
        "from": REVIEW_FROM,
        "to": [target],
        "body": {
            "category": "command",
            "kind": "request",
            "topic": REVIEW_TOPIC,
            "message": review_markdown(req),
            "review": review,
        },
    });
    let repos = crate::daemon::server::collect_wire_repos(&payload);
    match crate::daemon::wire_ops::dispatch_wire_with_lanes(
        store,
        notifier,
        delivery,
        Some(&lanes.raw),
        "send",
        payload,
    )
    .await
    {
        Ok(resp) => {
            crate::daemon::server::notify_lane_change_for_repos(state, &repos).await;
            let mut ack = json!({ "t": "review_ack", "ok": true, "deliveredTo": target });
            // link.ts は `messageId?: string`。取れないときに null を載せない
            if let Some(id) = resp.get("id").and_then(Value::as_str) {
                ack["messageId"] = json!(id);
            }
            ack
        }
        Err(e) => {
            tracing::warn!("Editor Link: review の wire 配送に失敗 to={target}: {e}");
            review_nack(e)
        }
    }
}

/// 表のセルに入れる形（`|` と改行が表を壊さないように）。
fn cell(text: &str) -> String {
    text.replace('|', "\\|").replace(['\r', '\n'], " ")
}

/// 文字列はそのまま、それ以外は JSON で。
fn value_text(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => "—".to_string(),
        other => other.to_string(),
    }
}

/// 受け取った agent がそのまま token / CSS に反映できる Markdown。
pub(crate) fn review_markdown(req: &ReviewRequest) -> String {
    let mut md = String::new();
    let app = if req.app.trim().is_empty() {
        "(unknown app)"
    } else {
        req.app.trim()
    };
    md.push_str(&format!("## Editor Link review — {app}\n\n"));
    md.push_str(&format!("- **App**: {app}\n"));
    if !req.surface.trim().is_empty() {
        md.push_str(&format!("- **Surface**: `{}`\n", req.surface.trim()));
    }
    match req.selection.as_ref().filter(|s| !s.is_null()) {
        Some(sel) => {
            let target = sel.get("targetId").and_then(Value::as_str);
            let component = sel.get("componentId").and_then(Value::as_str);
            match (component, target) {
                (Some(c), Some(t)) => {
                    md.push_str(&format!("- **Component**: `{c}`（target `{t}`）\n"));
                }
                (Some(c), None) => md.push_str(&format!("- **Component**: `{c}`\n")),
                (None, Some(t)) => md.push_str(&format!("- **Selection**: `{t}`\n")),
                (None, None) => {}
            }
            let fields: Vec<String> = sel
                .get("fieldIds")
                .and_then(Value::as_array)
                .map(|ids| {
                    ids.iter()
                        .filter_map(Value::as_str)
                        .map(|id| format!("`{id}`"))
                        .collect()
                })
                .unwrap_or_default();
            if !fields.is_empty() {
                md.push_str(&format!(
                    "- **Fields in selection**: {}\n",
                    fields.join(", ")
                ));
            }
        }
        None => md.push_str("- **Selection**: なし\n"),
    }
    if !req.note.trim().is_empty() {
        md.push_str("\n### Note\n\n");
        for line in req.note.trim().lines() {
            md.push_str(&format!("> {line}\n"));
        }
    }
    md.push_str("\n### Changes\n\n");
    if req.changes.is_empty() {
        md.push_str("（値の変更なし）\n");
    } else {
        md.push_str("| id | label | cssVar | initial → value |\n|---|---|---|---|\n");
        for c in &req.changes {
            let css = c
                .css_var
                .as_deref()
                .filter(|v| !v.is_empty())
                .map(|v| format!("`{}`", cell(v)))
                .unwrap_or_else(|| "—".to_string());
            md.push_str(&format!(
                "| `{}` | {} | {} | {} → {} |\n",
                cell(&c.id),
                cell(&c.label),
                css,
                cell(&value_text(&c.initial)),
                cell(&value_text(&c.value)),
            ));
        }
    }
    md.push_str(
        "\n_Creo Inspector から Editor Link（`/link`）経由。`value` を token / CSS の source に反映してください。_\n",
    );
    md
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lane(repo: &str, name: &str, state: LaneState, created_at: &str) -> (String, LaneInfo) {
        let info: LaneInfo = serde_json::from_value(json!({
            "address": {"repo": repo, "name": name},
            "state": state,
            "agent": "claude",
            "created_at": created_at,
            "cwd": format!("/repos/{repo}"),
        }))
        .expect("lane info");
        (format!("/repos/{repo}"), info)
    }

    #[test]
    fn running_lanes_orders_by_repo_then_root_then_creation_and_skips_non_running() {
        let raw = vec![
            lane(
                "vantage-point",
                "zeta",
                LaneState::Running,
                "2026-12-01T00:00:00Z",
            ),
            lane(
                "vantage-point",
                "alpha",
                LaneState::Running,
                "2026-12-02T00:00:00Z",
            ),
            lane(
                "vantage-point",
                "lead",
                LaneState::Running,
                "2026-12-03T00:00:00Z",
            ),
            lane(
                "creo-ui",
                "lead",
                LaneState::Running,
                "2026-12-05T00:00:00Z",
            ),
            lane(
                "creo-ui",
                "dead-one",
                LaneState::Dead,
                "2026-12-01T00:00:00Z",
            ),
            lane(
                "creo-ui",
                "spawning",
                LaneState::Spawning,
                "2026-12-01T00:00:00Z",
            ),
            lane(
                "creo-ui",
                "lead",
                LaneState::Running,
                "2026-12-06T00:00:00Z",
            ),
        ];
        let got: Vec<String> = running_lanes(&raw)
            .iter()
            .map(LaneAddress::wire_agent_address)
            .collect();
        assert_eq!(
            got,
            vec![
                "agent@creo-ui",
                "agent@vantage-point",
                "agent@vantage-point/zeta",
                "agent@vantage-point/alpha",
            ],
            "repo 名順 → root 先頭 → 作成順、重複と稼働外は落とす"
        );
    }

    fn running() -> Vec<LaneAddress> {
        vec![
            LaneAddress::root("creo-ui"),
            LaneAddress::sub("creo-ui", "tokens"),
            LaneAddress::root("vantage-point"),
            LaneAddress::sub("vantage-point", "link-controller-peer"),
        ]
    }

    #[test]
    fn active_lane_follows_the_active_surface_repo() {
        let running = running();
        assert_eq!(
            resolve_active_lane(Some(("creo-ui", "tab-1")), &running, &[]).as_deref(),
            Some("agent@creo-ui"),
            "名札 = repo 名 → root lane"
        );
        assert_eq!(
            resolve_active_lane(Some(("Docs", "creo-ui-site")), &running, &[]).as_deref(),
            Some("agent@creo-ui"),
            "名札が外れても surface id の prefix で拾う"
        );
        assert_eq!(
            resolve_active_lane(Some(("Vantage Point", "vp-app#0")), &running, &[]).as_deref(),
            Some("agent@vantage-point"),
            "Vantage Point → vantage-point"
        );
        assert_eq!(
            resolve_active_lane(Some(("Editor", "vp-app#1")), &running, &[]).as_deref(),
            Some("agent@vantage-point"),
            "vp-app は vantage-point の別名"
        );
        let recorded = vec![
            LaneAddress::sub("vantage-point", "gone"),
            LaneAddress::sub("creo-ui", "tokens"),
        ];
        assert_eq!(
            resolve_active_lane(Some(("creo-ui", "tab-1")), &running, &recorded).as_deref(),
            Some("agent@creo-ui/tokens"),
            "その repo の記録 active lane が稼働中なら優先"
        );
        assert_eq!(
            resolve_active_lane(Some(("Vantage Point", "vp-app#0")), &running, &recorded)
                .as_deref(),
            Some("agent@vantage-point"),
            "記録が稼働していなければ root"
        );
    }

    #[test]
    fn active_lane_falls_back_to_recorded_then_first_running_then_none() {
        let running = running();
        let recorded = vec![
            LaneAddress::sub("vantage-point", "gone"),
            LaneAddress::sub("vantage-point", "link-controller-peer"),
        ];
        assert_eq!(
            resolve_active_lane(Some(("figma", "f-1")), &running, &recorded).as_deref(),
            Some("agent@vantage-point/link-controller-peer"),
            "面に対応する repo が無ければ稼働中の記録 active lane"
        );
        assert_eq!(
            resolve_active_lane(None, &running, &[]).as_deref(),
            Some("agent@creo-ui"),
            "記録も無ければ稼働 lane の先頭"
        );
        assert_eq!(resolve_active_lane(None, &[], &recorded), None);
        assert_eq!(
            resolve_active_lane(
                Some(("creo-uix", "s")),
                &[LaneAddress::root("creo-ui")],
                &[]
            )
            .as_deref(),
            Some("agent@creo-ui"),
            "区切りの無い prefix（creo-uix）は repo に寄せず fallback で先頭"
        );
    }

    #[test]
    fn match_repo_prefers_the_longest_repo_name() {
        let running = vec![LaneAddress::root("creo"), LaneAddress::root("creo-ui")];
        assert_eq!(match_repo("x", "creo-ui-site", &running), Some("creo-ui"));
        assert_eq!(match_repo("creo", "s", &running), Some("creo"));
        assert_eq!(match_repo("", "", &running), None);
    }

    #[test]
    fn target_lane_normalizes_repo_names_and_lane_addresses() {
        assert_eq!(normalize_target_lane("  "), None);
        assert_eq!(
            normalize_target_lane(" agent@creo-ui ").as_deref(),
            Some("agent@creo-ui")
        );
        assert_eq!(
            normalize_target_lane("creo-ui").as_deref(),
            Some("agent@creo-ui")
        );
        assert_eq!(
            normalize_target_lane("vantage-point/lane/link-controller-peer").as_deref(),
            Some("agent@vantage-point/link-controller-peer")
        );
        assert_eq!(
            normalize_target_lane("vantage-point/lane/lead").as_deref(),
            Some("agent@vantage-point"),
            "root lane は lane 部を持たない"
        );
    }

    #[test]
    fn controller_inbound_parses_link_ts_shapes() {
        let parse = |v: Value| serde_json::from_value::<ControllerInbound>(v);
        assert_eq!(
            parse(
                json!({"t": "hello", "v": 1, "role": "controller", "app": "Creo Inspector",
                         "controller": "creo-inspector#1"})
            )
            .expect("hello"),
            ControllerInbound::Hello {}
        );
        assert_eq!(
            parse(json!({"t": "get"})).expect("get"),
            ControllerInbound::Get
        );
        assert_eq!(
            parse(json!({"t": "focus", "surface": "vp-app#0"})).expect("focus"),
            ControllerInbound::Focus {
                surface: "vp-app#0".into()
            }
        );
        assert_eq!(
            parse(json!({"t": "surface_cmd", "surface": "", "cmd": {"t": "select_node", "id": "card-0"}}))
                .expect("surface_cmd"),
            ControllerInbound::SurfaceCmd {
                surface: String::new(),
                cmd: Outbound::SelectNode { id: "card-0".into() }
            }
        );
        assert_eq!(
            parse(json!({"t": "surface_cmd", "surface": "s", "cmd": {"t": "reset"}}))
                .expect("reset without id"),
            ControllerInbound::SurfaceCmd {
                surface: "s".into(),
                cmd: Outbound::Reset { id: None }
            }
        );
        match parse(json!({"t": "review", "surface": "creo-ui-site", "app": "creo-ui",
                           "targetLane": "agent@creo-ui", "note": "n",
                           "selection": {"targetId": "Card", "fieldIds": []},
                           "changes": [{"id": "comp.card.pad", "label": "pad", "cssVar": "--_card__pad",
                                        "initial": 16, "value": 20}]}))
        .expect("review")
        {
            ControllerInbound::Review(r) => {
                assert_eq!(r.target_lane.as_deref(), Some("agent@creo-ui"));
                assert_eq!(r.changes[0].css_var.as_deref(), Some("--_card__pad"));
                assert_eq!(r.changes[0].value, json!(20));
            }
            other => panic!("unexpected {other:?}"),
        }
        assert!(
            parse(json!({"t": "surface_cmd", "surface": "s", "cmd": {"t": "explode"}})).is_err()
        );
        assert!(parse(json!({"t": "nope"})).is_err());
    }

    #[tokio::test]
    async fn malformed_known_commands_resync_or_nack_instead_of_vanishing() {
        let state = crate::daemon::server::build_test_daemon_state().await;
        let run = |v: Value| {
            let state = state.clone();
            async move { handle_command(&state, "c#1", &v.to_string()).await }
        };
        assert_eq!(
            run(json!({"t": "surface_cmd", "surface": "s", "cmd": {"t": "reset", "id": null}}))
                .await,
            Some(Reply::HubState),
            "reset の id:null は全件 reset にせず、hub_state で同期し直す"
        );
        assert_eq!(run(json!({"t": "focus"})).await, Some(Reply::HubState));
        match run(json!({"t": "review", "changes": [{"label": "no id"}]})).await {
            Some(Reply::Send(ack)) => {
                assert_eq!(ack["t"], json!("review_ack"));
                assert_eq!(ack["ok"], json!(false));
                assert!(
                    ack["error"]
                        .as_str()
                        .unwrap_or_default()
                        .starts_with("invalid review")
                );
            }
            other => panic!("unexpected {other:?}"),
        }
        assert_eq!(run(json!({"t": "nope"})).await, None);
        assert_eq!(run(json!({"t": "get"})).await, Some(Reply::HubState));
        assert_eq!(
            run(json!({"t": "surface_cmd", "surface": "", "cmd": {"t": "get"}})).await,
            Some(Reply::HubState),
            "面が無いときも切らず同期し直す"
        );
        assert_eq!(
            run(json!({"t": "review", "note": " ", "changes": []})).await,
            Some(Reply::Send(json!({"t": "review_ack", "ok": false,
                                    "error": "review has neither note nor changes"})))
        );
    }

    #[test]
    fn review_markdown_lists_context_note_and_a_change_table() {
        let req = ReviewRequest {
            surface: "creo-ui-site".into(),
            app: "creo-ui".into(),
            target_lane: None,
            note: "Card の余白と角丸を\nこの値に合わせて".into(),
            selection: Some(json!({"targetId": "Card", "componentId": "card",
                                   "fieldIds": ["comp.card.pad", "comp.card.radius"]})),
            changes: vec![
                ReviewChange {
                    id: "comp.card.pad".into(),
                    label: "pad".into(),
                    css_var: Some("--_card__pad".into()),
                    initial: json!(16),
                    value: json!(20),
                },
                ReviewChange {
                    id: "theme.brand".into(),
                    label: "a|b".into(),
                    css_var: None,
                    initial: json!("#000"),
                    value: json!("#FF4A2D"),
                },
            ],
        };
        let md = review_markdown(&req);
        assert!(md.contains("## Editor Link review — creo-ui"), "{md}");
        assert!(md.contains("- **Surface**: `creo-ui-site`"), "{md}");
        assert!(
            md.contains("- **Component**: `card`（target `Card`）"),
            "{md}"
        );
        assert!(
            md.contains("- **Fields in selection**: `comp.card.pad`, `comp.card.radius`"),
            "{md}"
        );
        assert!(
            md.contains("> Card の余白と角丸を\n> この値に合わせて"),
            "{md}"
        );
        assert!(
            md.contains("| id | label | cssVar | initial → value |"),
            "{md}"
        );
        assert!(
            md.contains("| `comp.card.pad` | pad | `--_card__pad` | 16 → 20 |"),
            "{md}"
        );
        assert!(
            md.contains("| `theme.brand` | a\\|b | — | #000 → #FF4A2D |"),
            "| はセルを壊さない: {md}"
        );
    }
}
