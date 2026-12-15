//! chain の定義（`.luau`）を sandbox の Luau VM で評価し、[`ChainSpec`] に検証して取り出す。
//!
//! - data: [`ChainSpec`] / [`ChainPhaseSpec`] / [`SpecCtx`]
//! - calculations: [`valid_ident`]、table → spec の検証（rawget だけで読み、metamethod を走らせない）
//! - actions: [`compile_chain_spec`]（評価ごとに独立した VM を作って捨てる）
//!
//! 安全の規律は vp-app の `ui::repo_icon_luau` と同じ:
//! - 標準ライブラリは base + `math` だけ。base からも `require` / `load` / `loadstring` / `dofile` /
//!   `loadfile` / `getfenv` / `setfenv` / `print` / `collectgarbage` を消し、`Lua::sandbox(true)` で読み取り専用にする
//! - script は text としてだけ読む（bytecode は Luau が検証しない）
//! - メモリは [`MAX_MEMORY_BYTES`]、interrupt は [`MAX_STEPS`] 回、壁時計は [`MAX_WALL`] で打ち切る。
//!   一度切れたら以後の interrupt はすべて失敗させる（`pcall` で握りつぶして続けさせない）
//!
//! chain は「何を・どの順で実行するか」の宣言で、script が実行するのではない。`cmd` は文字列の配列で受け、
//! shell を通さずに argv として渡す（文字列の連結による注入を作らない）。

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use mlua::{Lua, LuaOptions, StdLib, Table, Value, VmState};
use serde::{Deserialize, Serialize};

/// script の大きさの上限。
pub const MAX_SCRIPT_BYTES: usize = 64 * 1024;
/// VM のメモリ上限（標準ライブラリを含む全体）。
pub const MAX_MEMORY_BYTES: usize = 2 * 1024 * 1024;
/// 1 回の評価で許す interrupt の回数。
pub const MAX_STEPS: usize = 25_000;
/// 1 回の評価の壁時計の上限。
pub const MAX_WALL: Duration = Duration::from_millis(25);
/// phase の数の範囲。
pub const MAX_PHASES: usize = 16;
/// 1 つの `cmd` の要素数の上限。
pub const MAX_CMD_ARGS: usize = 64;
/// 1 つの phase の `env` の数の上限。
pub const MAX_ENV_VARS: usize = 32;
/// id / slot の長さの上限。
pub const MAX_IDENT_BYTES: usize = 64;
/// label の長さの上限。
pub const MAX_LABEL_BYTES: usize = 120;
/// description / cmd の 1 要素 / env の値の長さの上限。
pub const MAX_TEXT_BYTES: usize = 2048;
/// 1 つの phase（輪）が 1 回の突入で回ってよい周の上限。
pub const MAX_ROUNDS: u32 = 32;
/// 1 つの chain が終わった後に連鎖起動する chain（`links`）の数の上限。
pub const MAX_LINKS: usize = 8;

/// worker が phase に渡す環境変数。chain の `env` では上書きさせない。
pub const RESERVED_ENV_PREFIX: &str = "VP_CHAIN_";

// ── data ─────────────────────────────────────────────────────────────────────────────────────

/// chain の 1 段。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChainPhaseSpec {
    pub id: String,
    pub label: String,
    /// argv（`{"mise", "run", "check"}`）。shell は通さない。
    pub cmd: Vec<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    /// 1 回の突入で回ってよい周の数（`1..=32`、既定 1）。上限に届いた Reborn は run を一時停止する。
    #[serde(default = "one", skip_serializing_if = "is_one")]
    pub max_rounds: u32,
    /// この exit code で終わったら「もう 1 周」（`Outcome::Reborn`）。省略時は Reborn しない。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reborn_exit: Option<i32>,
    /// 完了した時の行き先（phase の id か `"exit"`）。省略時は次の phase（末尾なら完了）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on_done: Option<String>,
    /// 失敗した時の行き先（リカバリの phase の id か `"exit"`）。省略時は chain 全体の失敗。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on_failed: Option<String>,
}

pub(crate) const fn one() -> u32 {
    1
}

#[allow(clippy::trivially_copy_pass_by_ref)]
pub(crate) const fn is_one(n: &u32) -> bool {
    *n == 1
}

impl ChainPhaseSpec {
    /// 直線の既定（1 周・Reborn なし・次の phase へ）で作る。
    #[must_use]
    pub fn new(id: impl Into<String>, label: impl Into<String>, cmd: Vec<String>) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
            cmd,
            env: BTreeMap::new(),
            max_rounds: 1,
            reborn_exit: None,
            on_done: None,
            on_failed: None,
        }
    }

    /// ルーティング核に渡す繋ぎ方。
    #[must_use]
    pub fn links(&self) -> crate::topology::PhaseLinks<'_> {
        crate::topology::PhaseLinks {
            id: &self.id,
            on_done: self.on_done.as_deref(),
            on_failed: self.on_failed.as_deref(),
            max_rounds: self.max_rounds,
        }
    }
}

/// 検証済みの chain 定義。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChainSpec {
    pub id: String,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// 排他の FIFO キュー。同じ slot の run は 1 本ずつ順に走る。
    pub slot: String,
    /// 最後の phase が外部（launchd）へ仕事を引き渡すか（`app:swap:detached` など）。
    /// worker を呼び出し元から切り離して走らせるか（macOS は launchd の job。`app:swap:detached` など）。
    #[serde(default)]
    pub detached: bool,
    pub phases: Vec<ChainPhaseSpec>,
    /// 完了（Succeeded）で終わった時に、同じ repo で順に起こす chain の id（鎖同士の連結 = `Voyage::OneWay`）。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub links: Vec<String>,
}

/// script に渡す読み取り専用の文脈（`ctx`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpecCtx {
    pub repo_root_name: String,
    /// `"macos"` / `"windows"` / `"linux"`（それ以外の OS は `std::env::consts::OS`）。
    pub os: &'static str,
}

impl SpecCtx {
    /// いま動いている OS で文脈を作る。
    #[must_use]
    pub fn current(repo_root_name: impl Into<String>) -> Self {
        Self {
            repo_root_name: repo_root_name.into(),
            os: std::env::consts::OS,
        }
    }
}

// ── calculations ─────────────────────────────────────────────────────────────────────────────

/// `[a-zA-Z0-9:_-]+`（[`MAX_IDENT_BYTES`] 以下）か。
#[must_use]
pub fn valid_ident(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= MAX_IDENT_BYTES
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b':' | b'_' | b'-'))
}

/// 環境変数名として受け付けるか（`[A-Za-z_][A-Za-z0-9_]*`、`VP_CHAIN_` で始まらない）。
fn valid_env_key(s: &str) -> bool {
    let mut bytes = s.bytes();
    let head_ok = bytes
        .next()
        .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_');
    head_ok
        && s.len() <= MAX_IDENT_BYTES
        && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
        && !s.starts_with(RESERVED_ENV_PREFIX)
}

/// file 名の stem から既定の id を作る（使えない文字は `-` に置き換える）。
#[must_use]
pub fn default_id_from_stem(stem: &str) -> String {
    let id: String = stem
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, ':' | '_' | '-') {
                c
            } else {
                '-'
            }
        })
        .take(MAX_IDENT_BYTES)
        .collect();
    if id.is_empty() {
        "chain".to_string()
    } else {
        id
    }
}

/// 欄の読み取り結果。
enum Field<T> {
    Missing,
    Ok(T),
}

/// 長さを見てから文字列を取り出す（長いものは UTF-8 の検査の前に弾く）。
fn lua_string(v: &Value, what: &str, max: usize) -> Result<String, String> {
    match v {
        Value::String(s) => {
            let bytes = s.as_bytes();
            if bytes.len() > max {
                return Err(format!("{what} が長すぎる（上限 {max} bytes）"));
            }
            std::str::from_utf8(&bytes)
                .map(str::to_string)
                .map_err(|_| format!("{what} が UTF-8 でない"))
        }
        other => Err(format!("{what} は文字列（{} が来た）", other.type_name())),
    }
}

fn str_field(t: &Table, key: &str, max: usize) -> Result<Field<String>, String> {
    match t.raw_get::<Value>(key).map_err(|e| e.to_string())? {
        Value::Nil => Ok(Field::Missing),
        v => lua_string(&v, key, max).map(Field::Ok),
    }
}

/// 整数の欄（Luau の number は f64 なので、整数値であることを確かめる）。
fn int_field(t: &Table, key: &str, at: &str) -> Result<Option<i64>, String> {
    let v = t.raw_get::<Value>(key).map_err(|e| e.to_string())?;
    let n = match v {
        Value::Nil => return Ok(None),
        Value::Integer(i) => i as f64,
        Value::Number(n) => n,
        other => return Err(format!("{at}.{key} は整数（{} が来た）", other.type_name())),
    };
    if !n.is_finite() || n.fract() != 0.0 || n.abs() > 1e9 {
        return Err(format!("{at}.{key} は整数（{n} が来た）"));
    }
    Ok(Some(n as i64))
}

/// 行き先の欄（phase の id か `"exit"`。実在するかは全 phase を読んだ後に確かめる）。
fn route_field(t: &Table, key: &str, at: &str) -> Result<Option<String>, String> {
    match str_field(t, key, MAX_IDENT_BYTES)? {
        Field::Missing => Ok(None),
        Field::Ok(s) if valid_ident(&s) => Ok(Some(s)),
        Field::Ok(s) => Err(format!("{at}.{key} '{s}' は phase の id か \"exit\"")),
    }
}

fn bool_field(t: &Table, key: &str) -> Result<Option<bool>, String> {
    match t.raw_get::<Value>(key).map_err(|e| e.to_string())? {
        Value::Nil => Ok(None),
        Value::Boolean(b) => Ok(Some(b)),
        other => Err(format!("{key} は boolean（{} が来た）", other.type_name())),
    }
}

/// 配列の長さ（`#t` を metamethod なしで）。上限を超えたら弾く。
fn array_len(t: &Table, what: &str, max: usize) -> Result<usize, String> {
    let n = t.raw_len();
    if n > max {
        return Err(format!("{what} が多すぎる（{n} 個、上限 {max}）"));
    }
    Ok(n)
}

fn parse_cmd(v: Value, at: &str) -> Result<Vec<String>, String> {
    let Value::Table(t) = v else {
        return Err(format!(
            "{at}.cmd は文字列の配列（{{\"mise\", \"run\", \"check\"}}）"
        ));
    };
    let n = array_len(&t, &format!("{at}.cmd"), MAX_CMD_ARGS)?;
    if n == 0 {
        return Err(format!("{at}.cmd が空"));
    }
    let mut out = Vec::with_capacity(n);
    for i in 1..=n {
        let item: Value = t.raw_get(i).map_err(|e| e.to_string())?;
        let s = lua_string(&item, &format!("{at}.cmd[{i}]"), MAX_TEXT_BYTES)?;
        if s.is_empty() || s.contains('\0') {
            return Err(format!("{at}.cmd[{i}] が空、または NUL を含む"));
        }
        out.push(s);
    }
    Ok(out)
}

fn parse_env(v: Value, at: &str) -> Result<BTreeMap<String, String>, String> {
    let Value::Table(t) = v else {
        return Err(format!("{at}.env は {{ KEY = \"value\" }} の table"));
    };
    let mut out = BTreeMap::new();
    // pairs は lua_next（raw）で回るので metamethod は走らない
    for pair in t.pairs::<Value, Value>() {
        let (k, v) = pair.map_err(|e| e.to_string())?;
        let key = lua_string(&k, &format!("{at}.env の key"), MAX_IDENT_BYTES)?;
        if !valid_env_key(&key) {
            return Err(format!(
                "{at}.env の key '{key}' は使えない（[A-Za-z_][A-Za-z0-9_]*、{RESERVED_ENV_PREFIX}* は予約）"
            ));
        }
        let value = lua_string(&v, &format!("{at}.env.{key}"), MAX_TEXT_BYTES)?;
        if value.contains('\0') {
            return Err(format!("{at}.env.{key} が NUL を含む"));
        }
        out.insert(key, value);
        if out.len() > MAX_ENV_VARS {
            return Err(format!("{at}.env が多すぎる（上限 {MAX_ENV_VARS}）"));
        }
    }
    Ok(out)
}

fn parse_phase(v: Value, index: usize) -> Result<ChainPhaseSpec, String> {
    let at = format!("phases[{index}]");
    let Value::Table(t) = v else {
        return Err(format!("{at} は table"));
    };
    let id = match str_field(&t, "id", MAX_IDENT_BYTES)? {
        Field::Ok(id) if valid_ident(&id) => id,
        Field::Ok(id) => return Err(format!("{at}.id '{id}' は [a-zA-Z0-9:_-]+")),
        Field::Missing => format!("phase-{index}"),
    };
    let label = match str_field(&t, "label", MAX_LABEL_BYTES)? {
        Field::Ok(l) if !l.trim().is_empty() => l.trim().to_string(),
        _ => id.clone(),
    };
    let cmd = parse_cmd(t.raw_get::<Value>("cmd").map_err(|e| e.to_string())?, &at)?;
    let env = match t.raw_get::<Value>("env").map_err(|e| e.to_string())? {
        Value::Nil => BTreeMap::new(),
        v => parse_env(v, &at)?,
    };
    let max_rounds = match int_field(&t, "max_rounds", &at)? {
        None => 1,
        Some(n) if (1..=i64::from(MAX_ROUNDS)).contains(&n) => n as u32,
        Some(n) => return Err(format!("{at}.max_rounds は 1〜{MAX_ROUNDS}（{n} が来た）")),
    };
    let reborn_exit = match int_field(&t, "reborn_exit", &at)? {
        None => None,
        // 0 は Done と区別できない。負の値・256 以上は exit code として届かない
        Some(n) if (1..=255).contains(&n) => Some(n as i32),
        Some(n) => {
            return Err(format!(
                "{at}.reborn_exit は 1〜255（0 は完了と区別できない。{n} が来た）"
            ));
        }
    };
    Ok(ChainPhaseSpec {
        id,
        label,
        cmd,
        env,
        max_rounds,
        reborn_exit,
        on_done: route_field(&t, "on_done", &at)?,
        on_failed: route_field(&t, "on_failed", &at)?,
    })
}

/// script の戻り値（table）を検証して [`ChainSpec`] にする。
fn spec_from_table(t: &Table, default_id: &str) -> Result<ChainSpec, String> {
    let id = match str_field(t, "id", MAX_IDENT_BYTES)? {
        Field::Ok(id) if valid_ident(&id) => id,
        Field::Ok(id) => return Err(format!("id '{id}' は [a-zA-Z0-9:_-]+（64 bytes 以内）")),
        Field::Missing => default_id.to_string(),
    };
    let label = match str_field(t, "label", MAX_LABEL_BYTES)? {
        Field::Ok(l) if !l.trim().is_empty() => l.trim().to_string(),
        _ => id.clone(),
    };
    let description = match str_field(t, "description", MAX_TEXT_BYTES)? {
        Field::Ok(d) if !d.trim().is_empty() => Some(d.trim().to_string()),
        _ => None,
    };
    let slot = match str_field(t, "slot", MAX_IDENT_BYTES)? {
        Field::Ok(s) if valid_ident(&s) => s,
        Field::Ok(s) => return Err(format!("slot '{s}' は [a-zA-Z0-9:_-]+")),
        Field::Missing => id.clone(),
    };
    let detached = bool_field(t, "detached")?.unwrap_or(false);
    let Value::Table(list) = t.raw_get::<Value>("phases").map_err(|e| e.to_string())? else {
        return Err("phases（1〜16 個の table の配列）が必要".to_string());
    };
    let n = array_len(&list, "phases", MAX_PHASES)?;
    if n == 0 {
        return Err("phases が空".to_string());
    }
    let mut phases = Vec::with_capacity(n);
    for i in 1..=n {
        let v: Value = list.raw_get(i).map_err(|e| e.to_string())?;
        let phase = parse_phase(v, i)?;
        if phases.iter().any(|p: &ChainPhaseSpec| p.id == phase.id) {
            return Err(format!("phases[{i}].id '{}' が重複", phase.id));
        }
        phases.push(phase);
    }
    // 行き先が実在するか（判定の正本はルーティング核）
    crate::topology::Topology::from_phases(phases.iter().map(ChainPhaseSpec::links))
        .map_err(|e| e.to_string())?;
    let links = match t.raw_get::<Value>("links").map_err(|e| e.to_string())? {
        Value::Nil => Vec::new(),
        Value::Table(list) => {
            let n = array_len(&list, "links", MAX_LINKS)?;
            let mut out = Vec::with_capacity(n);
            for i in 1..=n {
                let v: Value = list.raw_get(i).map_err(|e| e.to_string())?;
                let s = lua_string(&v, &format!("links[{i}]"), MAX_IDENT_BYTES)?;
                if !valid_ident(&s) {
                    return Err(format!(
                        "links[{i}] '{s}' は chain の id（[a-zA-Z0-9:_-]+）"
                    ));
                }
                out.push(s);
            }
            out
        }
        other => {
            return Err(format!(
                "links は chain の id の配列（{} が来た）",
                other.type_name()
            ));
        }
    };
    Ok(ChainSpec {
        id,
        label,
        description,
        slot,
        detached,
        phases,
        links,
    })
}

// ── actions ──────────────────────────────────────────────────────────────────────────────────

/// 評価 1 回ぶんの予算。一度切れたら以後の interrupt はすべて失敗させる（sticky）。
struct Budget {
    steps: AtomicUsize,
    tripped: AtomicBool,
    started: Instant,
    wall: Duration,
}

impl Budget {
    fn tick(&self) -> mlua::Result<VmState> {
        if !self.tripped.load(Ordering::Relaxed) {
            let n = self.steps.fetch_add(1, Ordering::Relaxed);
            if n < MAX_STEPS && self.started.elapsed() <= self.wall {
                return Ok(VmState::Continue);
            }
            self.tripped.store(true, Ordering::Relaxed);
        }
        Err(mlua::Error::RuntimeError(format!(
            "chain: 評価の上限（interrupt {MAX_STEPS} 回 / {:?}）を超えた",
            self.wall
        )))
    }
}

/// base から消す関数（読み込み・環境の差し替え・出力・GC の操作）。
const REMOVED_GLOBALS: &[&str] = &[
    "require",
    "load",
    "loadstring",
    "dofile",
    "loadfile",
    "getfenv",
    "setfenv",
    "print",
    "collectgarbage",
    "io",
    "os",
    "package",
    "debug",
];

/// chain の `.luau` を評価して検証する。評価ごとに独立した VM を作って捨てる。
///
/// script は `return { … }`（table を直接返す）か `return function(ctx) return { … } end` のどちらか。
/// `default_id` は `id` を省略した時の id（file stem から [`default_id_from_stem`] で作る）。
pub fn compile_chain_spec(
    chunk_name: &str,
    source: &str,
    default_id: &str,
    ctx: &SpecCtx,
) -> Result<ChainSpec, String> {
    compile_with_wall(chunk_name, source, default_id, ctx, MAX_WALL)
}

fn compile_with_wall(
    chunk_name: &str,
    source: &str,
    default_id: &str,
    ctx: &SpecCtx,
    wall: Duration,
) -> Result<ChainSpec, String> {
    if source.len() > MAX_SCRIPT_BYTES {
        return Err(format!(
            "script が大きすぎる（{} bytes、上限 {MAX_SCRIPT_BYTES}）",
            source.len()
        ));
    }
    let e = |e: mlua::Error| e.to_string();
    let lua = Lua::new_with(StdLib::MATH, LuaOptions::default()).map_err(e)?;
    lua.set_memory_limit(MAX_MEMORY_BYTES).map_err(e)?;
    let globals = lua.globals();
    for name in REMOVED_GLOBALS {
        globals.raw_set(*name, Value::Nil).map_err(e)?;
    }
    lua.sandbox(true).map_err(e)?;

    let budget = Arc::new(Budget {
        steps: AtomicUsize::new(0),
        tripped: AtomicBool::new(false),
        started: Instant::now(),
        wall,
    });
    let tick = Arc::clone(&budget);
    lua.set_interrupt(move |_| tick.tick());

    let returned: Value = lua
        .load(source)
        .set_name(chunk_name)
        .set_mode(mlua::prelude::LuaChunkMode::Text)
        .eval()
        .map_err(e)?;
    let table = match returned {
        Value::Table(t) => t,
        Value::Function(f) => {
            let c = lua.create_table().map_err(e)?;
            c.raw_set("repo_root_name", ctx.repo_root_name.as_str())
                .map_err(e)?;
            c.raw_set("os", ctx.os).map_err(e)?;
            c.set_readonly(true);
            match f.call::<Value>(c).map_err(e)? {
                Value::Table(t) => t,
                other => {
                    return Err(format!(
                        "function(ctx) は chain の table を返す（{} が返った）",
                        other.type_name()
                    ));
                }
            }
        }
        other => {
            return Err(format!(
                "script は table か function(ctx) を return する（{} が返った）",
                other.type_name()
            ));
        }
    };
    if budget.tripped.load(Ordering::Relaxed) {
        return Err("chain: 評価の上限を超えた".to_string());
    }
    spec_from_table(&table, default_id)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx() -> SpecCtx {
        SpecCtx {
            repo_root_name: "vantage-point".to_string(),
            os: "macos",
        }
    }

    fn compile(src: &str) -> Result<ChainSpec, String> {
        compile_chain_spec("test.luau", src, "fallback", &ctx())
    }

    #[test]
    fn table_and_function_forms_are_accepted() {
        let t = compile(r#"return { id = "check", phases = { { id = "c", label = "Check", cmd = {"mise", "run", "check"} } } }"#)
            .unwrap();
        assert_eq!(t.id, "check");
        assert_eq!(t.label, "check", "label は省略時 id");
        assert_eq!(t.slot, "check", "slot は省略時 id");
        assert!(!t.detached);
        assert_eq!(t.phases[0].cmd, vec!["mise", "run", "check"]);

        let f = compile(
            r#"return function(ctx)
                 return { label = ctx.repo_root_name .. " on " .. ctx.os,
                          phases = { { cmd = {"true"} } } }
               end"#,
        )
        .unwrap();
        assert_eq!(f.id, "fallback", "id は省略時 file stem");
        assert_eq!(f.label, "vantage-point on macos");
        assert_eq!(f.phases[0].id, "phase-1");
        assert_eq!(f.phases[0].label, "phase-1");
    }

    #[test]
    fn ctx_is_read_only() {
        let err = compile(
            r#"return function(ctx) ctx.os = "x" return { phases = { { cmd = {"true"} } } } end"#,
        )
        .unwrap_err();
        assert!(
            err.contains("readonly") || err.contains("read-only"),
            "{err}"
        );
    }

    #[test]
    fn schema_violations_are_reported() {
        let cases = [
            (r#"return { phases = {} }"#, "phases が空"),
            (
                r#"return { id = "a b", phases = { { cmd = {"x"} } } }"#,
                "id 'a b'",
            ),
            (
                r#"return { slot = "a/b", phases = { { cmd = {"x"} } } }"#,
                "slot",
            ),
            (
                r#"return { phases = { { cmd = "mise run check" } } }"#,
                "文字列の配列",
            ),
            (r#"return { phases = { { cmd = {} } } }"#, "cmd が空"),
            (r#"return { phases = { { cmd = {"x", 3} } } }"#, "cmd[2]"),
            (
                r#"return { detached = "yes", phases = { { cmd = {"x"} } } }"#,
                "boolean",
            ),
            (
                r#"return { phases = { { cmd = {"x"}, env = { VP_CHAIN_RUN_ID = "x" } } } }"#,
                "予約",
            ),
            (
                r#"return { phases = { { id = "a", cmd = {"x"} }, { id = "a", cmd = {"y"} } } }"#,
                "重複",
            ),
            (r#"return 42"#, "table か function"),
        ];
        for (src, needle) in cases {
            let err = compile(src).unwrap_err();
            assert!(err.contains(needle), "{src} → {err}");
        }
        let many: String = (0..17)
            .map(|_| r#"{ cmd = {"x"} }"#)
            .collect::<Vec<_>>()
            .join(",");
        let err = compile(&format!("return {{ phases = {{ {many} }} }}")).unwrap_err();
        assert!(err.contains("phases が多すぎる"), "{err}");
    }

    #[test]
    fn env_is_parsed_and_sorted() {
        let s = compile(r#"return { phases = { { cmd = {"x"}, env = { B = "2", A = "1" } } } }"#)
            .unwrap();
        let keys: Vec<&str> = s.phases[0].env.keys().map(String::as_str).collect();
        assert_eq!(keys, vec!["A", "B"]);
    }

    #[test]
    fn sandbox_denies_dangerous_globals_and_bytecode() {
        for g in [
            "require",
            "load",
            "loadstring",
            "dofile",
            "getfenv",
            "print",
            "io",
            "os",
        ] {
            let src = format!(
                "return {{ label = tostring({g} ~= nil), phases = {{ {{ cmd = {{\"x\"}} }} }} }}"
            );
            assert_eq!(compile(&src).unwrap().label, "false", "{g} が残っている");
        }
        // string / table ライブラリも読み込まない
        let s = compile(r#"return { label = tostring(string == nil and table == nil), phases = { { cmd = {"x"} } } }"#)
            .unwrap();
        assert_eq!(s.label, "true");
        // bytecode（先頭が制御文字）は text mode で読まない
        assert!(compile("\x1bLua").is_err());
    }

    #[test]
    fn infinite_loops_and_pcall_cannot_escape_the_budget() {
        let started = Instant::now();
        assert!(compile("while true do end").is_err());
        assert!(
            compile(
                r#"return function() while true do pcall(function() while true do end end) end end"#
            )
            .is_err()
        );
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn memory_limit_is_enforced() {
        let err = compile(
            r#"local t = {} for i = 1, 1000000 do t[i] = i end return { phases = { { cmd = {"x"} } } }"#,
        )
        .unwrap_err();
        assert!(!err.is_empty());
    }

    #[test]
    fn wall_clock_is_enforced() {
        let err = compile_with_wall(
            "t",
            "local x = 0 for i = 1, 20000 do x = x + i end return { phases = { { cmd = {\"x\"} } } }",
            "t",
            &ctx(),
            Duration::ZERO,
        )
        .unwrap_err();
        assert!(err.contains("上限"), "{err}");
    }

    #[test]
    fn oversized_strings_are_rejected_before_reading() {
        let long = "a".repeat(MAX_LABEL_BYTES + 1);
        let err = compile(&format!(
            "return {{ label = \"{long}\", phases = {{ {{ cmd = {{\"x\"}} }} }} }}"
        ))
        .unwrap_err();
        assert!(err.contains("label が長すぎる"), "{err}");
    }

    #[test]
    fn spiral_and_routing_fields_default_to_the_straight_line() {
        let plain = compile(r#"return { phases = { { cmd = {"x"} } } }"#).unwrap();
        let p = &plain.phases[0];
        assert_eq!(
            (
                p.max_rounds,
                p.reborn_exit,
                p.on_done.as_deref(),
                p.on_failed.as_deref()
            ),
            (1, None, None, None)
        );
        assert!(plain.links.is_empty());
        // 既定値は JSON にも出さない（既存の出力の形を変えない）
        let v = serde_json::to_value(p).unwrap();
        for k in ["max_rounds", "reborn_exit", "on_done", "on_failed"] {
            assert!(v.get(k).is_none(), "{k}");
        }

        let s = compile(
            r#"return { links = { "test", "next:chain" }, phases = {
                 { id = "build", cmd = {"x"}, max_rounds = 3, reborn_exit = 75, on_failed = "fix" },
                 { id = "fix", cmd = {"y"}, on_done = "build", on_failed = "exit" },
               } }"#,
        )
        .unwrap();
        assert_eq!(s.links, vec!["test", "next:chain"]);
        assert_eq!(s.phases[0].max_rounds, 3);
        assert_eq!(s.phases[0].reborn_exit, Some(75));
        assert_eq!(s.phases[0].on_failed.as_deref(), Some("fix"));
        assert_eq!(s.phases[1].on_done.as_deref(), Some("build"));
        assert_eq!(s.phases[1].on_failed.as_deref(), Some("exit"));
    }

    #[test]
    fn spiral_and_routing_fields_are_validated() {
        let cases = [
            (r#"{ cmd = {"x"}, max_rounds = 0 }"#, "max_rounds は 1〜32"),
            (r#"{ cmd = {"x"}, max_rounds = 33 }"#, "max_rounds は 1〜32"),
            (r#"{ cmd = {"x"}, max_rounds = 1.5 }"#, "整数"),
            (r#"{ cmd = {"x"}, max_rounds = "3" }"#, "整数"),
            (
                r#"{ cmd = {"x"}, reborn_exit = 0 }"#,
                "reborn_exit は 1〜255",
            ),
            (
                r#"{ cmd = {"x"}, reborn_exit = 256 }"#,
                "reborn_exit は 1〜255",
            ),
            (r#"{ cmd = {"x"}, on_done = "nope" }"#, "'nope' は無い"),
            (r#"{ cmd = {"x"}, on_failed = "nope" }"#, "'nope' は無い"),
            (r#"{ cmd = {"x"}, on_done = "a b" }"#, "phase の id か"),
        ];
        for (phase, needle) in cases {
            let err = compile(&format!("return {{ phases = {{ {phase} }} }}")).unwrap_err();
            assert!(err.contains(needle), "{phase} → {err}");
        }
        for (links, needle) in [
            (r#""x""#, "chain の id の配列"),
            (r#"{ "a b" }"#, "links[1]"),
            (
                r#"{ "a", "b", "c", "d", "e", "f", "g", "h", "i" }"#,
                "links が多すぎる",
            ),
        ] {
            let err = compile(&format!(
                r#"return {{ links = {links}, phases = {{ {{ cmd = {{"x"}} }} }} }}"#
            ))
            .unwrap_err();
            assert!(err.contains(needle), "{links} → {err}");
        }
    }

    #[test]
    fn ident_rules() {
        assert!(valid_ident("app:swap:detached"));
        assert!(valid_ident("cargo-build_1"));
        assert!(!valid_ident(""));
        assert!(!valid_ident("a/b"));
        assert!(!valid_ident(&"x".repeat(65)));
        assert_eq!(default_id_from_stem("app swap"), "app-swap");
        assert_eq!(default_id_from_stem(""), "chain");
    }
}
