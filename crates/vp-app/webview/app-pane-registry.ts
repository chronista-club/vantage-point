/**
 * pane kind registry — center の pane の種類を 1 枚の表で持つ。
 * pane の DOM は main_area.rs の静的 HTML にあり作り直さない（xterm / iframe は再生成できない）。表に 1 行足したら静的 HTML にも同じ id の pane を置く。
 */
import type { Layout, Scene } from "@chronista-club/creo-ui-layout";
import type { BundledFieldSpec } from "./editor/field-spec";

export interface AppPaneSceneSpec {
	readonly id: string;
	readonly name: string;
	readonly description: string;
}

export interface AppPaneDef {
	readonly id: string;
	readonly domId: string;
	readonly kinds: readonly string[];
	readonly scene: AppPaneSceneSpec;
	readonly inCycle: boolean;
	readonly order: number;
	/** この pane が同梱する Editor field（任意）。⚠️ cssVar は `:root` に既定値の宣言がある token に限る。 */
	readonly fields?: readonly BundledFieldSpec[];
}

export const APP_PANE_REGISTRY = [
	{
		id: "lane",
		domId: "pane-lane",
		kinds: ["lane"],
		scene: {
			id: "lane-focus",
			name: "Lead Focus",
			description: "集中 coding — lane workbench（Conversation）独占",
		},
		inCycle: true,
		order: 0,
		fields: [
			{
				key: "terminal.font.size",
				label: "端末の文字サイズ",
				group: "Lane の端末",
				cssVar: "--terminal-font-size",
				initial: 16,
				constraints: { min: 10, max: 24, step: 0.5 },
			},
			{
				key: "terminal.line.height",
				label: "端末の行の高さ",
				group: "Lane の端末",
				cssVar: "--terminal-line-height",
				initial: 1.27,
				constraints: { min: 1, max: 1.8, step: 0.01 },
			},
			{
				key: "terminal.letter.spacing",
				label: "端末の文字の間隔",
				group: "Lane の端末",
				cssVar: "--terminal-letter-spacing",
				initial: 0,
				constraints: { min: 0, max: 4, step: 1, unit: "px" },
			},
		],
	},
	{
		id: "devices",
		domId: "pane-devices",
		kinds: ["devices"],
		scene: { id: "devices-focus", name: "Devices Focus", description: "Devices 単独" },
		inCycle: true,
		order: 1,
	},
	{
		id: "empty",
		domId: "pane-empty",
		kinds: ["empty"],
		scene: { id: "empty", name: "Empty", description: "何も選択していない — placeholder のみ" },
		inCycle: false,
		order: 2,
	},
] as const satisfies readonly AppPaneDef[];

export type AppPane = (typeof APP_PANE_REGISTRY)[number];
export type AppPaneId = AppPane["id"];

export const EMPTY_APP_PANE: AppPane = APP_PANE_REGISTRY.find((p) => p.id === "empty")!;

export function appPanesByOrder<D extends AppPaneDef>(registry: readonly D[]): D[] {
	return [...registry].sort((a, b) => a.order - b.order);
}

export function appPaneIdsOf(registry: readonly AppPaneDef[]): string[] {
	return appPanesByOrder(registry).map((p) => p.id);
}

export function appPaneOfKind<D extends AppPaneDef>(
	registry: readonly D[],
	kind: string | null | undefined,
): D | undefined {
	if (!kind) return undefined;
	return registry.find((p) => p.kinds.includes(kind));
}

export function appPaneById<D extends AppPaneDef>(registry: readonly D[], id: string): D | undefined {
	return registry.find((p) => p.id === id);
}

export function appScenesOf(registry: readonly AppPaneDef[]): Scene[] {
	const ordered = appPanesByOrder(registry);
	const focusLayout = (focus: string): Layout => ({
		structure: { columns: ordered.map((p) => ({ panes: [p.id] })) },
		attention: Object.fromEntries(ordered.map((p) => [p.id, p.id === focus ? 1 : 0])),
	});
	return ordered.map((p) => ({
		id: p.scene.id,
		name: p.scene.name,
		description: p.scene.description,
		layout: focusLayout(p.id),
	}));
}

export function presetCycleOf(registry: readonly AppPaneDef[]): string[] {
	return appPanesByOrder(registry)
		.filter((p) => p.inCycle)
		.map((p) => p.scene.id);
}

const MAX_DIGIT_HOTKEYS = 9;

/** `Ctrl+Shift+数字` → 場の id。`event.key` は Shift で "1" → "!" に変わるので `event.code` で照合する。 */
export function sceneHotkeysOf(cycle: readonly string[]): Record<string, string> {
	return Object.fromEntries(
		cycle.slice(0, MAX_DIGIT_HOTKEYS).map((sceneId, i) => [`Digit${i + 1}`, sceneId]),
	);
}
