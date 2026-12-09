/**
 * main bundle（Editor）からも読むので runtime 依存を持たせない（`route.ts` を import すると creo-ui/shells の
 * Solid 部品が module 評価時に `document` を引く）。
 */
import type { RailAnchor } from "@chronista-club/creo-ui/shells";
import type { BundledFieldSpec } from "../../editor/field-spec";

export type ShellRailId = "lanes" | "world" | "actions" | "devices" | "settings";

export interface ShellRailSpec {
	id: ShellRailId;
	route: string;
	order: number;
	label: string;
	anchor: RailAnchor;
	/** ⚠️ cssVar は `:root` に既定値の宣言がある token に限る。 */
	fields?: readonly BundledFieldSpec[];
}

/**
 * Lrail の 2 段（doc 87 §8.5）: 上段（top）= Agents 群 — 作業している相手の居場所（Lanes / World）。
 * 下段（bottom）= ユーザツール — 自分の道具（Actions / Devices / 設定）。order は段をまたいだ通し番号で、
 * 段の中の並びもこの順になる。
 */
export const SHELL_RAILS: readonly ShellRailSpec[] = [
	{ id: "lanes", route: "/lanes", order: 0, label: "Lanes", anchor: "top" },
	{ id: "world", route: "/world", order: 1, label: "World", anchor: "top" },
	{ id: "actions", route: "/actions", order: 2, label: "Actions", anchor: "bottom" },
	{ id: "devices", route: "/devices", order: 3, label: "Devices", anchor: "bottom" },
	{ id: "settings", route: "/settings", order: 4, label: "設定", anchor: "bottom" },
];
