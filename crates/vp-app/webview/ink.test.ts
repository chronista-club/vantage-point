import { describe, expect, it } from "vitest";
import { inkRoute, inkSendLine, resolveTooSmall } from "./ink";

describe("inkSendLine", () => {
	it("item id があれば自然文に item <id> を挟む（読み手に規約を要求しない）", () => {
		const line = inkSendLine("d48a11e1", "/tmp/ink/x.png");
		expect(line).toContain("item d48a11e1");
		expect(line).toContain("/tmp/ink/x.png");
		expect(line).toContain("対話面");
		expect(line.startsWith("[対話面]")).toBe(true);
	});

	it("item id が null（空 board）でも path だけで成立する", () => {
		const line = inkSendLine(null, "/tmp/ink/y.png");
		expect(line).not.toContain("item ");
		expect(line).toContain("/tmp/ink/y.png");
	});
});

describe("inkRoute（送り先は focused session の mode、doc 50 §4.6 A6）", () => {
	it("chat は focused chat session への conversation:submit 相当を返す", () => {
		const r = inkRoute("gui", "vantage-point/root", 3, "L");
		expect(r).toEqual({ kind: "gui", lane: "vantage-point/root", session: 3, prompt: "L" });
	});

	it("tui は PTY 直書き（行 + CR）を返す", () => {
		const r = inkRoute("tui", "vantage-point/root", 1, "L");
		expect(r).toEqual({
			kind: "tui",
			lane: "vantage-point/root",
			session: 1,
			data: "L\r",
		});
	});

	it("tui も session ごとに宛先が違う（A6: xterm が (lane, session) になった）", () => {
		const a = inkRoute("tui", "p/root", 1, "hi");
		const b = inkRoute("tui", "p/root", 9, "hi");
		expect(a).not.toEqual(b);
		expect(a).toMatchObject({ session: 1 });
		expect(b).toMatchObject({ session: 9 });
	});
});

describe("resolveTooSmall", () => {
	it("6px 未満のストロークは誤タップとして棄却", () => {
		expect(resolveTooSmall([10, 10], [12, 11])).toBe(true);
	});
	it("6px 以上は有効", () => {
		expect(resolveTooSmall([10, 10], [20, 20])).toBe(false);
	});
	it("境界（ちょうど 6px）は有効側", () => {
		expect(resolveTooSmall([0, 0], [6, 0])).toBe(false);
	});
});
