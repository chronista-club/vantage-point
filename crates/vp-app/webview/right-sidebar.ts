import {
	createPrPoller,
	type LanePrs,
	PR_POLL_MS,
	orderPrs,
} from "./pr-list";
import { mountPrSection } from "./right-sidebar-prs";
import { discoveredLaneUrls } from "./lane-link-discovery";
import { publishLaneLinksView } from "./lane-links-bridge";

export type DebugLogSource = "app" | "daemon";

const MAX_LINES = 2000;
const TRIM_AT = MAX_LINES + 500;

export function trimToTail(text: string, max: number): string {
	const lines = text.split("\n");
	if (lines.length <= max) return text;
	return lines.slice(lines.length - max).join("\n");
}

export type SectionId = "lane" | "prs" | "log";
export type SectionState = Record<SectionId, boolean>;

export const DEFAULT_SECTIONS: SectionState = { lane: true, prs: true, log: false };
const SECTIONS_KEY = "vp.rsb.sections";

export function parseSections(raw: string | null): SectionState {
	const out = { ...DEFAULT_SECTIONS };
	if (!raw) return out;
	try {
		const v = JSON.parse(raw) as Record<string, unknown>;
		for (const k of Object.keys(out) as SectionId[]) {
			if (typeof v?.[k] === "boolean") out[k] = v[k] as boolean;
		}
	} catch {
	}
	return out;
}

export interface RightSidebarDeps {
	log: HTMLElement;
	tabs: HTMLElement[];
	sections: HTMLElement[];
	laneBody: HTMLElement;
	residents: HTMLElement[];
	prsBody: HTMLElement;
	prsCount: HTMLElement | null;
	prsRefresh: HTMLElement | null;
}

export interface RightSidebarApi {
	handleLines(source: string, reset: boolean, lines: string[]): void;
	handlePrs(lane: string, payload: unknown): void;
	setLane(addr: string | null): void;
}

export function installRightSidebar(deps: RightSidebarDeps): RightSidebarApi {
	let open = false;
	let source: DebugLogSource = "app";
	let lane: string | null = null;
	let logWatching = false;
	const sections = loadSections();

	const sendIpc = (payload: Record<string, unknown>): void => {
		const ipc = (window as unknown as { ipc?: { postMessage(m: string): void } })
			.ipc;
		ipc?.postMessage(JSON.stringify(payload));
	};

	const prs = mountPrSection(deps.prsBody);
	const poller = createPrPoller({
		fetch: (l) => sendIpc({ t: "lane:prs_fetch", lane: l }),
		intervalMs: PR_POLL_MS,
		setInterval: (fn, ms) => window.setInterval(fn, ms),
		clearInterval: (id) => window.clearInterval(id),
	});
	const prsAvailable = (): boolean => prs.current()?.available !== false;
	const linksHost = document.createElement("div");
	linksHost.className = "rsb-lane-links";
	deps.laneBody.appendChild(linksHost);
	const publishLinks = (): void => {
		const data = prs.current();
		publishLaneLinksView({
			host: linksHost,
			lane,
			visible: open && sections.lane && !!lane,
			urls: lane ? discoveredLaneUrls.get(lane) : [],
			pr: data?.available ? orderPrs(data.prs, data.branch).pinned : null,
		});
	};
	discoveredLaneUrls.subscribe(changed => { if (changed === lane) publishLinks(); });

	const homes = deps.residents.map((el) => ({
		el,
		parent: el.parentElement,
		next: el.nextSibling,
	}));
	const placeResidents = (): void => {
		for (const h of homes) {
			if (open) deps.laneBody.appendChild(h.el);
			else h.parent?.insertBefore(h.el, h.next);
		}
	};

	const sectionEl = (id: SectionId) =>
		deps.sections.find((s) => s.dataset.section === id);

	const apply = (): void => {
		for (const s of deps.sections) {
			const id = s.dataset.section as SectionId;
			s.classList.toggle("open", sections[id]);
			s.querySelector(".rsb-sec-head")?.setAttribute(
				"aria-expanded",
				String(sections[id]),
			);
		}
		sectionEl("lane")?.classList.toggle("rsb-absent", !lane);
		sectionEl("prs")?.classList.toggle("rsb-absent", !lane || !prsAvailable());

		const wantLog = open && sections.log;
		if (wantLog !== logWatching) {
			logWatching = wantLog;
			sendIpc(wantLog ? { t: "debuglog:watch", source } : { t: "debuglog:unwatch" });
		}
		poller.update({ active: open && (sections.prs || sections.lane) && prsAvailable(), lane });
		publishLinks();
	};

	const applyOpen = (): void => {
		document.body.classList.toggle("rsb-open", open);
		placeResidents();
		// shell-layout.ts へ開閉の変化を伝える。この dispatch が無いと取っ手が display:none のまま出ない。
		document.dispatchEvent(
			new CustomEvent("vp:right-sidebar-state", { detail: { open } }),
		);
		apply();
	};

	const toggleSection = (id: SectionId, value = !sections[id]): void => {
		if (sections[id] === value) return;
		sections[id] = value;
		saveSections(sections);
		apply();
	};

	document.addEventListener("vp:right-sidebar-toggle", () => {
		open = !open;
		applyOpen();
	});

	document.addEventListener("vp:right-sidebar-reveal", (e) => {
		const id = (e as CustomEvent<{ section?: SectionId }>).detail?.section;
		if (!id) return;
		if (!open) {
			open = true;
			applyOpen();
		}
		toggleSection(id, true);
		sectionEl(id)?.scrollIntoView({ block: "nearest" });
	});

	document.addEventListener("vp:shell-restore", (e) => {
		const d = (e as CustomEvent<{ rightOpen?: boolean }>).detail;
		if (typeof d?.rightOpen !== "boolean" || d.rightOpen === open) return;
		open = d.rightOpen;
		applyOpen();
	});

	for (const s of deps.sections) {
		const id = s.dataset.section as SectionId;
		s.querySelector(".rsb-sec-head")?.addEventListener("click", (ev) => {
			if ((ev.target as HTMLElement).closest(".rsb-sec-tools")) return;
			toggleSection(id);
		});
	}

	deps.prsRefresh?.addEventListener("click", () => poller.refresh());

	for (const tab of deps.tabs) {
		tab.addEventListener("click", () => {
			const next = tab.dataset.src as DebugLogSource;
			if (next === source) return;
			source = next;
			for (const t of deps.tabs) t.classList.toggle("active", t === tab);
			if (logWatching) sendIpc({ t: "debuglog:watch", source });
		});
	}

	const publishCount = (l: string, d: LanePrs): void => {
		document.dispatchEvent(
			new CustomEvent("vp:lane-prs-count", {
				detail: { lane: l, count: d.prs.length, available: d.available,
                    branch: d.branch, number: d.available && !d.error ? d.prs.find(pr => pr.head === d.branch)?.number : undefined },
			}),
		);
	};

	apply();

	return {
		handleLines(src, reset, lines) {
			if (src !== source) return;
			const el = deps.log;
			const atBottom =
				reset || el.scrollHeight - el.scrollTop - el.clientHeight < 8;
			if (reset) el.textContent = "";
			el.append(`${lines.join("\n")}\n`);
			if (el.textContent && el.textContent.split("\n").length > TRIM_AT) {
				el.textContent = trimToTail(el.textContent, MAX_LINES);
			}
			if (atBottom) el.scrollTop = el.scrollHeight;
		},
		handlePrs(l, payload) {
			const d = prs.handle(l, payload);
			publishCount(l, d);
			if (l !== lane) return;
			if (deps.prsCount) deps.prsCount.textContent = d.error ? "!" : String(d.prs.length);
			apply();
		},
		setLane(addr) {
			if (addr === lane) return;
			lane = addr;
			prs.setLane(addr);
			const d = prs.current();
			if (deps.prsCount) deps.prsCount.textContent = d ? String(d.prs.length) : "";
			apply();
		},
	};
}

function loadSections(): SectionState {
	try {
		return parseSections(globalThis.localStorage?.getItem(SECTIONS_KEY) ?? null);
	} catch {
		return { ...DEFAULT_SECTIONS };
	}
}

function saveSections(s: SectionState): void {
	try {
		globalThis.localStorage?.setItem(SECTIONS_KEY, JSON.stringify(s));
	} catch {
	}
}
