/**
 * main bundle（Editor）からも読むので runtime 依存を持たせない（`route.ts` を import すると creo-ui/shells の
 * Solid 部品が module 評価時に `document` を引く）。
 */
import type { RailAnchor } from "@chronista-club/creo-ui/shells";
import type { BundledFieldSpec } from "../../editor/field-spec";

export type ShellRailId = "lanes" | "actions" | "settings";

export interface ShellRailSpec {
	id: ShellRailId;
	route: string;
	order: number;
	label: string;
	anchor: RailAnchor;
	/** ⚠️ cssVar は `:root` に既定値の宣言がある token に限る。 */
	fields?: readonly BundledFieldSpec[];
}

export const SHELL_RAILS: readonly ShellRailSpec[] = [
	{ id: "lanes", route: "/lanes", order: 0, label: "Lanes", anchor: "top" },
	{ id: "actions", route: "/actions", order: 1, label: "Actions", anchor: "top" },
	{ id: "settings", route: "/settings", order: 2, label: "設定", anchor: "bottom" },
];
