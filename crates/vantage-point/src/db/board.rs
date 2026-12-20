//! cursor は capacity で trim した後の列から決める。先に決めると evict 済みの item を指しうる。

use anyhow::Result;

use super::VpDb;

impl VpDb {
    #[allow(clippy::too_many_arguments)]
    pub async fn upsert_board_state(
        &self,
        repo_path: &str,
        lane_name: Option<&str>,
        pane_id: &str,
        content_type: &str,
        content: &str,
        title: Option<&str>,
        stack: Option<&serde_json::Value>,
        ui_state: Option<&serde_json::Value>,
    ) -> Result<()> {
        let lane_sentinel = lane_name.unwrap_or("");
        self.db
            .query(
                "INSERT INTO pane_contents {
                    repo_path: $repo_path,
                    pane_id: $pane_id,
                    lane_name: $lane_name,
                    content_type: $content_type,
                    content: $content,
                    title: $title,
                    stack: $stack,
                    ui_state: $ui_state,
                    updated_at: time::now()
                } ON DUPLICATE KEY UPDATE
                    content_type = $input.content_type,
                    content = $input.content,
                    title = $input.title,
                    stack = $input.stack,
                    ui_state = $input.ui_state,
                    updated_at = time::now()",
            )
            .bind(("repo_path", repo_path.to_string()))
            .bind(("pane_id", pane_id.to_string()))
            .bind(("lane_name", lane_sentinel.to_string()))
            .bind(("content_type", content_type.to_string()))
            .bind(("content", content.to_string()))
            .bind(("title", title.map(|s| s.to_string())))
            .bind(("stack", stack.cloned()))
            .bind(("ui_state", ui_state.cloned()))
            .await
            .map_err(|e| anyhow::anyhow!("board_state upsert 失敗: {}", e))?
            .check()
            .map_err(|e| anyhow::anyhow!("board_state upsert エラー: {}", e))?;
        Ok(())
    }

    pub async fn load_board_state(
        &self,
        repo_path: &str,
        lane_name: Option<&str>,
        pane_id: &str,
    ) -> Result<Option<serde_json::Value>> {
        let lane_sentinel = lane_name.unwrap_or("");
        let mut result = self
            .db
            .query(
                "SELECT * FROM pane_contents
                 WHERE repo_path = $path
                   AND pane_id = $pane_id
                   AND lane_name = $lane
                 LIMIT 1",
            )
            .bind(("path", repo_path.to_string()))
            .bind(("pane_id", pane_id.to_string()))
            .bind(("lane", lane_sentinel.to_string()))
            .await
            .map_err(|e| anyhow::anyhow!("board_state load 失敗: {}", e))?;
        let mut records: Vec<serde_json::Value> = result.take(0)?;
        Ok(records.pop())
    }

    // SQL 内で atomic に更新し、連続 show による read-modify-write の競合を避ける。
    pub async fn append_board_item(
        &self,
        repo_path: &str,
        scope: &str,
        lane_name: &str,
        pane_id: &str,
        item: &serde_json::Value,
        capacity: usize,
    ) -> Result<()> {
        let item_id = item
            .get("id")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string();
        let content = item
            .get("content")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string();
        let content_type = item
            .get("contentType")
            .and_then(|v| v.as_str())
            .unwrap_or("markdown")
            .to_string();
        let title = item
            .get("title")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());
        self.db
            .query(
                "INSERT INTO pane_contents {
                    repo_path: $repo_path,
                    scope: $scope,
                    lane_name: $lane_name,
                    pane_id: $pane_id,
                    content_type: $content_type,
                    content: $content,
                    title: $title,
                    stack: { items: [$item], cursor: $item_id },
                    updated_at: time::now()
                } ON DUPLICATE KEY UPDATE
                    stack = {
                        items: array::slice(array::prepend(stack.items ?? [], $item), 0, $cap),
                        -- cursor 据え置き（scrollback）は 3 条件を全て満たすときだけ: (1) NONE でない
                        -- (2) 旧 head でない（head を見ていたら follow）(3) capacity trim 後も生き残る。
                        -- (3) が無いと、最古 item を pin した状態で show が来ると cursor が指す item が
                        -- evict されて孤児化し主画面が無言で空白化する（team-b review, doc 52 §5「流されない」に反する）。
                        cursor: IF stack.cursor IS NOT NONE
                            AND stack.cursor != (stack.items ?? [])[0].id
                            AND stack.cursor IN array::slice(array::prepend(stack.items ?? [], $item), 0, $cap).id
                            THEN stack.cursor ELSE $item_id END
                    },
                    content_type = $input.content_type,
                    content = $input.content,
                    title = $input.title,
                    updated_at = time::now()",
            )
            .bind(("repo_path", repo_path.to_string()))
            .bind(("scope", scope.to_string()))
            .bind(("lane_name", lane_name.to_string()))
            .bind(("pane_id", pane_id.to_string()))
            .bind(("content_type", content_type))
            .bind(("content", content))
            .bind(("title", title))
            .bind(("item", item.clone()))
            .bind(("item_id", item_id))
            .bind(("cap", capacity as i64))
            .await
            .map_err(|e| anyhow::anyhow!("board append 失敗: {}", e))?
            .check()
            .map_err(|e| anyhow::anyhow!("board append エラー: {}", e))?;
        Ok(())
    }

    pub async fn delete_board_item(
        &self,
        repo_path: &str,
        scope: &str,
        lane_name: &str,
        pane_id: &str,
        item_id: &str,
    ) -> Result<()> {
        self.db
            .query(
                "UPDATE pane_contents SET
                    stack.cursor = IF stack.cursor = $item_id
                        THEN array::filter(stack.items ?? [], |$it| $it.id != $item_id)[0].id
                        ELSE stack.cursor END,
                    stack.items = array::filter(stack.items ?? [], |$it| $it.id != $item_id),
                    updated_at = time::now()
                 WHERE repo_path = $path AND scope = $scope
                   AND lane_name = $lane AND pane_id = $pane_id",
            )
            .bind(("path", repo_path.to_string()))
            .bind(("scope", scope.to_string()))
            .bind(("lane", lane_name.to_string()))
            .bind(("pane_id", pane_id.to_string()))
            .bind(("item_id", item_id.to_string()))
            .await
            .map_err(|e| anyhow::anyhow!("board delete 失敗: {}", e))?
            .check()
            .map_err(|e| anyhow::anyhow!("board delete エラー: {}", e))?;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn update_board_item(
        &self,
        repo_path: &str,
        scope: &str,
        lane_name: &str,
        pane_id: &str,
        item_id: &str,
        content: &str,
        content_type: &str,
    ) -> Result<()> {
        self.db
            .query(
                "UPDATE pane_contents SET
                    stack.items = array::map(stack.items ?? [], |$it|
                        IF $it.id = $item_id
                        THEN {
                            id: $it.id,
                            content: $content,
                            contentType: $content_type,
                            title: $it.title,
                            createdAt: $it.createdAt,
                            updatedAt: $updated_at,
                            sourcePath: $it.sourcePath,
                            -- item を列挙で組み直すので、Creorize の参照と同期状態もここで運ぶ（書かないと落ちる）
                            memoryId: $it.memoryId,
                            memorySyncError: $it.memorySyncError
                        }
                        ELSE $it END),
                    content = IF stack.cursor = $item_id THEN $content ELSE content END,
                    content_type = IF stack.cursor = $item_id THEN $content_type ELSE content_type END,
                    updated_at = time::now()
                 WHERE repo_path = $path AND scope = $scope
                   AND lane_name = $lane AND pane_id = $pane_id",
            )
            .bind(("path", repo_path.to_string()))
            .bind(("scope", scope.to_string()))
            .bind(("lane", lane_name.to_string()))
            .bind(("pane_id", pane_id.to_string()))
            .bind(("item_id", item_id.to_string()))
            .bind(("content", content.to_string()))
            .bind(("content_type", content_type.to_string()))
            .bind(("updated_at", chrono::Utc::now().to_rfc3339()))
            .await
            .map_err(|e| anyhow::anyhow!("board update 失敗: {}", e))?
            .check()
            .map_err(|e| anyhow::anyhow!("board update エラー: {}", e))?;
        Ok(())
    }

    /// item の Creo 参照（`memoryId`）と同期状態（`memorySyncError`、None = 同期済み）を書く。
    /// 本文・型・更新時刻には触らない（Creo 側の出来事で Board の「更新」表示を動かさない）。
    #[allow(clippy::too_many_arguments)]
    pub async fn set_board_item_creo(
        &self,
        repo_path: &str,
        scope: &str,
        lane_name: &str,
        pane_id: &str,
        item_id: &str,
        memory_id: &str,
        sync_error: Option<&str>,
    ) -> Result<()> {
        self.db
            .query(
                "UPDATE pane_contents SET
                    stack.items = array::map(stack.items ?? [], |$it|
                        IF $it.id = $item_id
                        THEN {
                            id: $it.id,
                            content: $it.content,
                            contentType: $it.contentType,
                            title: $it.title,
                            createdAt: $it.createdAt,
                            updatedAt: $it.updatedAt,
                            sourcePath: $it.sourcePath,
                            memoryId: $memory_id,
                            memorySyncError: $sync_error
                        }
                        ELSE $it END),
                    updated_at = time::now()
                 WHERE repo_path = $path AND scope = $scope
                   AND lane_name = $lane AND pane_id = $pane_id",
            )
            .bind(("path", repo_path.to_string()))
            .bind(("scope", scope.to_string()))
            .bind(("lane", lane_name.to_string()))
            .bind(("pane_id", pane_id.to_string()))
            .bind(("item_id", item_id.to_string()))
            .bind(("memory_id", memory_id.to_string()))
            .bind(("sync_error", sync_error.map(str::to_string)))
            .await
            .map_err(|e| anyhow::anyhow!("board creo 状態の更新失敗: {}", e))?
            .check()
            .map_err(|e| anyhow::anyhow!("board creo 状態の更新エラー: {}", e))?;
        Ok(())
    }

    pub async fn set_board_cursor(
        &self,
        repo_path: &str,
        scope: &str,
        lane_name: &str,
        pane_id: &str,
        item_id: &str,
    ) -> Result<()> {
        self.db
            .query(
                "UPDATE pane_contents SET
                    stack.cursor = $item_id,
                    content = (array::filter(stack.items ?? [], |$it| $it.id = $item_id)[0].content) ?? content,
                    content_type = (array::filter(stack.items ?? [], |$it| $it.id = $item_id)[0].contentType) ?? content_type,
                    updated_at = time::now()
                 WHERE repo_path = $path AND scope = $scope
                   AND lane_name = $lane AND pane_id = $pane_id
                   AND $item_id IN (stack.items ?? []).id",
            )
            .bind(("path", repo_path.to_string()))
            .bind(("scope", scope.to_string()))
            .bind(("lane", lane_name.to_string()))
            .bind(("pane_id", pane_id.to_string()))
            .bind(("item_id", item_id.to_string()))
            .await
            .map_err(|e| anyhow::anyhow!("board set_cursor 失敗: {}", e))?
            .check()
            .map_err(|e| anyhow::anyhow!("board set_cursor エラー: {}", e))?;
        Ok(())
    }

    pub async fn clear_board(
        &self,
        repo_path: &str,
        scope: &str,
        lane_name: &str,
        pane_id: &str,
    ) -> Result<()> {
        self.db
            .query(
                "UPDATE pane_contents SET
                    stack = { items: [], cursor: NONE },
                    content = '', title = NONE,
                    updated_at = time::now()
                 WHERE repo_path = $path AND scope = $scope
                   AND lane_name = $lane AND pane_id = $pane_id",
            )
            .bind(("path", repo_path.to_string()))
            .bind(("scope", scope.to_string()))
            .bind(("lane", lane_name.to_string()))
            .bind(("pane_id", pane_id.to_string()))
            .await
            .map_err(|e| anyhow::anyhow!("board clear 失敗: {}", e))?
            .check()
            .map_err(|e| anyhow::anyhow!("board clear エラー: {}", e))?;
        Ok(())
    }

    pub async fn load_board(
        &self,
        repo_path: &str,
        scope: &str,
        lane_name: &str,
        pane_id: &str,
    ) -> Result<Option<serde_json::Value>> {
        let mut result = self
            .db
            .query(
                "SELECT * FROM pane_contents
                 WHERE repo_path = $path AND scope = $scope
                   AND lane_name = $lane AND pane_id = $pane_id
                 LIMIT 1",
            )
            .bind(("path", repo_path.to_string()))
            .bind(("scope", scope.to_string()))
            .bind(("lane", lane_name.to_string()))
            .bind(("pane_id", pane_id.to_string()))
            .await
            .map_err(|e| anyhow::anyhow!("board load 失敗: {}", e))?;
        let mut records: Vec<serde_json::Value> = result.take(0)?;
        Ok(records.pop())
    }

    pub async fn list_pane_contents(&self, repo_path: &str) -> Result<Vec<serde_json::Value>> {
        let mut result = self
            .db
            .query("SELECT * FROM pane_contents WHERE repo_path = $path")
            .bind(("path", repo_path.to_string()))
            .await
            .map_err(|e| anyhow::anyhow!("pane_contents 取得失敗: {}", e))?;
        let records: Vec<serde_json::Value> = result.take(0)?;
        Ok(records)
    }

    pub async fn clear_pane_contents(&self, repo_path: &str) -> Result<()> {
        self.db
            .query("DELETE FROM pane_contents WHERE repo_path = $path")
            .bind(("path", repo_path.to_string()))
            .await
            .map_err(|e| anyhow::anyhow!("pane_contents 削除失敗: {}", e))?
            .check()
            .map_err(|e| anyhow::anyhow!("pane_contents 削除エラー: {}", e))?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use crate::db::make_test_db;

    #[tokio::test]
    async fn test_pane_contents_repo_isolation() {
        let db = make_test_db().await;

        db.upsert_board_state(
            "/repos/vp",
            None,
            "pane-1",
            "markdown",
            r#"{"Markdown":"VP の内容"}"#,
            None,
            None,
            None,
        )
        .await
        .unwrap();

        db.upsert_board_state(
            "/repos/creo",
            None,
            "pane-1",
            "markdown",
            r#"{"Markdown":"Creo の内容"}"#,
            None,
            None,
            None,
        )
        .await
        .unwrap();

        let vp_panes = db.list_pane_contents("/repos/vp").await.unwrap();
        assert_eq!(vp_panes.len(), 1);
        assert_eq!(vp_panes[0]["content"], r#"{"Markdown":"VP の内容"}"#);

        let creo_panes = db.list_pane_contents("/repos/creo").await.unwrap();
        assert_eq!(creo_panes.len(), 1);
        assert_eq!(creo_panes[0]["content"], r#"{"Markdown":"Creo の内容"}"#);
    }

    #[tokio::test]
    async fn test_pane_contents_clear_isolates_repos() {
        let db = make_test_db().await;

        db.upsert_board_state("/repos/vp", None, "pane-1", "log", "", None, None, None)
            .await
            .unwrap();
        db.upsert_board_state("/repos/creo", None, "pane-2", "log", "", None, None, None)
            .await
            .unwrap();

        db.clear_pane_contents("/repos/vp").await.unwrap();

        let vp_panes = db.list_pane_contents("/repos/vp").await.unwrap();
        assert_eq!(vp_panes.len(), 0, "VP のペインはクリアされている");

        let creo_panes = db.list_pane_contents("/repos/creo").await.unwrap();
        assert_eq!(creo_panes.len(), 1, "Creo のペインは残っている");
    }

    #[tokio::test]
    async fn test_board_state_main_and_sub_independent() {
        let db = make_test_db().await;

        let lead_stack = serde_json::json!({
            "items": [{"id":"i1","content":"# root\n","contentType":"markdown","createdAt":"2026-05-28T00:00:00Z"}],
            "cursor": "i1",
            "capacity": 10
        });
        let sub_stack = serde_json::json!({
            "items": [{"id":"i2","content":"# sub\n","contentType":"markdown","createdAt":"2026-05-28T00:00:01Z"}],
            "cursor": "i2",
            "capacity": 10
        });
        let ui =
            serde_json::json!({"visible": true, "collapsed": false, "width": 480, "height": 720});

        db.upsert_board_state(
            "/repos/vp",
            None,
            "board",
            "markdown",
            "# root\n",
            None,
            Some(&lead_stack),
            Some(&ui),
        )
        .await
        .unwrap();
        db.upsert_board_state(
            "/repos/vp",
            Some("foo"),
            "board",
            "markdown",
            "# sub\n",
            None,
            Some(&sub_stack),
            Some(&ui),
        )
        .await
        .unwrap();

        let main = db
            .load_board_state("/repos/vp", None, "board")
            .await
            .unwrap()
            .expect("root record 不在");
        assert_eq!(
            main["lane_name"], "",
            "root は lane_name='' sentinel (= None)"
        );
        assert_eq!(main["stack"]["cursor"], "i1");

        let sub = db
            .load_board_state("/repos/vp", Some("foo"), "board")
            .await
            .unwrap()
            .expect("sub record 不在");
        assert_eq!(sub["lane_name"], "foo");
        assert_eq!(sub["stack"]["cursor"], "i2");

        let all = db.list_pane_contents("/repos/vp").await.unwrap();
        assert_eq!(all.len(), 2, "root + sub で 2 record");
    }

    #[tokio::test]
    async fn test_board_state_upsert_roundtrip() {
        let db = make_test_db().await;
        let stack_v1 = serde_json::json!({"items": [], "cursor": null, "capacity": 10});
        let stack_v2 = serde_json::json!({
            "items": [{"id":"a","content":"x","contentType":"markdown","createdAt":"2026-05-28T00:00:00Z"}],
            "cursor": "a",
            "capacity": 10
        });

        db.upsert_board_state(
            "/repos/vp",
            None,
            "board",
            "markdown",
            "",
            None,
            Some(&stack_v1),
            None,
        )
        .await
        .unwrap();
        db.upsert_board_state(
            "/repos/vp",
            None,
            "board",
            "markdown",
            "x",
            None,
            Some(&stack_v2),
            None,
        )
        .await
        .unwrap();

        let rec = db
            .load_board_state("/repos/vp", None, "board")
            .await
            .unwrap()
            .expect("record 不在");
        assert_eq!(rec["stack"]["cursor"], "a");
        assert_eq!(rec["stack"]["items"][0]["id"], "a");

        let all = db.list_pane_contents("/repos/vp").await.unwrap();
        assert_eq!(all.len(), 1);
    }

    #[tokio::test]
    async fn test_board_state_load_missing_returns_none() {
        let db = make_test_db().await;
        let v = db
            .load_board_state("/repos/vp", None, "missing")
            .await
            .unwrap();
        assert!(v.is_none());
    }

    fn mk_item(id: &str) -> serde_json::Value {
        serde_json::json!({
            "id": id, "content": id, "contentType": "markdown",
            "createdAt": "2026-07-15T00:00:00Z"
        })
    }

    #[tokio::test]
    async fn test_board_append_head_push_cursor_and_cap() {
        let db = make_test_db().await;
        for id in ["a", "b", "c"] {
            db.append_board_item("/repos/vp", "proj", "", "board", &mk_item(id), 2)
                .await
                .unwrap();
        }
        let rec = db
            .load_board("/repos/vp", "proj", "", "board")
            .await
            .unwrap()
            .expect("board 不在");
        assert_eq!(rec["stack"]["items"].as_array().unwrap().len(), 2);
        assert_eq!(rec["stack"]["items"][0]["id"], "c");
        assert_eq!(rec["stack"]["items"][1]["id"], "b");
        assert_eq!(rec["stack"]["cursor"], "c");
    }

    #[tokio::test]
    async fn test_board_delete_item_cursor_fallback() {
        let db = make_test_db().await;
        for id in ["a", "b", "c"] {
            db.append_board_item("/repos/vp", "lane", "wing", "board", &mk_item(id), 10)
                .await
                .unwrap();
        }
        db.delete_board_item("/repos/vp", "lane", "wing", "board", "c")
            .await
            .unwrap();
        let rec = db
            .load_board("/repos/vp", "lane", "wing", "board")
            .await
            .unwrap()
            .unwrap();
        let items = rec["stack"]["items"].as_array().unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(items[0]["id"], "b");
        assert_eq!(rec["stack"]["cursor"], "b");

        db.delete_board_item("/repos/vp", "lane", "wing", "board", "a")
            .await
            .unwrap();
        let rec = db
            .load_board("/repos/vp", "lane", "wing", "board")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            rec["stack"]["cursor"], "b",
            "非 cursor 削除で cursor は不変"
        );
        assert_eq!(rec["stack"]["items"].as_array().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn test_board_cursor_survives_capacity_eviction() {
        let db = make_test_db().await;
        db.append_board_item("/repos/vp", "lane", "", "board", &mk_item("a"), 2)
            .await
            .unwrap();
        db.append_board_item("/repos/vp", "lane", "", "board", &mk_item("b"), 2)
            .await
            .unwrap();
        db.set_board_cursor("/repos/vp", "lane", "", "board", "a")
            .await
            .unwrap();
        db.append_board_item("/repos/vp", "lane", "", "board", &mk_item("c"), 2)
            .await
            .unwrap();
        let rec = db
            .load_board("/repos/vp", "lane", "", "board")
            .await
            .unwrap()
            .unwrap();
        let items = rec["stack"]["items"].as_array().unwrap();
        assert_eq!(items.len(), 2);
        assert!(
            !items.iter().any(|i| i["id"] == "a"),
            "最古 a は capacity trim で evict される"
        );
        assert_eq!(
            rec["stack"]["cursor"], "c",
            "evict された cursor は孤児化せず新 head c に fallback（主画面が空白化しない）"
        );
    }

    #[tokio::test]
    async fn test_board_update_item_in_place() {
        let db = make_test_db().await;
        for id in ["a", "b", "c"] {
            db.append_board_item("/repos/vp", "lane", "", "board", &mk_item(id), 10)
                .await
                .unwrap();
        }
        db.update_board_item(
            "/repos/vp",
            "lane",
            "",
            "board",
            "b",
            "updated-body",
            "html",
        )
        .await
        .unwrap();
        let rec = db
            .load_board("/repos/vp", "lane", "", "board")
            .await
            .unwrap()
            .unwrap();
        let items = rec["stack"]["items"].as_array().unwrap();
        assert_eq!(items.len(), 3);
        assert_eq!(items[1]["id"], "b");
        assert_eq!(items[1]["content"], "updated-body");
        assert_eq!(items[1]["contentType"], "html");
        assert_eq!(items[1]["createdAt"], "2026-07-15T00:00:00Z");
        assert_eq!(rec["stack"]["cursor"], "c");
        assert_eq!(items[0]["id"], "c");
        assert_eq!(items[0]["content"], "c");

        db.update_board_item(
            "/repos/vp",
            "lane",
            "",
            "board",
            "c",
            "c-latest",
            "markdown",
        )
        .await
        .unwrap();
        let rec = db
            .load_board("/repos/vp", "lane", "", "board")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            rec["content"], "c-latest",
            "cursor 対象の更新は top-level に反映"
        );
    }

    #[tokio::test]
    async fn test_board_clear() {
        let db = make_test_db().await;
        db.append_board_item("/repos/vp", "proj", "", "board", &mk_item("a"), 10)
            .await
            .unwrap();
        db.clear_board("/repos/vp", "proj", "", "board")
            .await
            .unwrap();
        let rec = db
            .load_board("/repos/vp", "proj", "", "board")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(rec["stack"]["items"].as_array().unwrap().len(), 0);
        assert!(rec["stack"]["cursor"].is_null());
    }

    #[tokio::test]
    async fn test_board_scope_isolation() {
        let db = make_test_db().await;
        db.append_board_item("/repos/vp", "lane", "", "board", &mk_item("L"), 10)
            .await
            .unwrap();
        db.append_board_item("/repos/vp", "proj", "", "board", &mk_item("P"), 10)
            .await
            .unwrap();
        let lane = db
            .load_board("/repos/vp", "lane", "", "board")
            .await
            .unwrap()
            .unwrap();
        let proj = db
            .load_board("/repos/vp", "proj", "", "board")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(lane["stack"]["items"][0]["id"], "L");
        assert_eq!(proj["stack"]["items"][0]["id"], "P");
        assert_eq!(db.list_pane_contents("/repos/vp").await.unwrap().len(), 2);
    }
}
