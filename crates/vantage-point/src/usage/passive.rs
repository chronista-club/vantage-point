use std::sync::{Arc, OnceLock, Weak};

use serde_json::Value;

use super::model::UsageEngine;
use super::parse;
use super::service::UsageService;

static SINK: OnceLock<Weak<UsageService>> = OnceLock::new();

pub fn install(service: &Arc<UsageService>) {
    let _ = SINK.set(Arc::downgrade(service));
}

fn sink() -> Option<Arc<UsageService>> {
    SINK.get().and_then(Weak::upgrade)
}

pub fn observe_claude_line(line: &str) {
    if !line.contains("rate_limit_event") {
        return;
    }
    let Some(service) = sink() else {
        return;
    };
    let Ok(event) = serde_json::from_str::<Value>(line) else {
        return;
    };
    let windows = parse::claude_rate_limit_windows(&event);
    if !windows.is_empty() {
        service.apply_partial(UsageEngine::Claude, windows, None);
    }
}

/// agy の契約は chat の session の応答にだけ載る。残枠には触らず、プラン名だけを足す。
pub fn observe_agy_session_meta(meta: &Value) {
    if let Some((plan, tier)) = parse::agy_tier_from_session_meta(meta)
        && let Some(service) = sink()
    {
        service.apply_plan(UsageEngine::Agy, plan, tier);
    }
}

pub fn observe_codex_notification(method: &str, params: &Value) {
    if method != "account/rateLimits/updated" {
        return;
    }
    let Some(service) = sink() else {
        return;
    };
    if let Some((windows, plan)) = parse::codex_rate_limits_update(params) {
        service.apply_partial(UsageEngine::Codex, windows, plan);
    }
}
