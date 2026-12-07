import { For, Show, createMemo, createSignal, flush, onCleanup } from "solid-js";
import { render } from "@solidjs/web";
import { boardKeyOf, CODE_PANE_REF } from "./lane-panes";
import { toggleCodeOpen } from "./code-view";

export interface Entry {
	rel_path: string;
	kind: "dir" | "file";
	size?: number;
}

export type FilePayload = { text?: string; error?: string };

interface DisplayItem {
	entry: Entry;
	depth: number;
}

export function fuzzyScore(q: string, path: string): number | null {
	if (!q) return 0;
	const ql = q.toLowerCase();
	const pl = path.toLowerCase();
	const basenameStart = pl.lastIndexOf("/") + 1;
	let qi = 0;
	let score = 0;
	let prev = -2;
	for (let i = 0; i < pl.length && qi < ql.length; i++) {
		if (pl[i] === ql[qi]) {
			score += 10;
			if (i === prev + 1) score += 8;
			if (i >= basenameStart) score += 5;
			const before = i === 0 ? "/" : pl[i - 1];
			if (before === "/" || before === "-" || before === "_" || before === ".") {
				score += 3;
			}
			prev = i;
			qi++;
		}
	}
	return qi === ql.length ? score : null;
}

export function buildTreeView(
	all: Entry[],
	expandedSet: Set<string>,
): DisplayItem[] {
	const out: DisplayItem[] = [];
	for (const entry of all) {
		const parts = entry.rel_path.split("/");
		let visible = true;
		for (let i = 1; i < parts.length; i++) {
			const ancestor = parts.slice(0, i).join("/");
			if (!expandedSet.has(ancestor)) {
				visible = false;
				break;
			}
		}
		if (!visible) continue;
		out.push({ entry, depth: parts.length - 1 });
	}
	return out;
}

export function buildFuzzyView(all: Entry[], q: string): DisplayItem[] {
	const scored: { entry: Entry; score: number }[] = [];
	for (const entry of all) {
		if (entry.kind !== "file") continue;
		const s = fuzzyScore(q, entry.rel_path);
		if (s !== null) scored.push({ entry, score: s });
	}
	scored.sort((a, b) => b.score - a.score);
	return scored.slice(0, 100).map(({ entry }) => ({ entry, depth: 0 }));
}

export function gutterFor(text: string): string {
	const n = text === "" ? 1 : text.split("\n").length;
	let out = "";
	for (let i = 1; i <= n; i++) out += i === n ? `${i}` : `${i}\n`;
	return out;
}

function sendIpc(msg: Record<string, unknown>): void {
	const ipc = (
		window as unknown as { ipc?: { postMessage(m: string): void } }
	).ipc;
	if (!ipc) return;
	try {
		ipc.postMessage(JSON.stringify(msg));
	} catch {
	}
}

export interface CodePaneController {
	setLane(address: string | null): void;
	handleEntries(lane: string, entries: Entry[], truncated: boolean): void;
	handleFile(lane: string, relPath: string, payload: FilePayload): void;
}

export function mountCodePane(host: HTMLElement): CodePaneController {
	const [lane, setLaneSignal] = createSignal<string | null>(null);
	const [entries, setEntries] = createSignal<Entry[]>([]);
	const [truncated, setTruncated] = createSignal(false);
	const [loading, setLoading] = createSignal(false);
	const [query, setQuery] = createSignal("");
	const [expanded, setExpanded] = createSignal<Set<string>>(new Set());
	const [selectedIndex, setSelectedIndex] = createSignal(0);
	// root auto-expand の 1-shot flag。open のたびに arm し初回 entries で消費する（後着 result が user の expand を上書きしないため）。
	const [pendingAutoExpand, setPendingAutoExpand] = createSignal(true);
	const [openedPath, setOpenedPath] = createSignal<string | null>(null);
	const [payload, setPayload] = createSignal<FilePayload | null>(null);

	let inputRef: HTMLInputElement | undefined;
	let listRef: HTMLDivElement | undefined;

	const view = createMemo<DisplayItem[]>(() =>
		query()
			? buildFuzzyView(entries(), query())
			: buildTreeView(entries(), expanded()),
	);

	const demand = (): void => {
		const addr = lane();
		if (addr === null) return;
		setLoading(true);
		setPendingAutoExpand(true);
		sendIpc({ t: "code:list", lane: addr });
		// WKWebView では動的表示直後の focus が効かないことがある（旧 FileExplorer の慣行）。
		setTimeout(() => inputRef?.focus(), 0);
	};

	const onViewEvent = (e: Event): void => {
		const d = (e as CustomEvent<{ lane: string; open: boolean }>).detail;
		const addr = lane();
		if (addr === null || d.lane !== boardKeyOf(addr)) return;
		if (d.open) demand();
	};
	document.addEventListener("vp:code-view", onViewEvent);
	onCleanup(() => document.removeEventListener("vp:code-view", onViewEvent));

	const openFile = (relPath: string): void => {
		const addr = lane();
		if (addr === null) return;
		setOpenedPath(relPath);
		setPayload(null);
		sendIpc({ t: "code:read", lane: addr, rel_path: relPath });
	};

	const activate = (item: DisplayItem): void => {
		if (item.entry.kind === "dir") {
			const next = new Set(expanded());
			if (next.has(item.entry.rel_path)) next.delete(item.entry.rel_path);
			else next.add(item.entry.rel_path);
			setExpanded(next);
			return;
		}
		openFile(item.entry.rel_path);
	};

	const moveSelection = (delta: number): void => {
		const items = view();
		if (items.length === 0) return;
		const next = Math.min(
			Math.max(selectedIndex() + delta, 0),
			items.length - 1,
		);
		setSelectedIndex(next);
		listRef
			?.querySelector(`[data-idx="${next}"]`)
			?.scrollIntoView({ block: "nearest" });
	};

	const onKeyDown = (e: KeyboardEvent): void => {
		if (e.key === "ArrowDown") {
			e.preventDefault();
			moveSelection(1);
		} else if (e.key === "ArrowUp") {
			e.preventDefault();
			moveSelection(-1);
		} else if (e.key === "Enter") {
			e.preventDefault();
			const item = view()[selectedIndex()];
			if (item) activate(item);
		} else if (e.key === "Escape") {
			e.preventDefault();
			if (query()) {
				setQuery("");
				setSelectedIndex(0);
			} else {
				toggleCodeOpen();
			}
		}
	};

	const controller: CodePaneController = {
		setLane(address: string | null): void {
			if (address === lane()) return;
			setLaneSignal(address);
			setEntries([]);
			setTruncated(false);
			setQuery("");
			setExpanded(new Set<string>());
			setSelectedIndex(0);
			setOpenedPath(null);
			setPayload(null);
			flush();
		},
		handleEntries(evLane: string, evEntries: Entry[], evTruncated: boolean) {
			if (evLane !== lane()) return;
			const known = evEntries.filter(
				(e) => e.kind === "dir" || e.kind === "file",
			);
			setEntries(known);
			setTruncated(evTruncated);
			setLoading(false);
			setSelectedIndex(0);
			if (pendingAutoExpand()) {
				setPendingAutoExpand(false);
				const rootDirs = known
					.filter((e) => e.kind === "dir" && !e.rel_path.includes("/"))
					.map((e) => e.rel_path);
				setExpanded(new Set(rootDirs));
			}
		},
		handleFile(evLane: string, relPath: string, evPayload: FilePayload) {
			if (evLane !== lane()) return;
			if (relPath !== openedPath()) return;
			setPayload(evPayload);
		},
	};

	const Pane = () => (
		<div class="code-pane" onKeyDown={onKeyDown}>
			<div class="code-plate">
				<span class="code-plate-title">Code</span>
				<span class="code-plate-path">{openedPath() ?? ""}</span>
				<button
					type="button"
					class="code-plate-btn code-plate-stow"
					title="この pane をしまう（右の rail に移す）"
					onClick={() =>
						document.dispatchEvent(
							new CustomEvent("vp:pane-stow", { detail: { id: CODE_PANE_REF.id } }),
						)
					}
				>
					→|
				</button>
				<button
					type="button"
					class="code-plate-btn"
					title="閉じる（⌘ hold f）"
					onClick={() => toggleCodeOpen()}
				>
					✕
				</button>
			</div>
			<div class="code-body">
				<div class="code-list-col">
					<input
						ref={inputRef}
						class="code-search"
						type="text"
						placeholder="fuzzy 検索…"
						value={query()}
						onInput={(e) => {
							setQuery(e.currentTarget.value);
							setSelectedIndex(0);
						}}
					/>
					<Show when={truncated()}>
						<div class="code-truncated-warn">
							⚠ 20,000 件で打ち切り — 検索で絞ってください
						</div>
					</Show>
					<div class="code-list" ref={listRef}>
						<Show when={!loading()} fallback={<div class="code-hint">読込中…</div>}>
							<For each={view()}>
								{(item, i) => (
									<div
										class={["code-row", { selected: i() === selectedIndex() }]}

										data-idx={i()}
										style={{ "padding-left": `${8 + item.depth * 14}px` }}
										onClick={() => {
											setSelectedIndex(i());
											activate(item);
										}}
									>
										<span class="code-row-icon">
											{item.entry.kind === "dir"
												? expanded().has(item.entry.rel_path)
													? "▼"
													: "▶"
												: "·"}
										</span>
										<span class="code-row-name">
											{query()
												? item.entry.rel_path
												: (item.entry.rel_path.split("/").pop() ?? "")}
										</span>
									</div>
								)}
							</For>
						</Show>
					</div>
				</div>
				<div class="code-content-col">
					<Show
						when={openedPath()}
						fallback={<div class="code-hint">file を選ぶと内容が出ます</div>}
					>
						<Show when={payload()} fallback={<div class="code-hint">読込中…</div>}>
							{(p) => (
								<Show
									when={p().error === undefined}
									fallback={<div class="code-error">{p().error}</div>}
								>
									<div class="code-src-scroll">
										<pre class="code-gutter">{gutterFor(p().text ?? "")}</pre>
										<pre class="code-src">{p().text ?? ""}</pre>
									</div>
								</Show>
							)}
						</Show>
					</Show>
				</div>
			</div>
		</div>
	);

	render(() => <Pane />, host);
	return controller;
}

export const CODE_PANE_CSS = `
.code-pane {
  display: flex; flex-direction: column; height: 100%; min-height: 0;
  background: var(--color-bg-base, #101018);
  color: var(--color-text, #d8d8e0);
  font-size: 12.5px;
}
.code-plate {
  display: flex; align-items: center; gap: 8px; padding: 4px 8px;
  border-bottom: 1px solid var(--color-border-subtle, #26263a);
  flex: none;
}
.code-plate-title { font-weight: 600; letter-spacing: 0.04em; }
.code-plate-path {
  flex: 1; min-width: 0; overflow: hidden; text-overflow: ellipsis;
  white-space: nowrap; opacity: 0.7; font-family: var(--typography-family-mono, monospace);
}
.code-plate-btn {
  flex: none; background: none; border: 1px solid var(--color-border-subtle, #26263a);
  color: inherit; border-radius: 4px; padding: 1px 8px; cursor: pointer; font-size: 11px;
}
.code-plate-btn:hover { background: var(--color-bg-emphasis, #202036); }
.code-body { display: flex; flex: 1; min-height: 0; }
.code-list-col {
  display: flex; flex-direction: column; width: 240px; flex: none; min-height: 0;
  border-right: 1px solid var(--color-border-subtle, #26263a);
}
.code-search {
  margin: 6px; padding: 4px 8px; flex: none;
  background: var(--color-bg-subtle, #181826); color: inherit;
  border: 1px solid var(--color-border-subtle, #26263a); border-radius: 4px;
  font-size: 12px; outline: none;
}
.code-search:focus { border-color: var(--color-accent, #7c6cff); }
.code-truncated-warn { flex: none; padding: 2px 8px; font-size: 11px; color: #e0b050; }
.code-list { flex: 1; min-height: 0; overflow-y: auto; }
.code-row {
  display: flex; align-items: center; gap: 6px; padding: 2px 8px;
  cursor: pointer; white-space: nowrap; overflow: hidden; text-overflow: ellipsis;
}
.code-row:hover { background: var(--color-bg-emphasis, #202036); }
.code-row.selected { background: var(--color-bg-emphasis, #26263e); }
.code-row-icon { flex: none; width: 12px; opacity: 0.6; font-size: 10px; }
.code-row-name { overflow: hidden; text-overflow: ellipsis; }
.code-content-col { flex: 1; min-width: 0; min-height: 0; display: flex; }
.code-hint { margin: auto; opacity: 0.5; }
.code-error { margin: auto; color: #e07060; padding: 12px; }
.code-src-scroll {
  flex: 1; min-width: 0; overflow: auto; display: flex; align-items: flex-start;
}
.code-src-scroll pre {
  margin: 0; padding: 8px 0; font-family: var(--typography-family-mono, monospace);
  font-size: 12px; line-height: 1.45;
}
.code-gutter {
  flex: none; padding: 8px 8px 8px 12px !important; text-align: right;
  opacity: 0.35; user-select: none; -webkit-user-select: none;
}
.code-src { flex: 1; padding-right: 12px !important; }
`;
