import {
	For,
	Show,
	createSignal,
	onCleanup,
	onSettled,
} from "solid-js";
import { CreoIcon } from "@chronista-club/creo-ui-icons-web";
import type { RepoPaneState } from "../generated/RepoPaneState";
import { sidebar } from "./store";
import { sendIpc } from "./ipc";
import { openContextMenu, type ContextMenuItem } from "./ContextMenu";
import { isRunningProcess } from "./classify";
import { laneAddressKey, laneConnector, isSubLane } from "./lane";
import type { LaneInfo } from "../generated/LaneInfo";
import { ResponsePoint } from "./ResponsePoint";
import { requestingLaneCount } from './lane-progress';
import { LaneRow, SessionRow } from "./LaneRow";
import { AddSub } from "./AddSub";
import { foldItemCount, foldedSummary, type FoldContent } from "./repo-fold";
import { registerAddSubOpenSetter } from "./directive-state";
import {
	clearDrag,
	commitRepoReorder,
	dragPath,
	dropMark,
	setDragPath,
	setDropMark,
	type DropPos,
} from "./dnd";

function connectorFor(lane: LaneInfo): string {
	return laneConnector(lane, !!sidebar.awaiting_input[laneAddressKey(lane)]);
}

function extraSessionsOf(lane: LaneInfo) {
	const reg = lane.sessions;
	if (!reg) return [];
	return reg.sessions.filter((s) => s.key !== reg.root);
}

function hintFor(
	proc: RepoPaneState,
	laneCount: number,
	subState: string | undefined,
): string | null {
	const s = proc.state;
	if (!s || s === "stopped") {
		return "💤 repo stopped — ▷ で起動";
	}
	if (s === "starting") return "⏳ repo starting…";
	if (s === "stopping") return "⏳ repo stopping…";
	if (s === "error") return "⚠️ repo error — restart で復帰";
	if (laneCount === 0) {
		if (subState === "stalled")
			return "⚠️ lane 接続が停滞 — daemon restart で復帰";
		if (subState === "ready") return "📡 lane なし";
		return "📡 loading lanes…";
	}
	return null;
}

export function RepoAccordion(props: { proc: RepoPaneState }) {
	const lanes = () => sidebar.lanes_by_repo[props.proc.path] ?? [];
	const root = () => lanes().find(l => !isSubLane(l));
	const subs = () => lanes().filter(isSubLane);
	const hint = () =>
		hintFor(
			props.proc,
			lanes().length,
			sidebar.lane_sub_state?.[props.proc.path],
		);
	const presence = () =>
		sidebar.activity.presence?.[props.proc.path] ?? "unregistered";
	const isActiveRepo = () => {
		const a = sidebar.active_lane_address;
		return a != null && lanes().some((l) => laneAddressKey(l) === a);
	};

	const [addSubOpen, setAddSubOpen] = createSignal(false);
	const [addSubPending, setAddSubPending] = createSignal(false);
	onSettled(() => {
		const unreg = registerAddSubOpenSetter(props.proc.path, (open) =>
			setAddSubOpen(open),
		);
		return unreg;
	});

	const isPaused = () => !isRunningProcess(props.proc);

	// repo を Stop しても active_lane_address / lanes_by_repo は残るので、稼働中であることを明示的に AND する。
	const showAddSub = () => isActiveRepo() && !isPaused();

	const foldContent = (): FoldContent => ({
		hint: hint() != null,
		subs: subs().length,
		sessions: [...(root() ? [root()!] : []), ...subs()].reduce((n, l) => n + extraSessionsOf(l).length, 0),
		form: addSubOpen(),
	});
	// 停止中の repo を開くと vp-app が起動を要求する（Resume を通らない auto-spawn）ので、caret で開くことを促さない。
	const isStoppedRepo = () => !props.proc.state || props.proc.state === "stopped";
	const foldable = () => !isStoppedRepo() && foldItemCount(foldContent()) > 0;
	const foldedNote = () => (props.proc.expanded ? null : foldedSummary(foldContent()));

	const projectMenuItems = (): ContextMenuItem[] => {
		const proc = props.proc;
		const items: ContextMenuItem[] = [];
		if (isPaused()) {
			// 停止中 repo の起動も process:restart で兼ねる（restart_process は stop が失敗しても start を試みる）。
			items.push({
				label: "Start repo",
				icon: "ph:play",
				onSelect: () => sendIpc({ t: "process:restart", path: proc.path }),
			});
		} else {
			items.push({
				label: "Restart repo",
				icon: "ph:arrow-clockwise",
				onSelect: () => sendIpc({ t: "process:restart", path: proc.path }),
			});
			if (proc.state === "running") {
				items.push({
					label: "Stop repo",
					icon: "ph:stop",
					onSelect: () => sendIpc({ t: "process:stop", path: proc.path }),
				});
			}
		}
		items.push({
			label: "Delete repo",
			icon: "ph:trash",
			danger: true,
			confirm: { label: "もう一度クリックで削除", icon: "ph:check" },
			onSelect: () => sendIpc({ t: "repo:delete", path: proc.path }),
		});
		return items;
	};

	const onSummaryContextMenu = (e: MouseEvent) => {
		openContextMenu(props.proc.name, projectMenuItems(), e.clientX, e.clientY);
	};

	// draggable は summary でなく project container に付ける: WKWebView では disclosure トグルが
	// mousedown を消費して drag が始まらない。
	const isDragging = () => dragPath() === props.proc.path;
	const dropBefore = () => {
		const m = dropMark();
		return m != null && m.path === props.proc.path && m.pos === "before";
	};
	const dropAfter = () => {
		const m = dropMark();
		return m != null && m.path === props.proc.path && m.pos === "after";
	};

	// dragstart の target は常に draggable 要素なので、直前の mousedown の実 target で summary 由来のドラッグだけを通す。
	let summaryGrabbed = false;
	const onMouseDown = (e: MouseEvent) => {
		const t = e.target as HTMLElement | null;
		summaryGrabbed = t != null && t.closest(".vp-proj-summary") != null;
	};

	const onDragStart = (e: DragEvent) => {
		if (!summaryGrabbed) {
			e.preventDefault();
			return;
		}
		setDragPath(props.proc.path);
		if (e.dataTransfer) {
			e.dataTransfer.effectAllowed = "move";
			// Firefox は dataTransfer に何か入れないと drag が始まらない。
			e.dataTransfer.setData("text/plain", props.proc.path);
		}
	};

	const onDragOver = (e: DragEvent & { currentTarget: HTMLElement }) => {
		const dragged = dragPath();
		if (dragged == null || dragged === props.proc.path) return;
		e.preventDefault();
		if (e.dataTransfer) e.dataTransfer.dropEffect = "move";
		const rect = e.currentTarget.getBoundingClientRect();
		const pos: DropPos =
			e.clientY < rect.top + rect.height / 2 ? "before" : "after";
		const cur = dropMark();
		if (cur == null || cur.path !== props.proc.path || cur.pos !== pos) {
			setDropMark({ path: props.proc.path, pos });
		}
	};

	const onDrop = (e: DragEvent) => {
		e.preventDefault();
		const dragged = dragPath();
		const mark = dropMark();
		if (dragged != null && mark != null && dragged !== props.proc.path) {
			commitRepoReorder(dragged, props.proc.path, mark.pos);
		}
		clearDrag();
	};

	const controls = () => <>
		<span class="vp-lane-count" title={foldedNote() ?? undefined}>
			{lanes().length} lanes
			<Show when={foldedNote() != null && subs().length > 0}>
				<span class="vp-sub-points" aria-label={`sub lane ${subs().length}個`}>
					<For each={subs()}>{lane => <ResponsePoint lane={lane} connectorClass={connectorFor(lane)} compact />}</For>
				</span>
			</Show>
		</span>
		<Show when={requestingLaneCount(lanes()) > 0}>
			<span class="vp-repo-requests" title="要求中の lane">◆ {requestingLaneCount(lanes())}</span>
		</Show>

				<Show when={showAddSub()}>
					<button
						class={["vp-proj-addsub", { open: addSubOpen() }]}

						disabled={addSubPending()}
						title="lane を作る"
						onClick={(e) => {
							e.preventDefault();
							e.stopPropagation();
							setAddSubOpen((v) => !v);
							if (!props.proc.expanded) sendIpc({ t: "process:toggle", path: props.proc.path, expanded: true });
						}}
					>
						<CreoIcon name="ph:plus" size={12} />
					</button>
				</Show>
				<Show when={isPaused()} fallback={
					<button type="button" class="vp-proj-start"
						aria-label={`${props.proc.name} を停止（sub lane を含む）`}
						title="Pause — sub lane を含む repo 全体を停止（daemon を再起動しても止まったまま）"
						disabled={props.proc.state !== "running"}
						onClick={e => { e.stopPropagation(); sendIpc({ t: "process:stop", path: props.proc.path }); }}>
						<CreoIcon name="ph:pause" size={12} />
					</button>
				}>
					<button
						type="button"
						class="vp-proj-start"
						aria-label={`${props.proc.name} を再開`}
						title="Resume — repo を再起動（以後は自動起動に戻る）"
						onClick={(e) => {
							e.preventDefault();
							e.stopPropagation();
							sendIpc({ t: "process:restart", path: props.proc.path });
						}}
					>
						<CreoIcon name="ph:play" size={12} />
					</button>
				</Show>
	</>;
	const toggle = () => <button type="button" class={["vp-proj-toggle", { "is-empty": !foldable() }]}

		aria-label={`${props.proc.name} を${props.proc.expanded ? "折りたたむ" : "展開する"}`}
		aria-expanded={String(props.proc.expanded) as 'true' | 'false'}
		title={isStoppedRepo() ? "停止中 — 再開は ▷（ここで開くと起動を要求します）"
			: !foldable() ? "畳む中身はありません（lead 1 本だけ）"
			: props.proc.expanded ? "配下を畳む" : (foldedNote() ?? "配下を開く")}
		onClick={e => { e.stopPropagation(); sendIpc({ t: "process:toggle", path: props.proc.path, expanded: !props.proc.expanded }); }}>
		<CreoIcon name="ph:caret-right" size={12} class="vp-proj-caret" />
	</button>;
	const point = () => <ResponsePoint disabled={props.proc.state !== "running"} lane={root()} connectorClass={root() ? connectorFor(root()!) : undefined} />;
	return (
		<div class={["vp-proj creo-sidenav-group", { dragging: isDragging(), "drop-before": dropBefore(), "drop-after": dropAfter(), folded: foldedNote() != null }]} data-path={props.proc.path}

			draggable="true" onMouseDown={onMouseDown} onDragStart={onDragStart}
			onDragOver={onDragOver} onDrop={onDrop} onDragEnd={clearDrag}>
			<div class="vp-proj-summary" onContextMenu={onSummaryContextMenu} title={`接続: ${presence()}`}>
				<Show when={!hint() && root()} fallback={<div class="vp-proj-placeholder">{toggle()}{point()}<span class="vp-proj-name">{props.proc.name}</span>{controls()}</div>}>
					<LaneRow lane={root()!} repoPath={props.proc.path} projectName={props.proc.name} projectMenuItems={projectMenuItems()}
						connectorClass={connectorFor(root()!)} disclosure={toggle()} leading={point()} trailing={controls()} />
				</Show>
			</div>
			<div class="vp-proj-content creo-sidenav-list" hidden={!props.proc.expanded}>

				<Show
					when={hint()}
					fallback={
						<>
							<For each={root() ? extraSessionsOf(root()!) : []}>{sess => <SessionRow lane={root()!} repoPath={props.proc.path} session={sess} />}</For>
							<For each={subs()}>
								{(lane) => (
									<>
										<LaneRow
											lane={lane}
											repoPath={props.proc.path}
											connectorClass={connectorFor(lane)}
										/>
										<For each={extraSessionsOf(lane)}>
											{(sess) => (
												<SessionRow
													lane={lane}
													repoPath={props.proc.path}
													session={sess}
												/>
											)}
										</For>
									</>
								)}
							</For>
							<Show when={addSubOpen()}>
								<AddSub
									repoPath={props.proc.path}
									onClose={() => setAddSubOpen(false)}
									onPendingChange={setAddSubPending}
								/>
							</Show>
						</>
					}
				>
					<div class="vp-proj-hint">{hint()}</div>
				</Show>
			</div>
		</div>
	);
}
