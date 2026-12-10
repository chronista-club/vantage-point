import { createEffect, createSignal, For, onCleanup, onSettled, Show } from 'solid-js'
import type { JSX } from '@solidjs/web'
import { Portal } from "@solidjs/web";
import { sidebar } from "./store";
import { CreoIcon } from "@chronista-club/creo-ui-icons-web";
import { sendIpc } from "./ipc";
import { authAction, useActivity } from "./DaemonWidget";
import type { UpdateCheckResult } from "../generated/SidebarIpc";
import {
	currentRoute,
	currentScene,
	leaveSettings,
	navigateTo,
	workspaceSelection,
} from "./route-store";
import { sectionOf, settingsRoute } from "./route";
import {
	isHiddenSlot,
	isMacPlatform,
	isQuickSlot,
	moveEngine,
	normalizeNewPanePrefs,
	sortByEngineOrder,
	quickShortcutLabel,
	sameSlot,
	type NewPanePrefs,
	type PaneSlot,
} from "../../new-pane-prefs";

function authButtonLabel(inFlight: string | null, target: "hub" | "creo", valid: boolean): string {
	if (inFlight === target) return "キャンセル";
	return valid ? "ログアウト" : "ログイン";
}

export type SettingsSnapshot = {
	developerMode: boolean;
	developerModeLocked: boolean;
	defaultRepoRoot: string;
	resolvedRepoRoot: string;
	daemonReachable: boolean;
	logLevel: string;
	idleTimeoutMinutes: number;
	defaultAgent: string;
	defaultModel: string;
	defaultAgentTakesModel: boolean;
	/** daemon settings/get の `new_pane`（未整形）。daemon 不在 / 旧 daemon なら無い。 */
	newPane?: unknown;
	/** Rust が settings:save の seq をそのままエコーした操作番号（無指定の fetch 等は 0）。 */
	seq?: number;
};

declare global {
	interface Window {
		vpSettings?: {
			open: () => void;
			handleResult: (s: SettingsSnapshot) => void;
			handleUpdateCheckResult: (s: UpdateCheckResult) => void;
		};
	}
}

const visible = () => currentScene() === "settings";
const [loaded, setLoaded] = createSignal(false);
const [devMode, setDevMode] = createSignal(false);
const [devLocked, setDevLocked] = createSignal(false);
const [repoRoot, setRepoRoot] = createSignal("");
const [resolvedRoot, setResolvedRoot] = createSignal("");
const [daemonReachable, setDaemonReachable] = createSignal(false);
const [logLevel, setLogLevel] = createSignal("");
const [idleMinutes, setIdleMinutes] = createSignal(0);
const [defaultAgent, setDefaultAgent] = createSignal("");
const [newPane, setNewPane] = createSignal<NewPaneSettings | null>(null);
/** 未確認の new-pane 操作番号。より小さい seq の古い応答（fetch=0 や先行 save の後着）で楽観更新を上書きしない。 */
let latestNewPaneSaveSeq = 0;
const [checkingUpdate, setCheckingUpdate] = createSignal(false);
const [updateCheck, setUpdateCheck] = createSignal<UpdateCheckResult>();

function checkUpdate(): void {
	if (checkingUpdate() || sidebar.activity.update_applying) return;
	setCheckingUpdate(true);
	setUpdateCheck(undefined);
	sendIpc({ t: "update:check" });
}

function handleUpdateCheckResult(result: UpdateCheckResult): void {
	setCheckingUpdate(false);
	setUpdateCheck(result);
}

function open(): void {
	navigateTo(settingsRoute());
}

function dismiss(): void {
	leaveSettings();
}

export const SETTINGS_ITEMS: readonly { id: string; label: string }[] = [
	{ id: "repo-root", label: "Add Repo の初期フォルダ" },
	{ id: "hub", label: "hub" },
	{ id: "creo-id", label: "Creo ID" },
	{ id: "default-agent", label: "新しい lane の既定" },
	{ id: "new-pane", label: "+ メニューとショートカット" },
	{ id: "idle", label: "アイドルとみなす時間" },
	{ id: "log-level", label: "ログの詳細度" },
	{ id: "developer-mode", label: "Developer Mode" },
	{ id: "update", label: "アップデート" },
	{ id: "daemon-restart", label: "daemon の再起動" },
];

function scrollToSetting(id: string): void {
	Array.from(document.querySelectorAll<HTMLElement>("[data-setting]"))
		.find((el) => el.dataset.setting === id)
		?.scrollIntoView?.({ block: "nearest" });
}

export function SettingsPeek() {
	const section = () => sectionOf(currentRoute());
	return (
		<nav class="vp-settings-index" aria-label="設定の項目">
			<header class="vp-sidebar-header">
				<span class="vp-sidebar-title"><CreoIcon name="ph:gear-six" size={12} /> 設定</span>
			</header>
			{SETTINGS_ITEMS.map((item) => (
				<button
					type="button"
					class="vp-settings-index-item"
					data-setting-link={item.id}
					aria-current={section() === item.id ? "page" : undefined}
					onClick={() => {
						navigateTo(settingsRoute(item.id));
						// 同じ項目を再度押しても route が変わらず effect が走らないので、click でも直に寄せる。
						scrollToSetting(item.id);
					}}
				>
					{item.label}
				</button>
			))}
		</nav>
	);
}

function handleResult(s: SettingsSnapshot): void {
	setDevMode(s.developerMode);
	setDevLocked(s.developerModeLocked);
	setRepoRoot(s.defaultRepoRoot);
	setResolvedRoot(s.resolvedRepoRoot);
	setDaemonReachable(s.daemonReachable);
	setLogLevel(s.logLevel);
	setIdleMinutes(s.idleTimeoutMinutes);
	setDefaultAgent(s.defaultAgent);
	if (s.seq === undefined) {
		latestNewPaneSaveSeq = 0;
		setNewPane(newPaneSettingsOf(s.newPane));
	} else if (s.seq >= latestNewPaneSaveSeq) {
		setNewPane(newPaneSettingsOf(s.newPane));
	}
	setLoaded(true);
}

function toggleDevMode(): void {
	if (devLocked()) return;
	sendIpc({ t: "settings:save", developer_mode: !devMode() });
}

function saveRepoRoot(value: string): void {
	sendIpc({ t: "settings:save", default_repo_root: value.trim() });
}

function saveLogLevel(value: string): void {
	sendIpc({ t: "settings:save", log_level: value });
}

function saveIdleMinutes(raw: string): void {
	const n = Number.parseInt(raw.trim(), 10);
	// 空 / 非数値 / 0 以下は送らない: schema は int で「消す」を表せず、0 は daemon 側でエラーになる。
	if (!Number.isFinite(n) || n <= 0) return;
	sendIpc({ t: "settings:save", idle_timeout_minutes: n });
}

/** default_model: "" を併送して、旧 agent 用の model が新しい既定 agent に残らないようにする。 */
function saveDefaultAgent(value: string): void {
	sendIpc({ t: "settings:save", default_agent: value, default_model: "" });
}

const SELECTABLE_AGENTS = ["", "claude", "codex", "agy", "grok"];

type NewPaneSettings = NewPanePrefs & { slots: PaneSlot[] };

/** 選べる枠は daemon が `slots` で示す（能力表をここに複製しない）。読めなければ null = 未対応。 */
function newPaneSettingsOf(raw: unknown): NewPaneSettings | null {
	if (!raw || typeof raw !== "object") return null;
	const slots = (raw as { slots?: unknown }).slots;
	if (!Array.isArray(slots)) return null;
	const prefs = normalizeNewPanePrefs(raw);
	return {
		...prefs,
		slots: normalizeNewPanePrefs({ hidden: slots }).hidden,
	};
}

// 表示名だけを持つ（並びは daemon の order）。ここに無い engine は名前のまま出す。
const ENGINE_LABELS: readonly (readonly [string, string])[] = [
	["claude", "Claude"],
	["codex", "Codex"],
	["agy", "Antigravity"],
	["grok", "Grok"],
	["opencode", "OpenCode"],
	["muse", "Muse"],
	["shell", "Shell"],
];

/** 行の並びは daemon の `order`（`+` メニューと同じ）。order が無い旧形なら slots の出現順。 */
function newPaneEngines(np: NewPaneSettings): { engine: string; label: string }[] {
	const engines = sortByEngineOrder([...new Set(np.slots.map((s) => s.engine))], (e) => e, np.order);
	return engines.map((engine) => ({
		engine,
		label: ENGINE_LABELS.find(([name]) => name === engine)?.[1] ?? engine,
	}));
}

/** 並びは丸ごと送る（daemon は置き換え + 末尾補完）。seq で古い settings:result の後着上書きを防ぎ、最新の応答で確定値を揃える。 */
function moveRow(_np: NewPaneSettings, engine: string, delta: -1 | 1): void {
	const cur = newPane();
	if (!cur) return;
	const order = moveEngine(newPaneEngines(cur).map((e) => e.engine), engine, delta);
	const seq = ++latestNewPaneSaveSeq;
	setNewPane({ ...cur, order });
	sendIpc({ t: "settings:save", seq, new_pane_order: order });
}

/** 一覧は丸ごと送る（daemon は置き換え）。seq で古い settings:result の後着上書きを防ぐ。 */
function toggleHidden(_np: NewPaneSettings, slot: PaneSlot): void {
	const cur = newPane();
	if (!cur) return;
	const next = isHiddenSlot(cur, slot)
		? cur.hidden.filter((h) => !sameSlot(h, slot))
		: [...cur.hidden, slot];
	const seq = ++latestNewPaneSaveSeq;
	setNewPane({ ...cur, hidden: next });
	sendIpc({ t: "settings:save", seq, new_pane_hidden: next });
}

/** 選んでいる枠をもう一度押すと「割り当てなし」。`+` メニューの表示とは独立。 */
function toggleQuick(_np: NewPaneSettings, slot: PaneSlot): void {
	const cur = newPane();
	if (!cur) return;
	const nextQuick = isQuickSlot(cur, slot) ? null : { engine: slot.engine, mode: slot.mode };
	const seq = ++latestNewPaneSaveSeq;
	setNewPane({ ...cur, quick: nextQuick });
	sendIpc({
		t: "settings:save",
		seq,
		quick_pane: nextQuick ?? "none",
	});
}

function NewPaneCell(props: { np: NewPaneSettings; engine: string; label: string; mode: "gui" | "tui" }) {
	const slotName = () => `${props.label} · ${props.mode === "gui" ? "Chat" : "Console"}`;
	const slot = (): PaneSlot => ({ engine: props.engine, mode: props.mode });
	const offered = () => props.np.slots.some((s) => sameSlot(s, slot()));
	const shown = () => !isHiddenSlot(props.np, slot());
	const quick = () => isQuickSlot(props.np, slot());
	const kbd = quickShortcutLabel(isMacPlatform());
	return (
		<td>
			<Show when={offered()} fallback={<span class="vp-np-na">—</span>}>
				<div class="vp-np-cell" data-slot={`${props.engine}/${props.mode}`}>
					<button
						type="button"
						class={["vp-np-toggle", { on: shown() }]}
						aria-pressed={shown() ? "true" : "false"}
						aria-label={`${slotName()} を + メニューに出す`}
						title={shown() ? "+ メニューに出しています（押すと隠す）" : "+ メニューから隠しています（押すと出す）"}
						onClick={() => toggleHidden(props.np, slot())}
					>
						<span class="vp-settings-knob" />
					</button>
					<button
						type="button"
						class={["vp-np-kbd", { on: quick() }]}
						aria-pressed={quick() ? "true" : "false"}
						aria-label={`${slotName()} を ${kbd} の追加先にする`}
						title={quick() ? `${kbd} で追加する枠（押すと割り当てなし）` : `${kbd} でこの枠を追加する`}
						onClick={() => toggleQuick(props.np, slot())}
					>
						{kbd}
					</button>
				</div>
			</Show>
		</td>
	);
}

function NewPaneMatrix(props: { np: NewPaneSettings }) {
	return (
		<div class="vp-np">
			<table class="vp-np-table">
				<thead>
					<tr>
						<th />
						<th />
						<th>Chat</th>
						<th>Console</th>
					</tr>
				</thead>
				<tbody>
					<For each={newPaneEngines(props.np)}>
						{(e, i) => (
							<tr data-engine={e.engine}>
								<td class="vp-np-move">
									<button
										type="button"
										class="vp-np-arrow"
										aria-label={`${e.label} を上へ`}
										disabled={i() === 0}
										onClick={() => moveRow(props.np, e.engine, -1)}
									>
										↑
									</button>
									<button
										type="button"
										class="vp-np-arrow"
										aria-label={`${e.label} を下へ`}
										disabled={i() === newPaneEngines(props.np).length - 1}
										onClick={() => moveRow(props.np, e.engine, 1)}
									>
										↓
									</button>
								</td>
								<th>{e.label}</th>
								<NewPaneCell np={props.np} engine={e.engine} label={e.label} mode="gui" />
								<NewPaneCell np={props.np} engine={e.engine} label={e.label} mode="tui" />
							</tr>
						)}
					</For>
				</tbody>
			</table>
		</div>
	);
}

const LOG_LEVELS = ["", "trace", "debug", "info", "warn", "error"];

const DEFAULT_IDLE_MINUTES = 5;


function SettingsSurface(props: { children: JSX.Element }) {
	const host = document.getElementById("host")!;
	const previousFocus = document.activeElement instanceof HTMLElement ? document.activeElement : null;
	const selection = workspaceSelection();
	let surface!: HTMLDivElement;
	onSettled(() => {
		const inertBefore = new Map<Element, boolean>();
		const shield = () => {
			for (const child of Array.from(host.children)) {
				if (child.contains(surface) || inertBefore.has(child)) continue;
				inertBefore.set(child, child.hasAttribute("inert"));
				child.setAttribute("inert", "");
			}
		};
		shield();
		const observer = new MutationObserver(shield);
		observer.observe(host, { childList: true });
		surface.querySelector<HTMLButtonElement>("button")?.focus();
		return () => {
			observer.disconnect();
			for (const [child, wasInert] of inertBefore) {
				if (!wasInert) child.removeAttribute("inert");
			}
			if (workspaceSelection() === selection && previousFocus?.isConnected) previousFocus.focus();
		};
	});
	return <Portal mount={host}><div ref={surface} class="vp-settings-surface">{props.children}</div></Portal>;
}

export function SettingsPanel() {
	const v = useActivity();
	const latestUpdate = () => {
		if (checkingUpdate() || updateCheck()?.error) return undefined;
		const checked = updateCheck();
		return checked ? (checked.update_available ? checked.latest_version : undefined)
			: (v.updateAvailable() ? v.latestVersion() : undefined);
	};
	createEffect(visible, (v) => {
		if (v) sendIpc({ t: "settings:fetch" });
	});
	createEffect(() => ({ id: sectionOf(currentRoute()), visible: visible(), loaded: loaded() }), ({ id, visible, loaded }) => {
		if (!visible || !loaded || !id) return;
		scrollToSetting(id);
	});
	onCleanup(dismiss);

	onSettled(() => {
		latestNewPaneSaveSeq = 0;
		window.vpSettings = { open, handleResult, handleUpdateCheckResult };
		const onKeyDown = (e: KeyboardEvent) => {
			if (visible() && e.key === "Escape") {
				e.preventDefault();
				dismiss();
			}
		};
		document.addEventListener("keydown", onKeyDown);
		return () => {
			document.removeEventListener("keydown", onKeyDown);
			if (window.vpSettings?.handleResult === handleResult) {
				window.vpSettings = undefined;
			}
		};
	});

	return (
		<Show when={visible()}>
			<SettingsSurface>
				<div class="vp-settings-panel" role="region" aria-label="設定">
					<header class="vp-settings-header">
						<CreoIcon name="ph:gear-six" size={14} />
						<span class="vp-settings-title">設定</span>
						<span class="vp-settings-spacer" />
						<button
							type="button"
							class="vp-settings-btn"
							title="作業に戻る (Esc)"
							onClick={dismiss}
						>
							作業に戻る
						</button>
					</header>

					<div class="vp-settings-body">
						<Show
							when={loaded()}
							fallback={<div class="vp-settings-empty">読み込み中…</div>}
						>
							<label class="vp-settings-row" data-setting="repo-root" for="vp-set-reporoot">
								<span class="vp-settings-label">Add Repo の初期フォルダ</span>
								<div class="vp-settings-inputrow">
									<input
										id="vp-set-reporoot"
										type="text"
										class="vp-settings-input"
										value={repoRoot()}
										placeholder={resolvedRoot() || "~/repos"}
										onChange={(e) => saveRepoRoot(e.currentTarget.value)}
									/>
									<button
										type="button"
										class="vp-settings-btn"
										title="フォルダを選ぶ"
										onClick={() => sendIpc({ t: "settings:pick_repo_root" })}
									>
										参照…
									</button>
								</div>
							</label>

							<div class="vp-settings-row" data-setting="hub">
								<span class="vp-settings-label">hub</span>
								<div class="vp-settings-inputrow">
									<span class="vp-settings-status">
										{v.authInFlight() === "hub" ? "ブラウザ待機中…" : v.authState("hub")}
									</span>
									<button
										type="button"
										class="vp-settings-btn"
										onClick={() =>
											sendIpc(authAction(v.authInFlight(), "hub", v.authState("hub") === "valid"))
										}
									>
										{authButtonLabel(v.authInFlight(), "hub", v.authState("hub") === "valid")}
									</button>
								</div>
							</div>
							<div class="vp-settings-row" data-setting="creo-id">
								<span class="vp-settings-label">Creo ID</span>
								<div class="vp-settings-inputrow">
									<span class="vp-settings-status">
										{v.authInFlight() === "creo" ? "ブラウザ待機中…" : v.authState("creo")}
									</span>
									<button
										type="button"
										class="vp-settings-btn"
										onClick={() => sendIpc(authAction(v.authInFlight(), "creo", v.creoValid()))}
									>
										{authButtonLabel(v.authInFlight(), "creo", v.creoValid())}
									</button>
								</div>
							</div>

							<label class="vp-settings-row" data-setting="default-agent" for="vp-set-agent">
								<span class="vp-settings-label">新しい lane の既定</span>
								<Show when={daemonReachable()} fallback={<span class="vp-settings-status">daemon 未接続</span>}>
									<div class="vp-settings-inputrow">
										<select
											id="vp-set-agent"
											class="vp-settings-input"
											value={defaultAgent()}
											onChange={(e) => saveDefaultAgent(e.currentTarget.value)}
										>
											{SELECTABLE_AGENTS.map((a) => (
												<option value={a}>{a || "（既定: claude）"}</option>
											))}
										</select>
									</div>
								</Show>
							</label>

							<div class="vp-settings-row" data-setting="new-pane">
								<span class="vp-settings-label">+ メニューとショートカット</span>
								<Show when={daemonReachable()} fallback={<span class="vp-settings-status">daemon 未接続</span>}>
									<Show
										when={newPane()}
										fallback={<span class="vp-settings-status">この daemon は未対応です（daemon を更新すると設定できます）</span>}
									>
										{(np) => <NewPaneMatrix np={np()} />}
									</Show>
								</Show>
							</div>

							<label class="vp-settings-row" data-setting="idle" for="vp-set-idle">
								<span class="vp-settings-label">アイドルとみなす時間</span>
								<Show when={daemonReachable()} fallback={<span class="vp-settings-status">daemon 未接続</span>}>
									<div class="vp-settings-inputrow">
										<input
											id="vp-set-idle"
											type="number"
											min="1"
											class="vp-settings-input vp-settings-num"
											value={idleMinutes() || ""}
											placeholder={String(DEFAULT_IDLE_MINUTES)}
											onChange={(e) => saveIdleMinutes(e.currentTarget.value)}
										/>
										<span class="vp-settings-unit">分</span>
									</div>
								</Show>
							</label>

							<label class="vp-settings-row" data-setting="log-level" for="vp-set-loglevel">
								<span class="vp-settings-label">ログの詳細度</span>
								<Show when={daemonReachable()} fallback={<span class="vp-settings-status">daemon 未接続</span>}>
									<div class="vp-settings-inputrow">
										<select
											id="vp-set-loglevel"
											class="vp-settings-input"
											value={logLevel()}
											onChange={(e) => saveLogLevel(e.currentTarget.value)}
										>
											{LOG_LEVELS.map((lv) => (
												<option value={lv}>{lv || "（既定）"}</option>
											))}
										</select>
										<span class="vp-settings-unit">反映は daemon 再起動後</span>
									</div>
								</Show>
							</label>

							<div class="vp-settings-row" data-setting="developer-mode">
								<span class="vp-settings-label">Developer Mode</span>
								<div class="vp-settings-inputrow">
									<button
										type="button"
										class={["vp-settings-toggle", { on: devMode(), locked: devLocked() }]}

										disabled={devLocked()}
										title={devLocked() ? "環境変数 VP_DEVELOPER_MODE で固定" : "View → Open Developer Tools と Reload WebView"}
										onClick={toggleDevMode}
									>
										<span class="vp-settings-knob" />
									</button>
									<Show when={devLocked()}>
										<span class="vp-settings-unit">VP_DEVELOPER_MODE で固定</span>
									</Show>
								</div>
							</div>

							<div class="vp-settings-row" data-setting="update">
								<span class="vp-settings-label">アップデート</span>
								<div class="vp-settings-inputrow">
									<button type="button" class="vp-settings-btn"
										disabled={checkingUpdate() || v.updateApplying()} onClick={checkUpdate}>
										{checkingUpdate() ? "確認中…" : "今すぐ確認"}
									</button>
									<Show
										when={latestUpdate()}
										fallback={
											<span class="vp-settings-status" role="status" aria-live="polite">
												{checkingUpdate() ? "最新版を確認しています。"
													: updateCheck()?.error ? `確認できませんでした。${updateCheck()!.error}`
													: updateCheck() ? "最新版です。"
													: ""}
											</span>
										}
									>
										<button
											type="button"
											class="vp-settings-btn primary"
											disabled={v.updateApplying()}
											title="更新すると VP が再起動します"
											onClick={() => {
												if (v.updateApplying()) return;
												const ver = latestUpdate();
												if (ver) sendIpc({ t: "update:apply", version: ver });
											}}
										>
											{v.updateApplying() ? "更新中…" : `v${latestUpdate()} に更新…`}
										</button>
									</Show>
								</div>
							</div>

							<div class="vp-settings-row" data-setting="daemon-restart">
								<span class="vp-settings-label">daemon の再起動</span>
								<div class="vp-settings-inputrow">
									<button
										type="button"
										class="vp-settings-btn danger"
										title="すべての lane のプロセスが落ちます。会話は次に開いたときに復帰します"
										onClick={() => sendIpc({ t: "daemon:restart" })}
									>
										daemon を再起動…
									</button>
								</div>
							</div>
						</Show>
					</div>
				</div>
			</SettingsSurface>
		</Show>
	);
}

export const SETTINGS_PANEL_CSS = `
.vp-settings-surface{position:absolute;inset:0;z-index:9000;display:flex;align-items:stretch;background:var(--color-surface-bg-base,#14171d);color:var(--color-text-primary,#eafbff);container-type:inline-size;}
.vp-settings-panel{margin:24px auto;width:calc(100% - 48px);max-width:960px;min-width:0;display:flex;flex-direction:column;background:var(--vp-bg,#14171d);border:1px solid rgba(255,255,255,.09);border-radius:10px;overflow:hidden;min-height:0;}
.vp-settings-header{display:flex;align-items:center;gap:6px;flex:none;padding:12px 16px;border-bottom:1px solid rgba(255,255,255,.08);font-size:12px;}
.vp-settings-title{font-weight:600;}
.vp-settings-spacer{flex:1;}
.vp-settings-body{flex:1;overflow-y:auto;overflow-wrap:anywhere;padding:4px 16px 16px;min-height:0;}
/* 行 = ラベル（左、固定幅）+ 入力（右）。節も hint も無い 1 枚のリスト。 */
.vp-settings-row{display:grid;grid-template-columns:180px minmax(0,1fr);align-items:center;gap:8px 12px;padding:7px 0;border-bottom:1px solid rgba(255,255,255,.05);font-size:11.5px;}
.vp-settings-row:last-child{border-bottom:none;}
.vp-settings-label{font-weight:600;color:rgba(255,255,255,.9);}
.vp-settings-status{font-size:10.5px;opacity:.6;align-self:center;}
.vp-settings-inputrow{display:flex;flex-wrap:wrap;align-items:center;gap:6px;min-width:0;}
.vp-settings-input{flex:1;min-width:0;font:inherit;font-size:11px;padding:4px 7px;border-radius:6px;border:1px solid rgba(255,255,255,.12);background:rgba(255,255,255,.04);color:inherit;}
.vp-settings-input:focus{outline:none;border-color:var(--sb-conn-auto,#FFF76B);}
.vp-settings-btn{flex:0 0 auto;font:inherit;font-size:10.5px;padding:4px 10px;border-radius:6px;border:1px solid rgba(255,255,255,.14);background:rgba(255,255,255,.05);color:inherit;cursor:pointer;}
.vp-settings-btn:hover{background:rgba(255,255,255,.11);}
.vp-settings-btn.primary{border-color:color-mix(in srgb,var(--sb-conn-auto,#FFF76B),transparent 55%);background:color-mix(in srgb,var(--sb-conn-auto,#FFF76B),transparent 88%);}
.vp-settings-btn.primary:hover{background:color-mix(in srgb,var(--sb-conn-auto,#FFF76B),transparent 78%);}
.vp-settings-num{max-width:88px;}
.vp-settings-unit{align-self:center;font-size:10.5px;opacity:.6;}
select.vp-settings-input{cursor:pointer;}
.vp-settings-btn.danger{border-color:rgba(255,74,45,.45);background:rgba(255,74,45,.1);color:#ff8b73;}
.vp-settings-btn.danger:hover{background:rgba(255,74,45,.2);}
.vp-settings-toggle{width:30px;height:17px;flex:0 0 auto;padding:0;border-radius:9px;border:1px solid rgba(255,255,255,.18);background:rgba(255,255,255,.07);cursor:pointer;position:relative;transition:background .12s;}
.vp-settings-toggle.on{background:color-mix(in srgb,var(--sb-conn-auto,#FFF76B),transparent 62%);border-color:color-mix(in srgb,var(--sb-conn-auto,#FFF76B),transparent 45%);}
.vp-settings-toggle.locked{opacity:.45;cursor:not-allowed;}
.vp-settings-knob{position:absolute;top:2px;left:2px;width:11px;height:11px;border-radius:50%;background:rgba(255,255,255,.75);transition:transform .12s;}
.vp-settings-toggle.on .vp-settings-knob{transform:translateX(13px);}
.vp-settings-empty{padding:16px;text-align:center;font-size:11px;opacity:.5;}
/* + メニューと ⌘D：engine × Chat / Console の表。スイッチ = 表示、⌘D のチップ = 起動先（最大 1 つ）。 */
.vp-np{display:flex;flex-direction:column;gap:6px;min-width:0;}
.vp-np-table{border-collapse:collapse;font-size:11px;width:auto;}
.vp-np-table th,.vp-np-table td{padding:3px 10px 3px 0;text-align:left;font-weight:normal;white-space:nowrap;}
.vp-np-table thead th{font-size:10px;opacity:.55;}
.vp-np-table tbody th{color:rgba(255,255,255,.85);}
.vp-np-cell{display:flex;align-items:center;gap:6px;}
.vp-np-na{opacity:.3;padding-left:9px;}
.vp-np-table td.vp-np-move{padding-right:6px;}
.vp-np-arrow{font:inherit;font-size:10px;line-height:1;width:18px;height:18px;padding:0;margin-right:2px;border-radius:4px;border:1px solid rgba(255,255,255,.12);background:rgba(255,255,255,.04);color:inherit;cursor:pointer;}
.vp-np-arrow:hover:not(:disabled){background:rgba(255,255,255,.11);}
.vp-np-arrow:disabled{opacity:.25;cursor:default;}
.vp-np-toggle{width:30px;height:17px;flex:0 0 auto;padding:0;border-radius:9px;border:1px solid rgba(255,255,255,.18);background:rgba(255,255,255,.07);cursor:pointer;position:relative;transition:background .12s;}
.vp-np-toggle.on{background:color-mix(in srgb,var(--sb-conn-auto,#FFF76B),transparent 62%);border-color:color-mix(in srgb,var(--sb-conn-auto,#FFF76B),transparent 45%);}
.vp-np-toggle.on .vp-settings-knob{transform:translateX(13px);}
.vp-np-kbd{font:inherit;font-size:9.5px;line-height:1.4;padding:1px 6px;border-radius:5px;border:1px dashed rgba(255,255,255,.18);background:transparent;color:inherit;opacity:.4;cursor:pointer;}
.vp-np-kbd:hover{opacity:.75;}
.vp-np-kbd.on{opacity:1;border-style:solid;border-color:color-mix(in srgb,var(--sb-conn-auto,#FFF76B),transparent 35%);background:color-mix(in srgb,var(--sb-conn-auto,#FFF76B),transparent 85%);}
@container (max-width:480px){
.vp-settings-panel{margin:8px;width:calc(100% - 16px);}
.vp-settings-row{grid-template-columns:1fr;gap:4px;}
.vp-settings-inputrow>.vp-settings-input{flex-basis:140px;}
}
/* Settings rail の peek = 行への索引（doc 87 §3）。旧 sidebar 下部の ⚙ 行は rail の歯車に移った。 */
.vp-settings-index{flex:1 1 auto;min-height:0;overflow-y:auto;display:flex;flex-direction:column;padding-bottom:8px;}
.vp-settings-index-item{display:block;width:calc(100% - 16px);margin:0 8px;padding:6px 10px;border:0;border-radius:8px;
  background:transparent;color:var(--lg-mute,#5C7A85);font:inherit;font-size:var(--sb-text-hint,12px);text-align:left;cursor:pointer;
  overflow:hidden;text-overflow:ellipsis;white-space:nowrap;}
.vp-settings-index-item:hover{color:var(--lg-hot,#EAFBFF);background:var(--lg-veil-2);}
.vp-settings-index-item[aria-current="page"]{color:var(--lg-hot,#EAFBFF);background:var(--sb-selection-bg);}
`;
