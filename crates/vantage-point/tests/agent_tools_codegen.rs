mod agent_codegen;

use std::path::{Path, PathBuf};

fn manifest_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

#[test]
fn regenerates_agent_tools_bindings() {
    let root = manifest_dir();
    let schema_path = root.join("schema/vp-agent.kdl");
    let schema_src = std::fs::read_to_string(&schema_path)
        .unwrap_or_else(|e| panic!("schema 読み込み失敗 {}: {e}", schema_path.display()));

    let schema = agent_codegen::parse(&schema_src).expect("vp-agent.kdl の parse に失敗");
    let emitted = agent_codegen::emit_rust(&schema);

    let again = agent_codegen::emit_rust(&agent_codegen::parse(&schema_src).unwrap());
    assert_eq!(emitted, again, "emitter の出力が非決定的");

    // rustfmt が無い時は raw 生成物を書かない。fmt-dirty な出力で既存の生成物を壊してしまう。
    match rustfmt(&emitted) {
        Some(formatted) => write_if_changed(&root.join("src/generated/agent_tools.rs"), &formatted),
        None => eprintln!(
            "⚠ rustfmt が見つからないため生成物の再整形・書き出しをスキップ（committed file は据え置き）"
        ),
    }

    for tool in [
        "wire_send",
        "wire_recv",
        "wire_thread",
        "wire_inbox",
        "wire_ack",
        "delegate",
        "complete",
        "respond",
    ] {
        assert!(
            emitted.contains(&format!("async fn {tool}(")),
            "tool {tool} のメソッドが無い"
        );
    }
    for params in [
        "WireSendParams",
        "WireRecvParams",
        "WireThreadParams",
        "WireInboxParams",
        "WireAckParams",
        "DelegateParams",
        "CompleteParams",
        "RespondParams",
    ] {
        assert!(
            emitted.contains(&format!("pub struct {params}")),
            "params struct {params} が無い"
        );
    }

    assert!(
        emitted.contains("#[tool_router(router = agent_tool_router, vis = \"pub(crate)\")]"),
        "named tool_router macro が無い"
    );

    assert!(emitted.contains("self.wire_send_impl(params).await"));
    assert!(emitted.contains("self.wire_recv_impl(params).await"));
    assert!(emitted.contains("self.wire_inbox_impl(params).await"));
    assert!(emitted.contains("self.complete_impl(params).await"));

    assert!(emitted.contains("let __self_lane = self.self_lane.from_address()?;"));

    assert!(emitted.contains("with = \"std::collections::HashMap<String, serde_json::Value>\""));
}

fn rustfmt(src: &str) -> Option<String> {
    use std::io::Write;
    use std::process::{Command, Stdio};

    let spawn = Command::new("rustfmt")
        .args(["--edition", "2024", "--emit", "stdout"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn();
    let mut child = match spawn {
        Ok(child) => child,
        // rustfmt 不在（stripped toolchain 等）— graceful skip。
        Err(_) => return None,
    };
    child
        .stdin
        .take()
        .expect("rustfmt stdin")
        .write_all(src.as_bytes())
        .expect("rustfmt stdin への書き込み失敗");
    let out = child.wait_with_output().expect("rustfmt 実行失敗");
    assert!(
        out.status.success(),
        "rustfmt が失敗: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    Some(String::from_utf8(out.stdout).expect("rustfmt 出力が非 UTF-8"))
}

fn write_if_changed(path: &Path, content: &str) {
    if std::fs::read_to_string(path).is_ok_and(|cur| cur == content) {
        return;
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("生成先ディレクトリ作成失敗");
    }
    std::fs::write(path, content)
        .unwrap_or_else(|e| panic!("生成物の書き込み失敗 {}: {e}", path.display()));
}
