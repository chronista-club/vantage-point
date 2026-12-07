export type CiState = "pass" | "fail" | "pending" | "none";
export type ReviewState = "approved" | "changes_requested" | "review_required" | "none";

export interface Pr {
	number: number;
	title: string;
	url: string;
	draft: boolean;
	head: string;
	ci: CiState;
	review: ReviewState;
}

export interface LanePrs {
	available: boolean;
	branch: string | null;
	prs: Pr[];
	error: string | null;
}

const CI: readonly CiState[] = ["pass", "fail", "pending", "none"];
const REVIEW: readonly ReviewState[] = [
	"approved",
	"changes_requested",
	"review_required",
	"none",
];

/** push の payload を [`LanePrs`] に写す。throw すると PR 節が読み込み中で止まるので投げない（形の error を足すのは object でない時だけ。不正な一覧・要素は黙って空へ、payload の error はそのまま写す）。未知の語彙は `none` に倒す。 */
export function parseLanePrs(payload: unknown): LanePrs {
	if (!payload || typeof payload !== "object") {
		return { available: true, branch: null, prs: [], error: "応答の形が不正" };
	}
	const p = payload as Record<string, unknown>;
	const prs = Array.isArray(p.prs) ? p.prs : [];
	return {
		available: p.available !== false,
		branch: typeof p.branch === "string" ? p.branch : null,
		error: typeof p.error === "string" ? p.error : null,
		prs: prs.flatMap((raw): Pr[] => {
			if (!raw || typeof raw !== "object") return [];
			const r = raw as Record<string, unknown>;
			if (typeof r.number !== "number" || typeof r.url !== "string" || !r.url) return [];
			return [
				{
					number: r.number,
					title: typeof r.title === "string" ? r.title : "",
					url: r.url,
					draft: r.draft === true,
					head: typeof r.head === "string" ? r.head : "",
					ci: CI.includes(r.ci as CiState) ? (r.ci as CiState) : "none",
					review: REVIEW.includes(r.review as ReviewState)
						? (r.review as ReviewState)
						: "none",
				},
			];
		}),
	};
}

export function branchSlug(branch: string): string {
	return branch.replace(/^(spike|exp|wip|review)\//, "");
}

/** 「この lane の PR」を先頭に固定する。一致は slug で見る（lane は `wip/x`、PR の head は `review/x` が普通）。 */
export function orderPrs(
	prs: Pr[],
	branch: string | null,
): { pinned: Pr | null; rest: Pr[] } {
	if (!branch) return { pinned: null, rest: prs };
	const slug = branchSlug(branch);
	const pinned = prs.find((p) => branchSlug(p.head) === slug) ?? null;
	return { pinned, rest: pinned ? prs.filter((p) => p !== pinned) : prs };
}

export interface PrChip {
	kind: "draft" | "ci" | "review" | "head";
	label: string;
	tone: "good" | "bad" | "warn" | "dim";
}

export function prMeta(pr: Pr): PrChip[] {
	const out: PrChip[] = [];
	if (pr.draft) out.push({ kind: "draft", label: "draft", tone: "dim" });
	if (pr.ci !== "none") {
		const ci = {
			pass: { label: "CI ✓", tone: "good" },
			fail: { label: "CI ✗", tone: "bad" },
			pending: { label: "CI …", tone: "warn" },
		}[pr.ci] as Pick<PrChip, "label" | "tone">;
		out.push({ kind: "ci", ...ci });
	}
	if (pr.review !== "none") {
		const rv = {
			approved: { label: "approved", tone: "good" },
			changes_requested: { label: "changes", tone: "bad" },
			review_required: { label: "review待ち", tone: "warn" },
		}[pr.review] as Pick<PrChip, "label" | "tone">;
		out.push({ kind: "review", ...rv });
	}
	out.push({ kind: "head", label: pr.head, tone: "dim" });
	return out;
}

export const PR_POLL_MS = 60_000;

export interface PrPollerDeps {
	fetch(lane: string): void;
	intervalMs: number;
	setInterval(fn: () => void, ms: number): number;
	clearInterval(id: number): void;
}

export function createPrPoller(deps: PrPollerDeps) {
	let timer: number | null = null;
	let current: string | null = null;
	const stop = () => {
		if (timer !== null) deps.clearInterval(timer);
		timer = null;
		current = null;
	};
	return {
		update(s: { active: boolean; lane: string | null }): void {
			const want = s.active && s.lane ? s.lane : null;
			if (want === current) return;
			stop();
			if (!want) return;
			current = want;
			deps.fetch(want);
			timer = deps.setInterval(() => deps.fetch(want), deps.intervalMs);
		},
		refresh(): void {
			if (current) deps.fetch(current);
		},
	};
}
