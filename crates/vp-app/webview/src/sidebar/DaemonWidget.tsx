/**
 * sidebar 下部の 2 段（doc 58 ③ — 分け方 = アーキテクチャの scope 境界、mako 2026-08-19）:
 *
 * - [`CreoIdRow`] … **creo 段**の住人（cloud scope）。Shell が ACTIONS（BucketList）と
 *   同じ `.vp-creo-zone` に並べる。offline は段ごと dim = creo 依存を名札付きで隔離。
 * - [`MachineStrip`] … **machine 帯**（最下、machine scope = daemon ⚙️ + hub + devices 🧲）。
 *   健康なら 1 行サマリだけ、click で詳細（stats / hub nodes / devices 入口）が展開。
 *   非健康 signal（offline / update あり / 機材譲渡中）はサマリ行にも出す —
 *   「畳んであるから気づけない」を作らない。
 *
 * `ActivitySnapshot`（Rust が 5s 周期で push）を消費する。旧 DaemonWidget
 * （11 行 ≈ 340px 常時表示）はこの 2 export に分解されて退役。
 *
 * engine usage meter（spec mem_1ChMLKCMUvC73JHTLjG3xg）も machine scope の住人なので MachineStrip に
 * 置く: 畳んだ 1 行には最も逼迫しているエンジンの % だけ（`Cdx 95%`、severity で色）、展開すると
 * 5 エンジンのゲージ・窓ごとの %・リセットまでの時間・「更新」ボタン。値は `SidebarState.engine_usage`。
 */
import { For, Show, createSignal, onCleanup } from "solid-js";
import { CreoIcon } from "@chronista-club/creo-ui-icons-web";
import type { EngineUsage } from "../generated/EngineUsage";
import { sidebar } from "./store";
import { sendIpc } from "./ipc";
import { agentDisplayName, agentIcon } from "./lane";
import {
	formatResetIn,
	pctText,
	severityOf,
	summaryWindow,
	usageShortName,
	worstGauge,
} from "./usage";

/** ISO 8601 の `started_at` から相対 uptime 文字列を作る。 */
function formatUptime(iso: string | null | undefined, nowMs: number): string {
	if (!iso) return "—";
	const t = Date.parse(iso);
	if (Number.isNaN(t)) return iso;
	const sec = Math.max(0, Math.floor((nowMs - t) / 1000));
	if (sec < 60) return `${sec}s ago`;
	const m = Math.floor(sec / 60);
	if (m < 60) return `${m}m ago`;
	const h = Math.floor(m / 60);
	return `${h}h ${m % 60}m ago`;
}

/** activity snapshot の共通導出（MachineStrip / CreoIdRow が共用）。 */
export function useActivity() {
	const a = () => sidebar.activity;
	const online = () => a().node_online;
	const summary = () =>
		online()
			? `daemon v${a().daemon_version ?? "?"} — P${a().repo_count} R${a().running_repo_count}`
			: "daemon offline";

	// chronista-hub federation 接続状態（Daemon 行の下に常時表示）。`/api/health` の `hub`:
	// "connected" / "connecting" / "disconnected" / "disabled"、未取得 or 旧 daemon は空文字。
	// connected のみ緑 dot、それ以外は .offline（赤）。disabled / 空 / daemon offline では非表示
	// （federation を使っていない daemon にノイズを出さない）。
	const hub = () => a().hub ?? "";
	const hubConnected = () => hub() === "connected";
	// hub の向こうの available nodes（daemon が 45s 周期 discover で更新、切断で空に戻る）。
	// Hub 行の label に「· N nodes」を足し、行の直下に handle を常時リスト表示する。
	const hubDaemons = () => a().hub_nodes ?? [];
	const hubLabel = () => {
		switch (hub()) {
			case "connected": {
				const n = hubDaemons().length;
				return n > 0
					? `Hub — connected · ${n} daemon${n > 1 ? "s" : ""}`
					: "Hub — connected";
			}
			case "connecting":
				return "Hub — connecting…";
			case "disconnected":
				return "Hub — disconnected";
			default:
				return `Hub — ${hub()}`;
		}
	};
	const showHub = () => online() && hub() !== "" && hub() !== "disabled";
	// hub 接続の auth 状態（`/api/health` の `hub_auth`）: "credentialed" / "anonymous" / 空。
	// 表示の SSOT は file でなく「接続がどう成立したか」— login 済み file があっても接続が
	// 匿名なら Login を出す（再ログイン + 再接続が正しい復旧手順のため）。
	const hubCredentialed = () => (a().hub_auth ?? "") === "credentialed";

	// 宛先ごとの credential 状態（`/api/health` の `auth_targets`、local file の判定）。
	// ⚠️ `hub_auth` とは別物 — あちらは hub 接続の副産物なので **hub を切ると読めない**。
	// こちらは hub と無関係に「creo にログイン済みか」が言えるので、Creo ID 行の根拠になる。
	const authState = (target: string) => a().auth_targets?.[target] ?? "none";
	const creoValid = () => authState("creo") === "valid";
	/** どれか 1 つでも token を持っていれば Creo ID にはログイン済み（identity は共通）。 */
	const signedIn = () => authState("hub") !== "none" || authState("creo") !== "none";


	// Devices 🧲 — machine scope の物理 device。 device 一覧は main area の Devices pane が render、
	// ここ (Daemon レベルの Devices) は pane を開く入口 + 接続 device 数 badge。
	const devices = () => sidebar.devices ?? [];
	const devicesActive = () => sidebar.active_component?.kind === "devices";
	// 艦隊スイッチ（`vp midi off`）で機材を他アプリへ譲っているか。
	//
	// ⚠️ `/api/health` の `services` ではなく **device 一覧そのもの**から導く。sidebar は
	// `services` を一切読んでいないので、そちらに出しても読み手ゼロになる。device 一覧は
	// daemon-device channel で既にリアルタイムに来ているので、新しい配管が要らない。
	const released = () => devices().some((d) => d.hold_reason === "released");
	// VP が実際に掴んでいる台数。「7 台見えているが掴んでいるのは 2 台」を言い分ける
	// （残りは parser 対応外 = 最初から他アプリと取り合っていない）。
	const heldCount = () => devices().filter((d) => d.held).length;

	// in-app update: daemon の定期チェック (起動時 + 24h) が検知した新 release。
	// update_available 時のみ Daemon widget 直下に「更新する」CTA を出す。latest_version は
	// ボタン label + `update:apply` IPC の payload (Rust 側の native ダイアログ文言に使う)。
	const updateAvailable = () => a().update_available;
	// 適用フロー実行中 (AppEvent::UpdateFlowPhase 由来の GUI local 状態、health 由来ではない)。
	const updateApplying = () => a().update_applying;
	const latestVersion = () => a().latest_version ?? undefined;
	// ログイン待ち（browser の callback 待ち）の宛先。GUI local 状態（AppEvent::AuthFlowPhase）。
	// 待っている間は Login ボタンを「キャンセル」にする — browser を閉じても押し直せるように
	// （2026-12-07 mako 報告「ブラウザを閉じるとボタンが反応しなくなる」）。
	const authInFlight = () => a().auth_in_flight ?? null;

	return {
		a,
		online,
		summary,
		hub,
		hubConnected,
		hubDaemons,
		hubLabel,
		showHub,
		hubCredentialed,
		authState,
		creoValid,
		signedIn,
		devices,
		devicesActive,
		released,
		heldCount,
		updateAvailable,
		updateApplying,
		latestVersion,
		authInFlight,
	};
}

/**
 * 認証ボタン 1 個が送る IPC を決める（純関数 — sidebar と設定画面で同じ規則を使う）。
 *
 * - その宛先がログイン待ちなら **キャンセル**（待てる席は 1 つなので宛先は付けない）
 * - 認証済みならログアウト、それ以外はログイン（別宛先の待機中に押した場合は Rust 側が張り替える）
 */
export function authAction(
	inFlight: string | null,
	target: "hub" | "creo",
	valid: boolean,
): { t: "auth:cancel" } | { t: "auth:logout" | "auth:login"; target: "hub" | "creo" } {
	if (inFlight === target) return { t: "auth:cancel" };
	return valid ? { t: "auth:logout", target } : { t: "auth:login", target };
}

/**
 * Creo ID 行（doc 57 Phase 2 → doc 58 ③ で creo 段へ）— **identity の席**。
 * hub とは独立（identity は 1 つ、token は宛先ごと、service はそれを使う側）。
 */
export function CreoIdRow() {
	const v = useActivity();
	return (
		<Show when={v.online()}>
			<div
				class="vp-daemon-summary"
				title="Creo ID — VP の identity。token は宛先ごとに 1 本ずつ持つ"
			>
				<span
					class={["vp-daemon-dot", { offline: !v.signedIn() }]}

					title={`hub: ${v.authState("hub")} / creo: ${v.authState("creo")}`}
				/>
				<span class="vp-daemon-line">
					Creo ID{v.signedIn() ? "" : " — signed out"}
				</span>
				{/* creo（ACTIONS の同期先）の席。hub と独立に張り替えられる。 */}
				<button
					type="button"
					class="vp-hub-auth-btn"
					data-auth-target="creo"
					title={
						v.authInFlight() === "creo"
							? "ブラウザで認証待ち中 — クリックでキャンセル"
							: v.creoValid()
								? "creo-memories の認証を解除する（ACTIONS の同期が止まる）"
								: "creo-memories にログインする（Creo ID の session があれば素通りする）"
					}
					onClick={(e) => {
						e.stopPropagation();
						sendIpc(authAction(v.authInFlight(), "creo", v.creoValid()));
					}}
				>
					{v.authInFlight() === "creo" ? "待機中… ×" : v.creoValid() ? "creo ✓" : "creo"}
				</button>
			</div>
		</Show>
	);
}

/**
 * machine 帯（doc 58 ③）— daemon ⚙️ + hub + devices 🧲 の 1 行サマリ + click 展開。
 */
export function MachineStrip() {
	const v = useActivity();
	// uptime 表示を 30s 周期で tick させる (started_at は不変なので時計側を signal 化)。
	// ⚠️ useActivity ではなくここに置く — now() の読み手は本 component の uptime 行だけで、
	// CreoIdRow にまで timer を張るのは無駄 (review 2026-08-19)。
	const [now, setNow] = createSignal(Date.now());
	const timer = setInterval(() => setNow(Date.now()), 30_000);
	onCleanup(() => clearInterval(timer));
	return (
		<details class="vp-daemon vp-machine-strip">
			<summary class="vp-daemon-summary">
				<span class={["vp-daemon-dot", { offline: !v.online() }]}  />
				<span class="vp-daemon-line">{v.summary()}</span>
				{/* 非健康 signal は畳んでいても見える（サマリ行の右端に集約） */}
				<Show when={v.showHub() && !v.hubConnected()}>
					<span class="vp-machine-flag" title={v.hubLabel()}>hub!</span>
				</Show>
				<Show when={v.released()}>
					<span class="vp-machine-flag" title="vp midi off で機材を他アプリへ譲っています">譲渡中</span>
				</Show>
				<Show when={v.online() && v.updateAvailable()}>
					<span class="vp-machine-flag update" title={`v${v.latestVersion() ?? "?"} が利用可能`}>
						<CreoIcon name="ph:arrow-circle-up" size={12} />
					</span>
				</Show>
				<Show when={worstGauge(sidebar.engine_usage)}>
					{(g) => (
						<span
							class={`vp-usage-chip ${g().severity}`}
							title="最も逼迫しているエンジンの使用率（展開で 5 エンジンの内訳）"
						>
							{g().short} {pctText(g().pct ?? 0)}%
						</span>
					)}
				</Show>
			</summary>

			<div class="vp-daemon-detail">
				<div class="vp-daemon-stat">
					<span class="k">version</span>
					<span class="v">{v.a().daemon_version ?? "—"}</span>
				</div>
				<div class="vp-daemon-stat">
					<span class="k">uptime</span>
					<span class="v">
						<Show when={v.online()} fallback="—">
							{formatUptime(v.a().daemon_started_at, now())}
						</Show>
					</span>
				</div>
				<div class="vp-daemon-stat">
					<span class="k">repos</span>
					<span class="v">{v.a().repo_count}</span>
				</div>
				<div class="vp-daemon-stat">
					<span class="k">running</span>
					<span class="v">{v.a().running_repo_count}</span>
				</div>
			</div>

			<UsagePanel now={now()} />

			<Show when={v.online() && v.updateAvailable()}>
				<div
					class={["vp-daemon-update", { applying: v.updateApplying() }]}

					title={
						v.updateApplying()
							? "更新を適用しています…"
							: `v${v.latestVersion() ?? "?"} が利用可能です。クリックで更新します`
					}
					onClick={() => {
						if (v.updateApplying()) return;
						const ver = v.latestVersion();
						if (ver) sendIpc({ t: "update:apply", version: ver });
					}}
				>
					<CreoIcon name="ph:arrow-circle-up" size={14} />
					<span class="vp-daemon-update-label">
						{v.updateApplying() ? "更新中…" : "更新する"}
					</span>
					<Show when={v.latestVersion()}>
						<span class="vp-daemon-update-ver">v{v.latestVersion()}</span>
					</Show>
				</div>
			</Show>

			<Show when={v.showHub()}>
				<div
					class="vp-daemon-summary"
					title={`chronista-hub federation: ${v.hub()}`}
				>
					<span class={["vp-daemon-dot", { offline: !v.hubConnected() }]}  />
					<span class="vp-daemon-line">{v.hubLabel()}</span>
					<button
						type="button"
						class="vp-hub-auth-btn"
						data-auth-target="hub"
						title={
							v.authInFlight() === "hub"
								? "ブラウザで認証待ち中 — クリックでキャンセル"
								: v.hubCredentialed()
									? "Creo ID からログアウトする（hub 接続は匿名に落ちる）"
									: "Creo ID にログインする（browser で認証 → hub 接続に即反映）"
						}
						onClick={(e) => {
							e.stopPropagation();
							sendIpc(authAction(v.authInFlight(), "hub", v.hubCredentialed()));
						}}
					>
						{v.authInFlight() === "hub" ? "Cancel" : v.hubCredentialed() ? "Logout" : "Login"}
					</button>
				</div>
				<Show when={v.hubConnected() && v.hubDaemons().length > 0}>
					<div class="vp-hub-nodes">
						<For each={v.hubDaemons()}>
							{(w) => (
								<div
									class="vp-hub-daemon"
									title={`${w.node_id ? `${w.handle} (${w.node_id})` : w.handle} — ${w.connected ? "connected" : "offline (stale registry entry)"}`}
								>
									<span
										class={["vp-hub-daemon-dot", { offline: !w.connected }]}

									/>
									<span class="k">{w.handle}</span>
									<Show when={w.endpoints_count > 0}>
										<span class="v">{w.endpoints_count} ep</span>
									</Show>
								</div>
							)}
						</For>
					</div>
				</Show>
			</Show>

			<div class="vp-devices">
				<div
					class={["vp-agent-row", { active: v.devicesActive() }]}

					onClick={() =>
						sendIpc({ t: "stand:select", path: "", kind: "devices" })
					}
				>
					<span class="vp-agent-icon">
						<CreoIcon
							name={agentIcon("devices", v.devicesActive()) ?? "ph:magnet"}
							size={14}
						/>
					</span>
					<span class="vp-agent-title">{agentDisplayName("devices")}</span>
					<Show when={v.released()}>
						<span
							class="vp-agent-badge released"
							title="vp midi off で機材を他アプリへ譲っています（`vp midi on` で戻す）"
						>
							譲渡中
						</span>
					</Show>
					<Show when={v.devices().length > 0}>
						<span
							class="vp-agent-badge"
							title={`${v.heldCount()} 台を掴んでいます（見えている ${v.devices().length} 台のうち）`}
						>
							{v.heldCount()}/{v.devices().length}
						</span>
					</Show>
				</div>
			</div>
		</details>
	);
}

/**
 * engine usage meter の展開部 — 5 エンジンのゲージと窓ごとの内訳、「更新」ボタン。
 *
 * 「更新」は daemon に refresh を上げるだけ（結果は push で届く）。grok は MCP server まで立ち上がる
 * ので daemon はこのボタン（と tray の Refresh Usage）の時だけ問い合わせる。連打は daemon がまとめる。
 */
function UsagePanel(props: { now: number }) {
	const snapshot = () => sidebar.engine_usage ?? null;
	return (
		<div class="vp-usage">
			<div class="vp-usage-head">
				<span class="k">usage</span>
				<button
					type="button"
					class="vp-hub-auth-btn vp-usage-refresh"
					title="5 エンジンの usage を取り直す（grok はこのボタンの時だけ問い合わせる）"
					onClick={(e) => {
						e.stopPropagation();
						sendIpc({ t: "usage:refresh" });
					}}
				>
					更新
				</button>
			</div>
			<Show
				when={snapshot()}
				fallback={<div class="vp-usage-empty">— daemon から未着</div>}
			>
				{(snap) => (
					<For each={snap().engines}>
						{(usage) => <UsageEngineRow usage={usage} now={props.now} />}
					</For>
				)}
			</Show>
		</div>
	);
}

/** 1 エンジン分: 代表の枠のゲージ + 窓ごとの行（部分枠は 1 段静かに）+ 取得失敗の理由。 */
function UsageEngineRow(props: { usage: EngineUsage; now: number }) {
	const main = () => summaryWindow(props.usage);
	const severity = () => {
		const w = main();
		return w ? severityOf(w) : "normal";
	};
	const title = () =>
		[
			props.usage.engine,
			props.usage.plan ? `plan: ${props.usage.plan}` : null,
			props.usage.tier ? `tier: ${props.usage.tier}` : null,
			`取得: ${props.usage.source}`,
			props.usage.error ? `直近の失敗: ${props.usage.error}` : null,
		]
			.filter(Boolean)
			.join(" · ");
	return (
		<div class="vp-usage-engine">
			<div class="vp-usage-row" title={title()}>
				<span class="vp-usage-name">{usageShortName(props.usage.engine)}</span>
				<span class="vp-usage-bar">
					<span
						class={`vp-usage-fill ${severity()}`}
						style={{ width: `${main()?.used_pct ?? 0}%` }}
					/>
				</span>
				<span class={`vp-usage-pct ${severity()}`}>
					{main() ? `${pctText(main()!.used_pct)}%` : "—"}
				</span>
			</div>
			<For each={props.usage.windows}>
				{(w) => (
					<div class={["vp-usage-window", { scoped: w.scope !== null }]} >
						<span class="k">{w.label}</span>
						<span class={`v ${severityOf(w)}`}>
							{pctText(w.used_pct)}%
							{w.resets_at_ms !== null ? ` · ${formatResetIn(w.resets_at_ms, props.now)}` : ""}
						</span>
					</div>
				)}
			</For>
			<Show when={props.usage.windows.length === 0 && props.usage.error}>
				{(error) => (
					<div class="vp-usage-error" title={error()}>
						{error()}
					</div>
				)}
			</Show>
		</div>
	);
}
