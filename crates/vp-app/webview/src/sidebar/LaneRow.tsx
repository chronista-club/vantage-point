import { pins, pinsReady, setPin } from './midi-pin-store';
import { PIN_COUNT, pinNumberOf } from '../../midi-pins';
import { Show, children, createSignal, onCleanup } from 'solid-js'
import type { JSX } from '@solidjs/web'
import { CreoIcon } from "@chronista-club/creo-ui-icons-web";
import type { LaneInfo } from "../generated/LaneInfo";
import type { SubStatusWire } from "../generated/SubStatusWire";
import type { LaneSessionEntryWire } from "../generated/LaneSessionEntryWire";
import { sidebar } from "./store";
import { ResponsePoint, createAgentActivity } from "./ResponsePoint";
import { createFlip } from "./flip-signal";
import { sessionNow } from "./session-now";
import { activityElapsed, laneDisplayState, rootProgress, LANE_STATE_GLYPH, LANE_STATE_LABEL } from "./lane-progress";
import { clockNow, quietAfterMs, quietLabel } from "./activity-freshness";
import { sessionNowKey } from "../../session-now-bridge";
import { sendIpc } from "./ipc";
import { openContextMenu, type ContextMenuItem } from "./ContextMenu";
import {
	clearLaneDrag,
	commitLaneReorder,
	dragLane,
	laneDropMark,
	setDragLane,
	setLaneDropMark,
	type DropPos,
} from "./dnd";
import {
	isLaneAlive,
	rootModeOf,
	isSubLane,
	laneAddressKey,
	laneBranch,
	laneLabel,
	agentDisplayName,
	agentIcon,
} from "./lane";

function SubMeta(props: { ws: SubStatusWire }) {
	const ahead = () => props.ws.ahead | 0;
	const behind = () => props.ws.behind | 0;
	const dirty = () => props.ws.dirty_count | 0;
	return (
		<span class="vp-lane-meta">
			<Show when={ahead() > 0}>
				<span class="ahead">↑{ahead()}</span>
			</Show>
			<Show when={behind() > 0}>
				<span class="behind">↓{behind()}</span>
			</Show>
			<Show when={dirty() > 0}>
				<span class="dirty">dirty {dirty()}</span>
			</Show>
		</span>
	);
}

function NowLine(props: {
	text: string | undefined;
	lastActivityAt: number | null | undefined;
}) {
	const quiet = () =>
		quietLabel(
			props.lastActivityAt,
			clockNow(),
			quietAfterMs(sidebar.activity?.idle_timeout_minutes),
		);
	return (
		<Show when={props.text}>
			<span
				class={["vp-lane-now", { "is-quiet": !!quiet() }]}

				title={quiet() ? `${quiet()}沈黙 — ${props.text}` : props.text}
			>
				<Show when={quiet()}>
					<span class="vp-lane-now-quiet">⏸{quiet()}</span>
				</Show>
				{props.text}
			</span>
		</Show>
	);
}

export function SessionRow(props: {
	lane: LaneInfo;
	repoPath: string;
	session: LaneSessionEntryWire;
}) {
	const addr = () => laneAddressKey(props.lane);
	const title = () =>
		sidebar.session_titles?.[sessionNowKey(addr(), props.session.key)];
	const nowText = () => sessionNow[sessionNowKey(addr(), props.session.key)];
	const [confirmClose, setConfirmClose] = createSignal(false);
	const canClose = () => !!props.lane.sessions &&
		props.session.key !== props.lane.sessions.root &&
		props.lane.sessions.sessions.some(s => s.key === props.session.key);
	const onSelect = () => {
		document.dispatchEvent(new CustomEvent("vp:session-select", { detail: { lane: addr(), session: props.session.key } }));
		sendIpc({ t: "lane:select", path: props.repoPath, address: addr() });
		window.ipc?.postMessage(JSON.stringify({ t: "conversation:session_focus", lane: addr(), session: props.session.key }));
	};
	return (
		<div
			class="vp-lane-row vp-session-row creo-sidenav-link"
			onClick={onSelect}
		>
			<ResponsePoint lane={props.lane} session={props.session.key} />
			<span class="vp-agent-icon" title={agentDisplayName(props.session.agent)}>
				<CreoIcon name={agentIcon(props.session.agent, false) ?? "ph:robot"} size={14} />
			</span>
			<span class="vp-lane-title is-session" title={title() ?? undefined}>
				{title() ?? agentDisplayName(props.session.agent)}
			</span>
			<span class="vp-lane-right">

				<span class="vp-lane-shortcut" title="セッション番号">#{props.session.key}</span>
				<Show when={canClose()}>
					<button type="button" class="vp-session-close"
						title={`${agentDisplayName(props.session.agent)} #${props.session.key} を終了`}
						aria-label={`${agentDisplayName(props.session.agent)} #${props.session.key} を終了`}
						onBlur={() => setConfirmClose(false)}
						onKeyDown={e => { if (e.key === "Escape") setConfirmClose(false); }}
						onClick={e => {
							e.stopPropagation();
							if (!canClose()) return;
							if (!confirmClose()) { setConfirmClose(true); return; }
							window.ipc?.postMessage(JSON.stringify({ t: "conversation:session_remove", lane: addr(), session: props.session.key }));
							setConfirmClose(false);
						}}>{confirmClose() ? `#${props.session.key} を終了する` : "×"}</button>
				</Show>
			</span>
			<span class="vp-lane-ground">追加セッション · {props.session.mode === "gui" ? "Chat" : "Terminal"}</span>
			<NowLine
				text={nowText()}
				lastActivityAt={props.session.last_activity_at}
			/>
		</div>
	);
}

export function LaneRow(props: {
	lane: LaneInfo;
	repoPath: string;
	connectorClass?: string;
	projectName?: string;
	projectMenuItems?: ContextMenuItem[];
	disclosure?: JSX.Element;
	leading?: JSX.Element;
	trailing?: JSX.Element;
}) {
	// ⚠️ JSX の prop は読むたびに getter が評価される（`disclosure={toggle()}` は読むたびに
	// button を作り直す）。Show の条件と本体で 2 回読まないよう、children() で 1 回に解決する。
	const disclosure = children(() => props.disclosure);
	const addr = () => laneAddressKey(props.lane);
	const isActive = () => sidebar.active_lane_address === addr();
	const isInactive = () => !isLaneAlive(props.lane);
	const isSub = () => isSubLane(props.lane);
	// 番号は handlers.ts の pinTargetOf と同じピンから引く（出どころを 2 箇所に持つと #N と飛び先がずれる）。
	const shortcut = () => pinNumberOf(pins(), addr());
	const canvasUnread = () =>
		!isActive() && (sidebar.canvas_unread?.[addr()] ?? 0) > 0;
	const rootKey = () => props.lane.sessions?.root ?? 1;
	const rootAgent = () => props.lane.sessions?.sessions.find(s => s.key === rootKey())?.agent ?? props.lane.agent;
	const agentActivity = createAgentActivity(props);
	const sessionTitle = () =>
		sidebar.session_titles?.[sessionNowKey(addr(), rootKey())];

	const branch = () => laneBranch(props.lane) ?? (() => {
		const sha = props.lane.sub_status?.last_commit?.match(/^[0-9a-f]{7,40}(?=\s|$)/)?.[0];
		return sha ? `detached @ ${sha}` : null;
	})();
    const [pr, setPr] = createSignal<{branch: string | null; number?: number}>();
    const receivePr = (event: Event) => {
        const detail = (event as CustomEvent).detail;
        if (detail?.lane === addr()) setPr({branch:detail.branch, number:detail.available ? detail.number : undefined});
    };
    document.addEventListener('vp:lane-prs-count', receivePr);
    onCleanup(() => document.removeEventListener('vp:lane-prs-count', receivePr));
    const prNumber = () => pr()?.branch === laneBranch(props.lane) ? pr()?.number : undefined;
	const progress = () => rootProgress(props.lane);
	const displayState = () => laneDisplayState(props.lane, 0,
        rootModeOf(props.lane) === 'gui' ? agentActivity.observedPhase() : agentActivity.phase());
	const statusFlipping = createFlip(displayState);
	const nowText = () => (progress() ? progress()!.now : sessionNow[sessionNowKey(addr(), rootKey())]) ?? LANE_STATE_LABEL[displayState()];
	const rootActivity = () =>
		props.lane.sessions?.sessions?.find((s) => s.key === rootKey())
			?.last_activity_at;
	const isOrigin = () =>
		sidebar.origin_by_repo?.[props.repoPath] === props.lane.address.name;

	// Dead Lane（pid:null）も select を通す: activate_lane 側が on-demand で respawn する。
	const onSelect = () => {
		sendIpc({ t: "lane:select", path: props.repoPath, address: addr() });
	};

	const isDragging = () => dragLane()?.address === addr();
	const dropBefore = () => {
		const m = laneDropMark();
		return m?.address === addr() && m.pos === "before";
	};
	const dropAfter = () => {
		const m = laneDropMark();
		return m?.address === addr() && m.pos === "after";
	};

	const onDragStart = (e: DragEvent) => {
		setDragLane({ path: props.repoPath, address: addr() });
		if (e.dataTransfer) {
			e.dataTransfer.effectAllowed = "move";
			// Firefox は dataTransfer に何か入れないと drag が始まらない。
			e.dataTransfer.setData("text/plain", addr());
		}
		e.stopPropagation();
	};

	const onDragOver = (e: DragEvent & { currentTarget: HTMLElement }) => {
		const dragged = dragLane();
		if (
			dragged == null ||
			dragged.address === addr() ||
			dragged.path !== props.repoPath
		) {
			return;
		}
		e.preventDefault();
		e.stopPropagation();
		if (e.dataTransfer) e.dataTransfer.dropEffect = "move";
		const rect = e.currentTarget.getBoundingClientRect();
		const pos: DropPos =
			e.clientY < rect.top + rect.height / 2 ? "before" : "after";
		const cur = laneDropMark();
		if (cur == null || cur.address !== addr() || cur.pos !== pos) {
			setLaneDropMark({ address: addr(), pos });
		}
	};

	// ガードが真の時だけ止める: repo を lane 行の上で離した時も drop はここで発火するので、
	// 素通しさせないと RepoAccordion.onDrop に届かず repo の並べ替えが無音で失われる。
	const onDrop = (e: DragEvent) => {
		const dragged = dragLane();
		const mark = laneDropMark();
		if (
			dragged != null &&
			mark != null &&
			dragged.address !== addr() &&
			dragged.path === props.repoPath
		) {
			e.preventDefault();
			e.stopPropagation();
			commitLaneReorder(props.repoPath, dragged.address, addr(), mark.pos);
		}
		clearLaneDrag();
	};

	const onContextMenu = (e: MouseEvent) => {
		e.stopPropagation();
		const lane = props.lane;
		const sub = isSubLane(lane);
		const active = isLaneAlive(lane);
		const items: ContextMenuItem[] = [];
		if (pinsReady()) {
			const number = shortcut();
			const free = pins().slots.findIndex((p) => p === null);
			if (number !== null) {
				items.push({
					label: `LPD8 #${number} の登録を解除`,
					icon: "ph:x",
					onSelect: () => setPin(number - 1, null),
				});
			} else if (free >= 0 && free < PIN_COUNT) {
				items.push({
					label: `LPD8 #${free + 1} に登録`,
					icon: "ph:push-pin",
					onSelect: () => setPin(free, { path: props.repoPath, address: addr() }),
				});
			}
		}
		items.push({
			label: "Restart Session（会話は継続）",
			icon: "ph:arrow-clockwise",
			onSelect: () =>
				sendIpc({
					t: "lane:restart",
					path: props.repoPath,
					address: addr(),
				}),
		});
		items.push({
			label: "New Root Conversation（既存の会話は残る）",
			icon: "ph:sparkle",
			onSelect: () =>
				sendIpc({
					t: "lane:new_root",
					path: props.repoPath,
					address: addr(),
				}),
		});
		if (active) {
			items.push({
				label: "Reset Lane",
				icon: "ph:trash",
				danger: true,
				confirm: { label: "もう一度クリックで全会話破棄", icon: "ph:check" },
				onSelect: () =>
					sendIpc({
						t: "lane:restart",
						path: props.repoPath,
						address: addr(),
						fresh: true,
					}),
			});
		}
		if (!isOrigin()) {
			items.push({
				label: "開発起点にする",
				icon: "ph:star",
				onSelect: () =>
					sendIpc({
						t: "lane:set_origin",
						path: props.repoPath,
						address: addr(),
					}),
			});
		}
		if (sub) {
			items.push({
				label: "Delete Sub",
				icon: "ph:trash",
				danger: true,
				confirm: { label: "もう一度クリックで削除", icon: "ph:check" },
				onSelect: () =>
					sendIpc({
						t: "lane:delete",
						path: props.repoPath,
						address: addr(),
					}),
			});
		}
		openContextMenu(props.projectName ?? laneLabel(lane), [...items, ...(props.projectMenuItems ?? [])], e.clientX, e.clientY);
	};

	return (
		<div
			class={["vp-lane-row creo-sidenav-link", {
				active: isActive(),
				inactive: isInactive(),
				sub: isSub(),
				dragging: isDragging(),
				"drop-before": dropBefore(),
				"drop-after": dropAfter(),
			}]}
			data-address={addr()}
			aria-current={isActive() ? "page" : undefined}

			draggable={isSub() ? "true" : "false"}
			onClick={onSelect}
			onContextMenu={onContextMenu}
			onDragStart={onDragStart}
			onDragOver={onDragOver}
			onDrop={onDrop}
			onDragEnd={clearLaneDrag}
		>
			<Show when={disclosure()}>
				<span class="vp-lane-disclosure">{disclosure()}</span>
			</Show>
			<span class={["vp-lane-status", { 'has-error': !!progress()?.error, 'is-flipping': statusFlipping() }]} data-lane-state={displayState()}

                role="img" aria-label={LANE_STATE_LABEL[displayState()]} title={LANE_STATE_LABEL[displayState()]}>
                {LANE_STATE_GLYPH[displayState()]}
            </span>
            <span class="vp-lane-leading">{props.leading}</span>
			<span class="vp-agent-icon" aria-label={agentDisplayName(rootAgent())}>
				<CreoIcon name={agentIcon(rootAgent(), isActive()) ?? "ph:robot"} size={14} />
			</span>
			<span
				class={["vp-lane-title", { "is-fallback": !sessionTitle() }]}

				title={`${agentDisplayName(rootAgent())} · ${sessionTitle() ?? laneLabel(props.lane)}`}
			>
				{isSub() ? (sessionTitle() ?? laneLabel(props.lane)) : (props.projectName ?? props.lane.address.repo)}
			</span>
			<span class="vp-lane-right">

				<Show when={canvasUnread()}>
					<span
						class="vp-lane-notice"
						title="Board に新しい内容が届きました"
					>新着</span>
				</Show>
                <button type="button" class="vp-lane-unread" title="wire inbox を開く"
                    onClick={e => { e.stopPropagation(); window.vpWire?.open(addr()); }}>
                    ✉
                </button>
				<Show when={shortcut()}>
					<span class="vp-lane-shortcut" style={{color:pins().colors[shortcut()! - 1]}} title={`⌘${shortcut()} / LPD8 pad ${shortcut()} / ROTO ${shortcut()}`}>
						#{shortcut()}
					</span>
				</Show>
				{props.trailing}
			</span>
            <span class="vp-lane-elapsed" title="最後の活動からの経過時間">{activityElapsed(rootActivity(), clockNow())}</span>
            <span class="vp-lane-detail" title={props.lane.cwd}>
                <span class="vp-lane-summary" title={nowText()}>{nowText()}</span>
			<Show when={branch() || props.lane.sub_status}>
				<span class="vp-lane-ground vp-lane-git">
					<Show when={branch()}>
						<span class="vp-lane-branch" title={`git branch: ${branch()}`}>
							<CreoIcon name="ph:git-branch" size={10} />
							{branch()}
						</span>
					</Show>
                    <Show when={prNumber()}><span class="vp-lane-pr">#{prNumber()}</span></Show>
					<Show when={props.lane.sub_status}>
						<SubMeta ws={props.lane.sub_status!} />
					</Show>
				</span>
			</Show>
            </span>
		</div>
	);
}
