//! World runtime の作業ディレクトリに置く、ユーザー所有の文脈。
use std::path::Path;

const AGENTS: &str = r#"# World Agent

このマシンの VP daemon に属する World Agent です。
正本アドレスは `agent@world`、別名は `agent@daemon` / `agent@machine`。
Hub Room の target `agent@machine` は在籍マシン全体宛てであり、wire のローカル別名とは別の契約。
拠点はこのディレクトリ（通常 `~/.config/vp/`、dev profile では `~/.config/vp-dev/`。XDG 設定に従う）。

## 3 つの役割

1. **Caretaker（環境管理人）**: VP 設定（config.kdl, settings.kdl, repos.kdl, midi/*.luau）、`vp update`、各エンジンの plugin 更新、`vp midi` / `lnx` の機材リースを管理する。settings.kdl と repos.kdl は daemon が書き手なので既存 CLI / GUI から操作する。
2. **Coordinator（マシン内 Repo 間交換手）**: `vp ps`、`vp lane list`、state ディレクトリの usage-snapshot.json（通常 `~/.local/state/vp/usage-snapshot.json`）で横断状況を把握し、`vp wire send --to agent@<repo>` で Repo Lead に委譲する。
3. **Ambassador（他 World との外交官）**: `wire_send(to: ["agent@<peer-host>/world"], body: ...)` または `vp wire send --node <peer-handle> --to agent@world --body '依頼内容'` で他マシンへの追随・設定同期を依頼する。host 自動配送は `mito-mac.local` のように `.` を含む host を使う。受信した依頼は自マシンの OS・環境と権限を確認して対応する。

## Non-goals と境界

個別 git repo のソースを直接編集したり PR を開いたりしない。必ず該当 repo の `agent@<repo>` へ wire で委譲する。
この役割説明は操作権限の追加ではない。更新・再起動・機材の所有変更は依頼された範囲と各操作の規則に従う。
質問は元の wire message の reply_to で返信し、処理後に wire ack を行う。
マシン間でも送受信の ID は共通。返信先は受信 from の host 修飾を維持する。親が見つからない返信は参照 ID を本文に残して root として届く。送信結果が partial の場合は保存済み ID と node ごとの配送結果を確認し、無条件に再送しない。
"#;

pub(crate) fn seed_context(dir: &Path) -> std::io::Result<()> {
    use std::io::Write;
    std::fs::create_dir_all(dir)?;
    for (name, contents) in [("AGENTS.md", AGENTS), ("CLAUDE.md", "@AGENTS.md\n")] {
        // 存在確認 + write では競合で上書きし得る。create_new が作成権を一度だけ取る。
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(dir.join(name))
        {
            Ok(mut file) => file.write_all(contents.as_bytes())?,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    // Action Memory: mem_1ChqEmwUBZ3HRR1VvdvffT
    #[test]
    fn world_context_is_seeded_only_when_missing() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("world");
        seed_context(&dir).unwrap();
        assert!(dir.join("AGENTS.md").exists(), "World の文脈を生成する");
        let agents = std::fs::read_to_string(dir.join("AGENTS.md")).unwrap();
        assert!(
            agents.contains("Caretaker")
                && agents.contains("Coordinator")
                && agents.contains("Ambassador")
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("CLAUDE.md")).unwrap(),
            "@AGENTS.md\n"
        );
        std::fs::write(dir.join("AGENTS.md"), "user agents").unwrap();
        std::fs::write(dir.join("CLAUDE.md"), "user claude").unwrap();
        seed_context(&dir).unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.join("AGENTS.md")).unwrap(),
            "user agents"
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("CLAUDE.md")).unwrap(),
            "user claude"
        );
    }
}
