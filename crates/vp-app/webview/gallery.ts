import {
	type Layout,
	formatNotation,
	isMember,
	memberIds,
	parseNotation,
} from "@chronista-club/creo-ui-layout";

export interface GalleryStory {
	id: string;
	title: string;
	note?: string;
	html: string;
}

export const GALLERY_HASH = "#gallery";

const SPECIMEN = "Vantage Point — 永続化された開発環境 0123456789";

const TEXT_SCALE_STORY: GalleryStory = {
	id: "sidebar-text-scale",
	title: "Sidebar text scale",
	note: "knobs: sb.text.base / hint / meta / micro（Editor Mode slider ⇄ editor_set が即反映）",
	html: ["base", "hint", "meta", "micro"]
		.map(
			(k) => `
<div class="g-row">
  <code class="g-var">--sb-text-${k}</code>
  <span class="g-specimen" style="font-size:var(--sb-text-${k})">${SPECIMEN}</span>
</div>`,
		)
		.join(""),
};

const CONNECTOR_STORY: GalleryStory = {
	id: "sidebar-connector",
	title: "Connector / Light Grid",
	note: "knobs: sb.conn.width / slot / dash / glow / hitl / auto",
	html: `
<div class="g-row">
  <code class="g-var">--sb-conn-hitl</code>
  <span class="g-swatch" style="background:var(--sb-conn-hitl)"></span>
  <span class="g-glow" style="background:var(--sb-conn-hitl);box-shadow:0 0 var(--sb-glow) var(--sb-conn-hitl)"></span>
</div>
<div class="g-row">
  <code class="g-var">--sb-conn-auto</code>
  <span class="g-swatch" style="background:var(--sb-conn-auto)"></span>
  <span class="g-glow" style="background:var(--sb-conn-auto);box-shadow:0 0 var(--sb-glow) var(--sb-conn-auto)"></span>
</div>
<div class="g-row">
  <code class="g-var">--sb-conn-width</code>
  <span class="g-line" style="height:var(--sb-conn-width);background:var(--sb-conn-auto)"></span>
</div>
<div class="g-row">
  <code class="g-var">--sb-conn-dash</code>
  <span class="g-dash" style="border-top:var(--sb-conn-width) dashed var(--sb-conn-auto)"></span>
</div>`,
};

export const STORIES: readonly GalleryStory[] = [TEXT_SCALE_STORY, CONNECTOR_STORY];

export function isGalleryHash(hash: string): boolean {
	return hash === GALLERY_HASH || hash.startsWith(`${GALLERY_HASH}/`);
}

export function toggleGalleryHash(hash: string): string {
	return isGalleryHash(hash) ? "" : GALLERY_HASH;
}

export function storyPaneHtml(s: GalleryStory): string {
	return `
<h2 class="g-title">${s.title}</h2>
${s.note ? `<p class="g-note">${s.note}</p>` : ""}
<div class="g-body">${s.html}</div>`;
}

export const GALLERY_CSS = `
#gallery-root{position:fixed;inset:0;z-index:500;display:flex;flex-direction:column;background:var(--color-surface-bg-base);color:var(--color-text-primary);padding:16px 20px;font-family:var(--vp-font-sans),var(--typography-family-sans);}
/* Editor Mode パネル (#editor-root、z 未指定 = auto) を gallery の不透明 overlay より
   上に明示する。これが無いと gallery 中の Ctrl+Shift+E / editor_set の UI が塗り潰され、
   「slider と gallery を同時に触る」という本義 (doc 48 Phase 3) が死ぬ。
   position:fixed の子の viewport 基準は stacking context 化では変わらないので安全。
   本 rule は gallery-style ごと注入/除去されるため通常モードには影響しない。 */
#editor-root{position:relative;z-index:600;}
#gallery-root .g-header h1{font-size:18px;margin:0 0 4px;}
#gallery-root .g-note{font-size:11px;opacity:.65;margin:0 0 8px;}
#gallery-root .g-notation{font-family:var(--vp-font-mono),monospace;opacity:.8;}
/* pane 化 (LE-P2): stage が残り全高を取り、story は PaneStage の pane host 内に住む */
#gallery-root .gp-stage{flex:1;position:relative;min-height:0;}
#gallery-root .gp-pane{width:100%;height:100%;box-sizing:border-box;overflow:auto;padding:12px 16px;border:1px solid var(--color-border-default,rgba(128,128,128,.3));border-radius:8px;background:var(--color-surface-bg-raised,rgba(128,128,128,.06));cursor:pointer;}
#gallery-root .g-title{font-size:14px;margin:0 0 2px;}
#gallery-root .g-row{display:flex;align-items:center;gap:16px;margin:10px 0;}
#gallery-root .g-var{font-family:var(--vp-font-mono),monospace;font-size:11px;opacity:.7;min-width:150px;}
#gallery-root .g-specimen{white-space:nowrap;}
#gallery-root .g-swatch{display:inline-block;width:48px;height:20px;border-radius:4px;}
#gallery-root .g-glow{display:inline-block;width:10px;height:10px;border-radius:50%;}
#gallery-root .g-line{display:inline-block;width:220px;}
#gallery-root .g-dash{display:inline-block;width:220px;height:0;}
`;

const LAYOUT_ID_RE = /^[^\s|/~]+$/;

export function floatingIds(layout: Layout): string[] {
	return Object.keys(layout.attention).filter(
		(id) => !isMember(layout.structure, id) && (layout.attention[id] ?? 0) > 0,
	);
}

export function layoutNotation(layout: Layout): string {
	return formatNotation(layout.structure, floatingIds(layout));
}

export interface LayoutSpec {
	notation?: string | null;
	attention?: Record<string, number> | null;
	locks?: Record<string, number> | null;
}

export function layoutSnapshot(
	scope: string,
	layout: Layout,
	shares: Record<string, number>,
): Record<string, unknown> {
	return {
		scope,
		notation: layoutNotation(layout),
		attention: { ...layout.attention },
		locks: layout.locks ? { ...layout.locks } : {},
		shares,
	};
}

export function applyLayoutSpec(current: Layout, spec: LayoutSpec): Layout {
	const parsed = spec.notation != null ? parseNotation(spec.notation) : null;
	const structure = parsed ? parsed.structure : current.structure;
	const floats = parsed ? [...parsed.floats] : floatingIds(current);
	const overlay = spec.attention ?? {};

	const ids = new Set([...memberIds(structure), ...floats]);
	for (const [id, v] of Object.entries(overlay)) {
		if (v > 0 && !ids.has(id)) {
			if (!LAYOUT_ID_RE.test(id)) {
				throw new Error(`layout_set: pane id "${id}" に空白と | / ~ は使えない`);
			}
			ids.add(id);
		}
	}
	if (ids.size === 0) {
		throw new Error("layout_set: 空の layout は拒否（全零 guard）");
	}

	const visible = Object.values(current.attention).filter((v) => v > 0);
	const mean = visible.length > 0 ? visible.reduce((s, v) => s + v, 0) / visible.length : 1;

	const attention: Record<string, number> = {};
	for (const id of ids) {
		const o = overlay[id];
		if (o != null) {
			if (!Number.isFinite(o) || o < 0) {
				throw new Error(`layout_set: attention["${id}"] が不正な値: ${o}`);
			}
			attention[id] = o;
		} else {
			// 省略 id は現状維持（0 も維持）。mean で可視化するのは current の場に居ない新規 id だけ — 既存の 0 を蘇生させない
			const prev = current.attention[id];
			attention[id] = prev != null ? prev : mean;
		}
	}
	if (!Object.values(attention).some((v) => v > 0)) {
		throw new Error("layout_set: 全 pane 非表示になる spec は拒否（全零 guard）");
	}

	const locks = spec.locks != null ? spec.locks : current.locks;
	const cleanLocks = locks && Object.keys(locks).length > 0 ? { ...locks } : undefined;
	return { structure, attention, locks: cleanLocks };
}

/** 末尾 limit 件。`slice(-0)` が全件になる JS の罠を封じる（limit 0 以下・非有限は空、非整数は切り捨て）。 */
export function takeRecent<T>(items: readonly T[], limit: number): T[] {
	const take = Number.isFinite(limit) ? Math.max(0, Math.floor(limit)) : 0;
	return take > 0 ? items.slice(-take) : [];
}
