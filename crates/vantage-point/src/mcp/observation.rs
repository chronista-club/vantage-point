use super::*;

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct ObservationListParams {
    pub cursor: Option<String>,
    pub limit: Option<usize>,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct ObservationInspectParams {
    /// observation_list で得た opaque target ID。
    pub target: String,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct ObservationReadParams {
    /// observation_inspect の snapshot または前ページの next_cursor。
    pub snapshot: String,
    pub limit: Option<usize>,
}

fn result<T: serde::Serialize>(value: T) -> Result<CallToolResult, McpError> {
    let text =
        serde_json::to_string(&value).map_err(|e| McpError::internal_error(e.to_string(), None))?;
    Ok(CallToolResult::success(vec![ContentBlock::text(text)]))
}

#[tool_router(router = observation_router, vis = "pub(crate)")]
impl VantageMcp {
    #[tool(
        description = "保存済みの VP session を同じ OS ユーザー内で列挙する。別 agent の起動・入力・focus 変更は行わない。出典と読取能力を返す。"
    )]
    async fn observation_list(
        &self,
        rmcp::handler::server::wrapper::Parameters(params): rmcp::handler::server::wrapper::Parameters<ObservationListParams>,
    ) -> Result<CallToolResult, McpError> {
        result(
            crate::observation::list_page(params.cursor.as_deref(), params.limit.unwrap_or(50))
                .map_err(|e| McpError::invalid_params(e, None))?,
        )
    }

    #[tool(
        description = "保存済みの対象会話を起動せずに少量の根拠付きで読む。返す snapshot は固定で、最新は再度 inspect して取得する。"
    )]
    async fn observation_inspect(
        &self,
        rmcp::handler::server::wrapper::Parameters(params): rmcp::handler::server::wrapper::Parameters<ObservationInspectParams>,
    ) -> Result<CallToolResult, McpError> {
        result(
            crate::observation::inspect(&params.target)
                .map_err(|e| McpError::invalid_params(e, None))?,
        )
    }

    #[tool(
        description = "固定 snapshot から保存済みの可視発言・tool 入出力を遡る。opaque cursor を次の呼出しへ渡す。対象は起動しない。"
    )]
    async fn observation_read(
        &self,
        rmcp::handler::server::wrapper::Parameters(params): rmcp::handler::server::wrapper::Parameters<ObservationReadParams>,
    ) -> Result<CallToolResult, McpError> {
        result(
            crate::observation::read(&params.snapshot, params.limit.unwrap_or(20))
                .map_err(|e| McpError::invalid_params(e, None))?,
        )
    }
}
