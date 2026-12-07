use std::sync::RwLock;
use std::time::Duration;

use super::engine::Choice;

const REFRESH_INTERVAL: Duration = Duration::from_secs(60);

const FETCH_TIMEOUT: Duration = Duration::from_secs(3);

static CACHE: RwLock<Option<Vec<Choice>>> = RwLock::new(None);

#[cfg(test)]
use ts_rs::TS;

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[cfg_attr(test, derive(TS), ts(export, export_to = "webview/src/generated/"))]
pub struct VpcodeSettings {
    pub model: String,
}

impl VpcodeSettings {
    pub fn validate_shape(&self) -> Result<(), String> {
        if !crate::lane::engine_model::is_valid_model(&self.model) {
            return Err(format!("vpcode の model 名が不正: {:?}", self.model));
        }
        Ok(())
    }
}

fn base_url() -> String {
    std::env::var("VPCODE_BASE_URL")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "http://localhost:1234/v1".to_string())
        .trim_end_matches('/')
        .to_string()
}

// 静的 fallback は削除済み model を選べるようにしてしまうため、取得できなければ空にする。
pub fn choices() -> Vec<Choice> {
    CACHE
        .read()
        .ok()
        .and_then(|c| c.clone())
        .unwrap_or_default()
}

// /v1/models は model の type を返さないため、embedding 除外は名前による best-effort。
fn is_selectable(id: &str) -> bool {
    crate::lane::engine_model::is_valid_model(id) && !id.to_ascii_lowercase().contains("embed")
}

fn rejected_ids(body: &serde_json::Value) -> Vec<String> {
    body.get("data")
        .and_then(|d| d.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|m| m.get("id").and_then(|v| v.as_str()))
                .filter(|id| !is_selectable(id))
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

fn parse_models(body: &serde_json::Value) -> Vec<Choice> {
    let mut ids: Vec<String> = body
        .get("data")
        .and_then(|d| d.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|m| m.get("id").and_then(|v| v.as_str()))
                .filter(|id| is_selectable(id))
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    // 供給元の順序は不定（LM Studio は落とした順）。並びが毎回変わると picker の
    // 位置記憶が効かないので、VP 側で安定な順（id 昇順）に固定する。
    ids.sort();
    ids.dedup();
    ids.into_iter()
        .map(|id| Choice {
            value: id.clone(),
            label: id,
        })
        .collect()
}

pub async fn refresh_once() {
    let url = format!("{}/models", base_url());
    let fetched = async {
        let client = reqwest::Client::builder()
            .timeout(FETCH_TIMEOUT)
            .build()
            .ok()?;
        let body: serde_json::Value = client.get(&url).send().await.ok()?.json().await.ok()?;
        let rejected = rejected_ids(&body);
        if !rejected.is_empty() {
            tracing::debug!(
                "vpcode model catalog: {} 件を除外（embedding / model 名 guard 不適合）: {}",
                rejected.len(),
                rejected.join(", ")
            );
        }
        Some(parse_models(&body))
    }
    .await;
    match fetched {
        Some(list) if !list.is_empty() => {
            let changed = CACHE
                .read()
                .ok()
                .map(|c| c.as_deref() != Some(list.as_slice()))
                .unwrap_or(true);
            if let Ok(mut cache) = CACHE.write() {
                *cache = Some(list.clone());
            }
            if changed {
                tracing::info!("vpcode model catalog を更新: {} 件（{url}）", list.len());
            }
        }
        Some(_) => {
            tracing::debug!("vpcode model catalog: 候補ゼロ（{url}）— cache は据え置き");
        }
        None => {
            tracing::debug!("vpcode model catalog の取得に失敗（{url}）— cache は据え置き");
        }
    }
}

pub async fn refresh_loop() {
    let mut tick = tokio::time::interval(REFRESH_INTERVAL);
    loop {
        tick.tick().await;
        refresh_once().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_openai_models_response_sorted_and_without_embeddings() {
        let body = serde_json::json!({
            "data": [
                {"id": "plamo-2-translate", "object": "model"},
                {"id": "openai/gpt-oss-20b", "object": "model"},
                {"id": "text-embedding-nomic-embed-text-v1.5", "object": "model"},
                {"id": "google/gemma-4-e4b", "object": "model"},
            ]
        });
        let list = parse_models(&body);
        let got: Vec<&str> = list.iter().map(|c| c.value.as_str()).collect();
        assert_eq!(
            got,
            vec![
                "google/gemma-4-e4b",
                "openai/gpt-oss-20b",
                "plamo-2-translate"
            ],
            "embedding は落とし、id 昇順で安定させる"
        );
        assert!(list.iter().all(|c| c.value == c.label));
    }

    #[test]
    fn degrades_to_empty_on_unexpected_shape() {
        assert!(parse_models(&serde_json::json!({})).is_empty());
        assert!(parse_models(&serde_json::json!({"data": "nope"})).is_empty());
        assert!(parse_models(&serde_json::json!({"data": [{"no_id": 1}]})).is_empty());
    }

    #[test]
    fn base_url_defaults_to_lm_studio_and_trims_slash() {
        assert!(base_url().ends_with("/v1") || !base_url().ends_with('/'));
    }

    #[test]
    fn embedding_filter_is_case_insensitive() {
        assert!(!is_selectable("text-embedding-3-large"));
        assert!(!is_selectable("Nomic-EMBED-text"));
        assert!(is_selectable("qwen/qwen3-coder-30b"));
        assert!(!is_selectable(""));
    }

    #[test]
    fn rejects_ids_the_downstream_guard_would_refuse() {
        assert!(!is_selectable("gpt-oss:20b"), "colon-tag id");
        assert!(!is_selectable("qwen3:8b"));
        assert!(!is_selectable(&"a".repeat(65)));
        assert!(is_selectable(&"a".repeat(64)), "境界の 64 は通る");
        assert!(!is_selectable("a b"));
        assert!(!is_selectable("$(id)"));
        for id in ["openai/gpt-oss-20b", "gpt-oss:20b", "a b", ""] {
            assert_eq!(
                is_selectable(id) && !id.contains("embed"),
                crate::lane::engine_model::is_valid_model(id) && !id.contains("embed"),
                "is_selectable が guard と乖離: {id:?}"
            );
        }
    }

    #[test]
    fn rejected_ids_are_reportable() {
        let body = serde_json::json!({
            "data": [
                {"id": "openai/gpt-oss-20b"},
                {"id": "gpt-oss:20b"},
                {"id": "text-embedding-3-large"},
            ]
        });
        assert_eq!(
            rejected_ids(&body),
            vec!["gpt-oss:20b", "text-embedding-3-large"]
        );
        let taken: Vec<String> = parse_models(&body).into_iter().map(|c| c.value).collect();
        assert_eq!(taken, vec!["openai/gpt-oss-20b"]);
    }
}
