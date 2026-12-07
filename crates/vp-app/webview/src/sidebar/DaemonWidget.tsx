import { For, Show, createSignal, onCleanup } from "solid-js";
import { CreoIcon } from "@chronista-club/creo-ui-icons-web";
import type { EngineUsage } from "../generated/EngineUsage";
import { sidebar } from "./store";
import { sendIpc } from "./ipc";
import { agentDisplayName, agentIcon } from "./lane";
import { gearBadge } from "../../devices";
import {
	formatResetIn,
	pctText,
	severityOf,
	summaryWindow,
	usageShortName,
	worstGauge,
} from "./usage";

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

export function useActivity() {
	const a = () => sidebar.activity;
	const online = () => a().node_online;
	const summary = () =>
		online()
			? `daemon v${a().daemon_version ?? "?"} — P${a().repo_count} R${a().running_repo_count}`
			: "daemon offline";

	const hub = () => a().hub ?? "";
	const hubConnected = () => hub() === "connected";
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
	const hubCredentialed = () => (a().hub_auth ?? "") === "credentialed";

	// hub_auth は hub 接続の副産物で hub を切ると読めない。Creo ID のログイン判定は hub と無関係な auth_targets で行う。
	const authState = (target: string) => a().auth_targets?.[target] ?? "none";
	const creoValid = () => authState("creo") === "valid";
	const signedIn = () => authState("hub") !== "none" || authState("creo") !== "none";


	const devicesActive = () => sidebar.devices_active;
	const deviceBadge = () => gearBadge(sidebar.devices ?? []);

	const updateAvailable = () => a().update_available;
	const updateApplying = () => a().update_applying;
	const latestVersion = () => a().latest_version ?? undefined;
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
		devicesActive,
		deviceBadge,
		updateAvailable,
		updateApplying,
		latestVersion,
		authInFlight,
	};
}

export function authAction(
	inFlight: string | null,
	target: "hub" | "creo",
	valid: boolean,
): { t: "auth:cancel" } | { t: "auth:logout" | "auth:login"; target: "hub" | "creo" } {
	if (inFlight === target) return { t: "auth:cancel" };
	return valid ? { t: "auth:logout", target } : { t: "auth:login", target };
}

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

export function MachineStrip() {
	const v = useActivity();
	const [now, setNow] = createSignal(Date.now());
	const timer = setInterval(() => setNow(Date.now()), 30_000);
	onCleanup(() => clearInterval(timer));
	return (
		<details class="vp-daemon vp-machine-strip">
			<summary class="vp-daemon-summary">
				<span class={["vp-daemon-dot", { offline: !v.online() }]}  />
				<span class="vp-daemon-line">{v.summary()}</span>
				<Show when={v.showHub() && !v.hubConnected()}>
					<span class="vp-machine-flag" title={v.hubLabel()}>hub!</span>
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

					onClick={() => sendIpc({ t: "devices:select" })}
				>
					<span class="vp-agent-icon">
						<CreoIcon
							name={agentIcon("devices", v.devicesActive()) ?? "ph:magnet"}
							size={14}
						/>
					</span>
					<span class="vp-agent-title">{agentDisplayName("devices")}</span>
					<Show when={v.deviceBadge()}>
						{(badge) => (
							<span
								class="vp-agent-badge"
								title={`VP で使用中 ${badge().held} 台（lnx に接続中の ${badge().present} 台のうち）`}
							>
								{badge().held}/{badge().present}
							</span>
						)}
					</Show>
				</div>
			</div>
		</details>
	);
}

// grok は問い合わせで MCP server まで立ち上がるので、daemon はこのボタン（と tray）の時だけ usage を問い合わせる。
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
