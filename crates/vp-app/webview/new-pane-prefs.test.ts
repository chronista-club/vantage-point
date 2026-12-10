import { describe, expect, it } from "vitest";
import {
	DEFAULT_NEW_PANE_PREFS,
	isHiddenSlot,
	isQuickSlot,
	moveEngine,
	normalizeNewPanePrefs,
	sortByEngineOrder,
	quickShortcutLabel,
} from "./new-pane-prefs";

describe("normalizeNewPanePrefs（daemon の実効値 → webview の形）", () => {
	it("未取得 / 旧 daemon（undefined・null・非 object）は既定 = 全枠 ON + shell · Console", () => {
		for (const raw of [undefined, null, 1, "x", []]) {
			expect(normalizeNewPanePrefs(raw)).toEqual(DEFAULT_NEW_PANE_PREFS);
		}
		expect(DEFAULT_NEW_PANE_PREFS).toEqual({
			order: [],
			hidden: [],
			quick: { engine: "shell", mode: "tui" },
		});
	});

	it("quick: null は「割り当てなし」として保つ（既定へ倒さない）", () => {
		expect(normalizeNewPanePrefs({ hidden: [], quick: null }).quick).toBeNull();
	});

	it("hidden の壊れた要素は捨て、正しい要素だけ残す", () => {
		const prefs = normalizeNewPanePrefs({
			hidden: [{ engine: "codex", mode: "gui" }, { engine: "x" }, 3, null],
			quick: { engine: "claude", mode: "gui" },
		});
		expect(prefs.hidden).toEqual([{ engine: "codex", mode: "gui" }]);
		expect(prefs.quick).toEqual({ engine: "claude", mode: "gui" });
	});

	it("order は文字列だけ残す（空 = 旧 daemon で並べ替えない）", () => {
		expect(normalizeNewPanePrefs({ order: ["shell", 1, "claude"], hidden: [], quick: null }).order).toEqual(["shell", "claude"]);
		expect(normalizeNewPanePrefs({ hidden: [], quick: null }).order).toEqual([]);
	});

	it("quick が欠けている / 壊れているなら既定に倒す", () => {
		expect(normalizeNewPanePrefs({ hidden: [] }).quick).toEqual({ engine: "shell", mode: "tui" });
		expect(normalizeNewPanePrefs({ hidden: [], quick: { engine: 1 } }).quick).toEqual({
			engine: "shell",
			mode: "tui",
		});
	});
});

describe("isHiddenSlot / isQuickSlot", () => {
	const prefs = normalizeNewPanePrefs({
		hidden: [{ engine: "codex", mode: "gui" }],
		quick: { engine: "codex", mode: "gui" },
	});
	it("engine と mode の両方で照合する", () => {
		expect(isHiddenSlot(prefs, { engine: "codex", mode: "gui" })).toBe(true);
		expect(isHiddenSlot(prefs, { engine: "codex", mode: "tui" })).toBe(false);
		expect(isQuickSlot(prefs, { engine: "codex", mode: "gui" })).toBe(true);
		expect(isQuickSlot(prefs, { engine: "claude", mode: "gui" })).toBe(false);
	});
	it("割り当てなしならどの枠も quick ではない", () => {
		const none = normalizeNewPanePrefs({ hidden: [], quick: null });
		expect(isQuickSlot(none, { engine: "shell", mode: "tui" })).toBe(false);
	});
});

describe("sortByEngineOrder / moveEngine", () => {
	it("order の順に並べ、order に無い engine は元の順で末尾に残す", () => {
		const items = [{ name: "claude" }, { name: "codex" }, { name: "shell" }, { name: "new" }];
		expect(sortByEngineOrder(items, (i) => i.name, ["shell", "claude"]).map((i) => i.name)).toEqual([
			"shell",
			"claude",
			"codex",
			"new",
		]);
		expect(sortByEngineOrder(items, (i) => i.name, []).map((i) => i.name)).toEqual(["claude", "codex", "shell", "new"]);
	});
	it("↑ / ↓ で隣と入れ替える。端では動かない", () => {
		const order = ["claude", "codex", "shell"];
		expect(moveEngine(order, "codex", -1)).toEqual(["codex", "claude", "shell"]);
		expect(moveEngine(order, "codex", 1)).toEqual(["claude", "shell", "codex"]);
		expect(moveEngine(order, "claude", -1)).toEqual(order);
		expect(moveEngine(order, "shell", 1)).toEqual(order);
		expect(moveEngine(order, "missing", 1)).toEqual(order);
	});
});

describe("quickShortcutLabel", () => {
	it("Mac は ⌘D、非 Mac は Ctrl+Shift+D（素の Ctrl+D は shell の EOF に残す）", () => {
		expect(quickShortcutLabel(true)).toBe("⌘D");
		expect(quickShortcutLabel(false)).toBe("Ctrl+Shift+D");
	});
});
