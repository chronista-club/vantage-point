import { testPath } from '../../test-utils/paths'
/** mem_1Cffk9CyL6uzCaHqQaT8Pi / mem_1Chc7y28v3X1hri93Jssv6 / mem_1CheEv2UjtQH929Mzx16ir — 4 辺閉じた選択枠・右端 1px 縦境界線・resizer・細身スクロールバー契約。 */
import { readFileSync } from "node:fs";
import { Window } from "happy-dom";
import { describe, expect, it } from "vitest";
import { SHELL_RAIL_CSS } from "./ShellRail";

const shellSource = readFileSync(testPath(import.meta.url, "./Shell.tsx"), "utf8");
const rawShellCss = shellSource.match(/export const SHELL_CSS = `([\s\S]*)`;/)![1];
// Shell.tsx の template literal 内の ${SHELL_RAIL_CSS} 展開を本番と同じ順で再現する
const shellCss = rawShellCss.replace("${SHELL_RAIL_CSS}", SHELL_RAIL_CSS);
const creoTokensCss = readFileSync(
	testPath(import.meta.url, "../../node_modules/@chronista-club/creo-ui/dist/tokens.css"),
	"utf8",
);
const creoShellsCss = readFileSync(
	testPath(import.meta.url, "../../node_modules/@chronista-club/creo-ui/dist/shells/index.css"),
	"utf8",
);
const mainAreaRs = readFileSync(testPath(import.meta.url, "../../../src/webview/main_area.rs"), "utf8");
const appCss = mainAreaRs.match(/r#"\n(html,body\{[\s\S]*?)<\/style>/)![1];

// creo-ui の CSS Module hash 名は更新で変わり得るため、実 CSS から抽出して当て込む（構造変化時は即 fail）。
const creoRegionClass = creoShellsCss.match(/\.([a-zA-Z0-9_-]+)\[data-region=rightEdge\]\{flex-direction:row-reverse\}/)![1];
const creoRailClass = creoShellsCss.match(/\.([a-zA-Z0-9_-]+)\{[^}]*width:48px[^}]*border-right:1px solid var\(--color-surface-border\)/)![1];
const creoPeekClass = creoShellsCss.match(/\.([a-zA-Z0-9_-]+)\[data-expanded=true\]\{[^}]*border-right:1px solid var\(--color-surface-border\)/)![1];

/** 本番（main_area.rs + sidebar.tsx）と同じ theme と cascade 順でスタイルを注入する。 */
function mountProductionStyles(doc: Window["document"]): void {
	doc.documentElement.setAttribute("data-theme", "mint-dark");
	doc.head.innerHTML = `<style>${appCss}</style><style>${creoTokensCss}</style><style>${creoShellsCss}</style><style>${shellCss}</style>`;
}

describe("Lane の選択面", () => {
	it("Editor の背景色変更は選択行とメインに届き、未選択行には届かない", () => {
		const window = new Window();
		try {
			const { document } = window;
			document.head.innerHTML = `<style>${shellCss}</style><style>.chat-view { background: var(--color-bg, #0f1115); }</style>`;
			document.body.innerHTML = `<div id="app-shell">
				<div id="sidebar-root"><div class="vp-sidebar-list"><div class="vp-proj">
					<div id="first" class="vp-lane-row creo-sidenav-link" aria-current="page">portal</div>
					<div id="second" class="vp-lane-row creo-sidenav-link">main</div>
				</div></div></div><div id="host"><div class="chat-view"></div></div></div>`;
			const first = document.querySelector("#first")!;
			const second = document.querySelector("#second")!;
			const chat = document.querySelector(".chat-view")!;
			document.documentElement.style.setProperty("--sb-selection-bg", "#26334a");
			expect(window.getComputedStyle(first).backgroundColor).toBe("#26334a");
			expect(window.getComputedStyle(chat).backgroundColor).toBe("#26334a");
			expect(window.getComputedStyle(second).backgroundColor).not.toBe("#26334a");
			first.removeAttribute("aria-current");
			second.setAttribute("aria-current", "page");
			expect(window.getComputedStyle(first).backgroundColor).not.toBe("#26334a");
			expect(window.getComputedStyle(second).backgroundColor).toBe("#26334a");
		} finally {
			window.happyDOM.abort();
		}
	});

	it("#shell-resizer-left は静止時に中央 1px だけ塗り、サイドバー右端 2px の境界線を塗り潰さない", () => {
		const window = new Window();
		try {
			const { document } = window;
			mountProductionStyles(document);
			document.body.innerHTML = `<div id="app-shell">
				<div id="sidebar-root"></div>
				<div id="shell-resizer-left" class="shell-resizer"></div>
				<div id="host"></div>
			</div>`;
			const resizer = document.querySelector("#shell-resizer-left")!;
			document.documentElement.style.setProperty("--sb-selection-bg", "#26334a");
			document.documentElement.style.setProperty("--color-brand-primary", "#ff00aa");

			// 静止時: 5px 掴み幅と -2px 負 margin（1px track）を維持しつつ、中央 1px だけ content-box で塗る
			const idle = window.getComputedStyle(resizer);
			expect(idle.width).toBe("5px");
			expect(idle.marginLeft).toBe("-2px");
			expect(idle.marginRight).toBe("-2px");
			expect(idle.boxSizing).toBe("border-box");
			expect(idle.paddingLeft).toBe("2px");
			expect(idle.paddingRight).toBe("2px");
			expect(idle.backgroundClip).toBe("content-box");
			expect(idle.backgroundColor).toBe("#26334a");

			// dragging 中は :not(:hover):not(.dragging) が外れ、main_area.rs の 5px 全幅ハイライトに戻る
			resizer.classList.add("dragging");
			const dragging = window.getComputedStyle(resizer);
			expect(dragging.width).toBe("5px");
			expect(dragging.paddingLeft).not.toBe("2px");
			expect(dragging.paddingRight).not.toBe("2px");
			expect(dragging.backgroundClip).not.toBe("content-box");
			expect(dragging.backgroundColor).toBe("#ff00aa");
		} finally {
			window.happyDOM.abort();
		}
	});

	it("縦境界線は full 時の peek 右端に 1px 実線で引き、Editor live token に追従し、slim 時は Rail 右線と二重線にならない", () => {
		const window = new Window();
		try {
			const { document } = window;
			mountProductionStyles(document);
			document.body.innerHTML = `<div id="app-shell">
				<div id="sidebar-root">
					<div class="vp-sidebar-shell">
						<div class="${creoRegionClass}" data-region="leftEdge">
							<nav class="${creoRailClass}" aria-label="Rail"></nav>
							<div id="peek" class="${creoPeekClass}" data-expanded="true"></div>
						</div>
					</div>
				</div>
			</div>`;
			const shell = document.querySelector(".vp-sidebar-shell")!;
			const nav = document.querySelector('nav[aria-label="Rail"]')!;
			const peek = document.querySelector("#peek")!;
			// creo-ui の border-right が確実に評価されるよう --color-surface-border を明示
			document.documentElement.style.setProperty("--color-surface-border", "#334455");

			// .vp-sidebar-shell 自体は右境界線を持たない（slim 時の二重線・色干渉防止）
			const shellStyle = window.getComputedStyle(shell);
			expect(["", "none"]).toContain(shellStyle.boxShadow);
			expect(["", "none"]).toContain(shellStyle.borderRightStyle);

			// full 時: peek 右端に上から下まで通る 1px solid 縦境界線を引く（選択行線幅に影響されない）
			document.documentElement.style.setProperty("--lg-hairline", "#1a2b36");
			document.documentElement.style.setProperty("--sb-selection-border", "#7a889e");
			document.documentElement.style.setProperty("--sb-selection-width", "3px");
			const fullPeek = window.getComputedStyle(peek);
			expect(fullPeek.boxSizing).toBe("border-box");
			expect(fullPeek.borderRightStyle).toBe("solid");
			expect(fullPeek.borderRightWidth).toBe("1px");
			// creo-ui の --color-surface-border を上書きし、--lg-hairline 基調（+ --sb-selection-border 25% 調和）に追従する
			expect(fullPeek.borderRightColor).not.toBe("#334455");
			expect(fullPeek.borderRightColor).toBe("#1a2b36");
			expect(SHELL_RAIL_CSS).toContain(
				"border-right-color:color-mix(in srgb,var(--sb-selection-border) 25%,var(--lg-hairline,#12222b));",
			);
			expect(["", "none"]).toContain(fullPeek.boxShadow);

			// slim 時: peek は data-expanded="false" で境界線を持たず、Rail 列の solid --lg-hairline のみ残る
			peek.setAttribute("data-expanded", "false");
			const slimPeek = window.getComputedStyle(peek);
			expect(["", "none"]).toContain(slimPeek.borderRightStyle);
			expect(["", "none"]).toContain(slimPeek.boxShadow);
			const railStyle = window.getComputedStyle(nav);
			expect(railStyle.borderRightStyle).toBe("solid");
			expect(railStyle.borderRightWidth).toBe("1px");
			expect(railStyle.borderRightColor).toBe("#1a2b36");
		} finally {
			window.happyDOM.abort();
		}
	});

	it("選択行は lead 行・sub 行どちらも .vp-proj 内に収まり、4 辺閉じた角丸枠で描画される", () => {
		const window = new Window();
		try {
			const { document } = window;
			mountProductionStyles(document);
			document.body.innerHTML = `<div id="app-shell">
				<div id="sidebar-root">
					<div class="vp-sidebar-shell">
						<div class="${creoRegionClass}" data-region="leftEdge">
							<div class="${creoPeekClass}" data-expanded="true">
								<section data-peek="lanes">
									<div class="vp-sidebar-list">
										<div class="vp-proj creo-sidenav-group">
											<div class="vp-proj-summary">
												<div id="lead" class="vp-lane-row creo-sidenav-link" aria-current="page">lead</div>
											</div>
											<div class="vp-proj-content creo-sidenav-list">
												<div id="sub" class="vp-lane-row sub creo-sidenav-link" aria-current="page">sub</div>
												<div id="idle" class="vp-lane-row sub creo-sidenav-link">idle</div>
											</div>
										</div>
									</div>
								</section>
							</div>
						</div>
					</div>
				</div>
			</div>`;
			const proj = window.getComputedStyle(document.querySelector(".vp-proj")!);
			expect(proj.marginRight).toBe("8px");
			expect(proj.paddingRight).toBe("4px");
			const idleRow = window.getComputedStyle(document.querySelector("#idle")!);

			document.documentElement.style.setProperty("--sb-selection-bg", "#26334a");
			for (const id of ["#lead", "#sub"]) {
				const row = window.getComputedStyle(document.querySelector(id)!);
				// 右端へ突き出さず、padding-right も未選択行と揃えて文字位置を動かさない
				expect(row.marginRight, id).toBe("0px");
				expect(row.paddingRight, id).toBe(idleRow.paddingRight);
				expect(row.borderTopLeftRadius, id).toBe("8px");
				expect(row.borderTopRightRadius, id).toBe("8px");
				expect(row.borderBottomRightRadius, id).toBe("8px");
				expect(row.borderBottomLeftRadius, id).toBe("8px");
				expect(row.backgroundColor, id).toBe("#26334a");
			}
			// 選択行の輪郭（::after）は 4 辺すべて閉じた border（border-right:0 を持たない）
			const afterRule = shellCss.match(
				/#sidebar-root \.creo-sidenav-link\[aria-current="page"\]::after\{([^}]*)\}/,
			);
			expect(afterRule, "selection ::after rule").not.toBeNull();
			expect(afterRule![1]).toContain("border:var(--sb-selection-width) solid var(--sb-selection-border)");
			expect(afterRule![1]).toContain("border-radius:inherit");
			expect(afterRule![1]).not.toMatch(/border-right\s*:\s*(?:0|none)/);
		} finally {
			window.happyDOM.abort();
		}
	});

	it("左 peek のスクロール領域は細身（6px）・透明トラック・控えめな角丸 thumb に揃っている", () => {
		const targets = [
			".vp-sidebar-list",
			".vp-settings-index",
			".vp-actions-peek",
			".vp-act-buckets",
			".vp-act-list",
		];
		const strippedCss = shellCss.replace(/\/\*[\s\S]*?\*\//g, "");
		const blockOf = (pseudo: string) => {
			const rules = [...strippedCss.matchAll(/([^{}]+)\{([^{}]*)\}/g)];
			return rules.filter(([_, sel]) => sel.includes(pseudo));
		};
		const scrollbarRules = blockOf("::-webkit-scrollbar");
		for (const target of targets) {
			const hasWidth = scrollbarRules.some(
				([_, sel, body]) =>
					sel.split(",").some((s) => s.trim() === `${target}::-webkit-scrollbar`) &&
					/width\s*:\s*6px/.test(body),
			);
			expect(hasWidth, `${target}::-webkit-scrollbar width:6px`).toBe(true);

			const hasTransparentTrack = scrollbarRules.some(
				([_, sel, body]) =>
					sel.split(",").some((s) => s.trim() === `${target}::-webkit-scrollbar-track`) &&
					/background\s*:\s*transparent/.test(body),
			);
			expect(hasTransparentTrack, `${target}::-webkit-scrollbar-track transparent`).toBe(true);

			const hasThumb = scrollbarRules.some(
				([_, sel, body]) =>
					sel.split(",").some((s) => s.trim() === `${target}::-webkit-scrollbar-thumb`) &&
					/border-radius\s*:\s*3px/.test(body) &&
					body.includes("var(--lg-mute-2"),
			);
			expect(hasThumb, `${target}::-webkit-scrollbar-thumb rounded subtle`).toBe(true);

			const hasThumbHover = scrollbarRules.some(
				([_, sel, body]) =>
					sel.split(",").some((s) => s.trim() === `${target}::-webkit-scrollbar-thumb:hover`) &&
					body.includes("var(--lg-mute"),
			);
			expect(hasThumbHover, `${target}::-webkit-scrollbar-thumb:hover`).toBe(true);
		}
	});
});
