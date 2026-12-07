import { describe, expect, it } from "vitest";
import {
	LEAD_LANE_NAME,
	isLeadAddress,
	laneNameOfAddress,
	repoOfAddress,
	subNameOfAddress,
} from "./lane-address";

describe("laneNameOfAddress（最後の分節）", () => {
	it("⚠️ 世代を問わず lane 名が取れる（分節を探さない）", () => {
		for (const addr of [
			"vp/lane/sampler",
			"vp/sub/sampler",
			"vp/wing/sampler",
			"vp/sampler",
		]) {
			expect(laneNameOfAddress(addr), addr).toBe("sampler");
		}
	});

	it("⚠️ 分節 1 つは address ではない — lane 名は無い", () => {
		expect(laneNameOfAddress("weird")).toBe("");
		expect(laneNameOfAddress("")).toBe("");
	});
});

describe("isLeadAddress（旧世代の予約名も lead）", () => {
	it("現行の予約名", () => {
		expect(isLeadAddress(`vp/lane/${LEAD_LANE_NAME}`)).toBe(true);
	});

	it("⚠️ 旧予約名（conductor / root / main）も lead とみなす — 永続 state に残る", () => {
		for (const addr of [
			"vp/main",
			"vp/lane/main",
			"vp/conductor",
			"vp/root",
			"vp/lane/root",
		]) {
			expect(isLeadAddress(addr), addr).toBe(true);
		}
	});

	it("Sub は lead ではない", () => {
		expect(isLeadAddress("vp/lane/sampler")).toBe(false);
		expect(isLeadAddress("vp/sub/sampler")).toBe(false);
	});
});

describe("subNameOfAddress（lead は null の流儀）", () => {
	it("Sub は名前、lead は null", () => {
		expect(subNameOfAddress("vp/lane/sampler")).toBe("sampler");
		expect(subNameOfAddress(`vp/lane/${LEAD_LANE_NAME}`)).toBeNull();
		expect(subNameOfAddress("vp/main")).toBeNull();
	});

	it("未知形は null（board は最悪 lead に出す側）", () => {
		expect(subNameOfAddress("weird")).toBeNull();
	});
});

describe("repoOfAddress", () => {
	it("先頭分節", () => {
		expect(repoOfAddress("vp/lane/sampler")).toBe("vp");
		expect(repoOfAddress("weird")).toBe("weird");
	});
});
