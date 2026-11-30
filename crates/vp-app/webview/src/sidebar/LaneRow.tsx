/**
 * Lane (Main / Sub) 1 行の描画 component。
 *
 * v1.0 柱 2。 旧 SIDEBAR_HTML の `.vp-lane-row` 構築ロジックを SolidJS に port。
 * 描画 (PR-2): agent icon / label / sub git meta / awaiting dot / mailbox icon /
 * session title (2 行目)。 click 選択 (PR-3): row click → `lane:select` IPC で
 * main area を当該 Lane に切り替え。 右クリック操作 (restart / delete) は
 * ContextMenu に集約 (VP-204 PR-1)。
 */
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

/** Sub Lane の git 状態を右端に小さく表示 (= dirty / ahead-behind の signal のみ、
 *  merged ラベルは noise なので omit)。 ミニマム表示 (2026-05-30)。
 *  branch 名は 2026-10-02 に地の行 (`.vp-lane-ground`) へ、root 含む全 lane で復活。 */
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

/**
 * 「今なにを」1 行 + 沈黙時間（quiet）。SessionRow と lane 行の共通描画。
 *
 * quiet は **now-line が出ている行にだけ**付ける — 「進行を名乗ったまま活動が無い」だけが
 * 異常のサイン（idle な行の沈黙は正常なので語らない）。閾値・経過は client 時計で導く
 * （activity-freshness.ts — server は last_activity_at の事実だけ運ぶ）。
 */
function NowLine(props: {
	text: string | undefined;
	lastActivityAt: number | null | undefined;
}) {
	// 閾値は daemon の settings.kdl 由来（doc 59 P3）。client 側に定数を持たないので、
	// 「engine を落とす猶予」と「⏸ を出す閾値」が構造的に同じ値になる。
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

/**
 * 相部屋の非 root session 行（doc 58 ②-b — 行 = session）。
 *
 * 場所ラベル（lane 名）は**出さない** — 直前の root 行と同じ場所であることを省略が
 * 語る（同じ場所 = 並列、を型で示す。doc 58 §2）。出すのは働き手の identity
 * （agent icon + title / #key）と進行（now-line）だけ。
 *
 * state dot は描かない: session 単位の flow_state は wire に無く、憶測で既定を
 * 描かない（LaneRow の isOrigin と同じ流儀）。データが載ったら足す。
 */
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
			{/* fallback は agent 表示名 — 右端の #key と重複させない（実機 2026-08-19）。 */}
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
	/** daemon-derived state class, rendered as Japanese text. */
	connectorClass?: string;
	projectName?: string;
	projectMenuItems?: ContextMenuItem[];
	/** 行の最左に置く開閉 caret（lead 行 = RepoAccordion だけが渡す）。sub 行は持たない。 */
	disclosure?: JSX.Element;
	leading?: JSX.Element;
	trailing?: JSX.Element;
}) {
	// ⚠️ JSX の prop は読むたびに getter が評価される（`disclosure={toggle()}` は読むたびに
	// button を作り直す）。Show の条件と本体で 2 回読まないよう、children() で 1 回に解決する。
	const disclosure = children(() => props.disclosure);
	const addr = () => laneAddressKey(props.lane);
	const isActive = () => sidebar.active_lane_address === addr();
	// F.8 B Convergent: Pane (Conversation) 不在 = pid:null は Dead Lane (spawn 失敗)、 dim 表示。
	const isInactive = () => !isLaneAlive(props.lane);
	const isSub = () => isSubLane(props.lane);
	/**
	 * この lane を登録しているピン番号 = `⌘N` / `⌘ hold l` / LPD8 pad N の番号（doc 81）。
	 * 登録していない lane は番号を持たない。sub lane も登録できる。
	 *
	 * ⚠️ **`handlers.ts` の宛先（`pinTargetOf`）と同じピンを引く**。番号の出どころを 2 箇所に持つと、
	 * 見えている `#N` と飛び先がずれる（旧: CURRENTs の並び順で root lane に振っていた）。
	 */
	const shortcut = () => pinNumberOf(pins(), addr());
	// mailbox inbox: entry がある Lane のみ icon 表示 (mailbox infra が active)。
	const inbox = () => sidebar.lane_inboxes?.[addr()];
	// Canvas (board) 着信 badge (bug: canvas 可観測性 D): 現在 active でない lane に show が
	// 届くと点灯。 awaiting(magenta = 用事)とは別語彙の「絵が届いた」 info 信号で、
	// active 化 (行 click) で reset される。
	// isInactive は見ない: canvas 着信は「絵が届いた」事実で、lane の claude の生死とは無関係
	// (dead lane に届いた content も気付かせる。awaiting=入力待ちが alive 前提なのとは意味論が違う)。
	const canvasUnread = () =>
		!isActive() && (sidebar.canvas_unread?.[addr()] ?? 0) > 0;
	// この lane の root session key（registry 欠落 = 旧 wire / boot 窓は 1 に倒す —
	// Rust 側 ResolveSessionTitles の fallback と同じ既定）。
	const rootKey = () => props.lane.sessions?.root ?? 1;
	const rootAgent = () => props.lane.sessions?.sessions.find(s => s.key === rootKey())?.agent ?? props.lane.agent;
	const agentActivity = createAgentActivity(props);
	// cc `/rename` の custom-title。doc 58 ②-c で鍵が session 単位（`{address}#{session}`、
	// now-line と同じ sessionNowKey 形）になった。lane 行は root session の分を出す。
	const sessionTitle = () =>
		sidebar.session_titles?.[sessionNowKey(addr(), rootKey())];
	// 地 (ground): cwd を repo root 起点の差分に畳む。 絶対 path は repo が持つので
	// lane は offset だけを名乗る。 main は差分ゼロ = "" → 行ごと出さない。

	// 地 (ground) の 2 つ目: ブランチ。root も含む全 lane に出す (mako 2026-10-02)。
	const branch = () => laneBranch(props.lane) ?? (() => {
		const sha = props.lane.sub_status?.last_commit?.match(/^[0-9a-f]{7,40}(?=\s|$)/)?.[0];
		return sha ? `detached @ ${sha}` : null;
	})();
	// 「今なにを」(doc 58 ②-a): 行 = lane の間は **root session の分**を出す
	// （代表 = 役職、doc 54。②-b で行 = session に割れたら session ごとになる）。
    const [pr, setPr] = createSignal<{branch: string | null; number?: number}>();
    const receivePr = (event: Event) => {
        const detail = (event as CustomEvent).detail;
        if (detail?.lane === addr()) setPr({branch:detail.branch, number:detail.available ? detail.number : undefined});
    };
    document.addEventListener('vp:lane-prs-count', receivePr);
    onCleanup(() => document.removeEventListener('vp:lane-prs-count', receivePr));
    const prNumber = () => pr()?.branch === laneBranch(props.lane) ? pr()?.number : undefined;
	const progress = () => rootProgress(props.lane);
	const displayState = () => laneDisplayState(props.lane, inbox()?.unread_count ?? 0,
        rootModeOf(props.lane) === 'gui' ? agentActivity.observedPhase() : agentActivity.phase());
	// ④ 状態が変わった瞬間だけバッジを 1 回 prism flip させる（mount 時の値では回さない）
	const statusFlipping = createFlip(displayState);
	const nowText = () => (progress() ? progress()!.now : sessionNow[sessionNowKey(addr(), rootKey())]) ?? LANE_STATE_LABEL[displayState()];
	// quiet 判定の活動時刻も root session の分（roster の last_activity_at）。
	const rootActivity = () =>
		props.lane.sessions?.sessions?.find((s) => s.key === rootKey())
			?.last_activity_at;
	// doc 44 D4: 開発起点 lane か。真実源は Repo Host の帳簿で、lanes snapshot の
	// `origin` として届く (= lane 自身は役割を持たない、P2 のフラット化)。
	// 未着 (起動直後 / 旧 server) は undefined → star を出さない。憶測で既定を描かない。
	const isOrigin = () =>
		sidebar.origin_by_repo?.[props.repoPath] === props.lane.address.name;

	// row click → main area を当該 Lane に切り替え。 Dead Lane (pid:null) も select を通す:
	// activate_lane 側の maybe_respawn_dead_lane が on-demand で respawn し、 PtySlot 生成後に
	// main area が追随する。 旧 early-return は「pid:null を select すると WS 1006 → reconnect
	// loop」を防ぐガードだったが、 その後 demand-driven pump (PtySlot 無なら graceful no_lane) と
	// on-demand respawn が入り、 ガードが respawn 経路そのものを握り潰す本末転倒になっていたため撤廃 (BUG#2)。
	const onSelect = () => {
		sendIpc({ t: "lane:select", path: props.repoPath, address: addr() });
	};

	// ── 並べ替え D&D (doc 44 §12) ────────────────────────────────────────
	// repo accordion の D&D と同じ「行の上半分 = 手前 / 下半分 = 後ろ」規約。
	// 落とせるのは **同じ repo の lane 同士**だけ (帳簿は repo ごとに 1 本)。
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
		// repo accordion の dragstart を巻き込まない (lane 行から掴んだら lane の
		// 並べ替え。 RepoAccordion 側も summary 由来しか通さない guard を持つ)。
		e.stopPropagation();
	};

	const onDragOver = (e: DragEvent & { currentTarget: HTMLElement }) => {
		const dragged = dragLane();
		// 自分自身 / 別 repo / ドラッグ中でない → drop を許可しない。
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

	// ⚠️ ガードが真の時**だけ** preventDefault / stopPropagation する（onDragOver と同じ順序）。
	// 無条件に止めると、**repo を drag して lane 行の上で離した時**に drop がここで
	// 消える: HTML5 DnD の drop はポインタ直下の要素（= lane 行）で発火し、祖先の
	// `<details>` が dragover で preventDefault していても発火先は変わらない。
	// つまり lane drag 中でなくても onDrop はここに来るので、素通しさせないと
	// `RepoAccordion.onDrop` に届かず repo の並べ替えが無音で失われる。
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

	// 右クリック → context menu。 Lane 操作は ContextMenu に一本化 (VP-204 PR-1 で
	// inline hover ボタンを撤去)。 操作対象が無い Lane (inactive Main — repo 削除は
	// PR-2) は items 空 → openContextMenu が no-op。
	const onContextMenu = (e: MouseEvent) => {
		e.stopPropagation();
		const lane = props.lane;
		const sub = isSubLane(lane);
		// dim 表示 (isInactive) と同じ述語を使う — 生死判定を 2 箇所に散らさない。
		const active = isLaneAlive(lane);
		const items: ContextMenuItem[] = [];
		if (pinsReady()) {
			// 登録済みなら解除、未登録なら空いている最初の枠に登録（並べ替えはピン帯の枠 click で）。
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
		// doc 39 §8.4 提案 1: Restart / Respawn は同一動作（lane:restart、fresh なし = 実体を
		// 立て直して会話は resume で継続）なのに生死でラベルが割れていた。1 語に統一し、
		// 「Restart = 新しく始まる」と誤読される語感を（会話は継続）で打ち消す。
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
		// doc 39 §8.4 提案 2: 新しい root conversation を始める（非破壊）。backend の
		// conversation_session_new_root（呼び手ゼロで残存していた verb）への唯一の口。
		// 旧 root の会話は session として残る — 直下の Reset Lane（全部消す）との強弱が
		// 並びで読めるのが配置の要点。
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
			// doc 39 §1: Reset Lane (fresh=true) — 全 session store + registry 破棄の破壊的動詞。
			// 旧 "New Main Session"。日常の「新しい会話を始める」は ✨ New / New Root
			//（非破壊）に移り、こちらは「lane を素に戻す」最終手段として 2-click 確認に退避した。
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
		// doc 44 D4/D5: 開発起点の再指定。**何も動かない** (cwd も active lane も engine も
		// そのまま) ので確認は挟まない — 取り消しは別 lane を指すだけ。
		// 既に起点の lane には出さない (押しても何も起きない項目を並べない)。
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
			// delete は破壊的 (PTY kill + tmux kill + workspace dir 削除) なので 2-click 確認。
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
			{/* 右端ブロック: state 文字 → notice → mailbox → #N (末尾固定) */}
			<span class="vp-lane-right">

				<Show when={canvasUnread()}>
					<span
						class="vp-lane-notice"
						title="Board に新しい内容が届きました"
					>新着</span>
				</Show>
                <Show when={inbox()}>
                    <button type="button" class="vp-lane-unread" title="wire inbox を開く"
                        onClick={e => { e.stopPropagation(); window.vpWire?.open(addr()); }}>
                        {inbox()!.unread_count > 0 ? inbox()!.unread_count : "✉"}
                    </button>
                </Show>
				{/* Index: ピン #N（= ⌘N / LPD8 pad N）。登録した lane の行だけが持つ（doc 81）。
				    一番右 = 行末尾に固定（mako 2026-08-19）— badge 群の増減で位置が揺れない。
				    ⚠️ 番号の出どころはピン一本（`pinNumberOf`）— handlers.ts の宛先と同じピン。 */}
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
