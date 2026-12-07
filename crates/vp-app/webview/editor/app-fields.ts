// ⚠️ 幅はテーマに入れない（持ち主は shell-layout.ts）。`:root` にも書かない — `#sidebar-root` / `#app-shell` が
// 同じ変数を inline で持つので、`:root` の値は子に負けて届かない。
import { type EditorField, type EditorHost, useEditorHost } from "@chronista-club/creo-ui-editor-host";
import type { Region } from "@chronista-club/creo-ui/shells";
import { onCleanup } from "solid-js";
import { APP_PANE_REGISTRY } from "../app-pane-registry";
import { EDGE_RESIDENT_REGISTRY } from "../edge-residents";
import {
	DEFAULT_RIGHT_PCT,
	DEFAULT_SIDEBAR,
	RIGHT_MAX_PCT,
	RIGHT_MIN_PCT,
	SIDEBAR_MAX,
	SIDEBAR_MIN,
	type ShellLayoutState,
	onShellLayoutChange,
	setPeekWidth,
	setRightPct,
	shellLayoutState,
} from "../shell-layout";
import { SHELL_RAILS } from "../src/sidebar/shell-rails";
import {
	type AppFieldSpec,
	type FieldConstraints,
	type FieldRegistrySource,
	collectBundledFields,
	managedVarsOf,
	semanticOfRegion,
} from "./field-spec";

export const APP_FIELD_REGISTRIES: readonly FieldRegistrySource[] = [
	{ prefix: "rail", region: "leftEdge", entries: SHELL_RAILS },
	{ prefix: "resident", region: "rightEdge", entries: EDGE_RESIDENT_REGISTRY },
	{ prefix: "pane", region: "center", entries: APP_PANE_REGISTRY },
];

const px = (min: number, max: number, step = 0.5): FieldConstraints => ({ min, max, step, unit: "px" });

/** ⚠️ id は保存済みテーマの key — 変えない・消さない（`app-fields.test.ts` の LEGACY_IDS）。 */
const BASE_FIELD_SPECS: readonly AppFieldSpec[] = [
	{ id: "sb.text.base", label: "本文", group: "文字サイズ", region: "leftEdge", cssVar: "--sb-text-base", initial: 13, constraints: px(10, 18) },
	{ id: "sb.text.hint", label: "補足", group: "文字サイズ", region: "leftEdge", cssVar: "--sb-text-hint", initial: 12, constraints: px(9, 16) },
	{ id: "sb.text.meta", label: "メタ情報", group: "文字サイズ", region: "leftEdge", cssVar: "--sb-text-meta", initial: 11, constraints: px(8, 15) },
	{ id: "sb.text.micro", label: "小さなラベル", group: "文字サイズ", region: "leftEdge", cssVar: "--sb-text-micro", initial: 10, constraints: px(7, 14) },
	{ id: "sb.background", label: "背景", group: "背景と文字", region: "leftEdge", cssVar: "--lg-void", initial: "#05070A" },
	{ id: "sb.panel", label: "メニュー・パネル", group: "背景と文字", region: "leftEdge", cssVar: "--lg-panel", initial: "#0A0E15" },
	{ id: "sb.text.primary", label: "本文の色", group: "背景と文字", region: "leftEdge", cssVar: "--lg-hot", initial: "#EAFBFF" },
	{ id: "sb.text.secondary", label: "補足の色", group: "背景と文字", region: "leftEdge", cssVar: "--lg-mute", initial: "#5C7A85" },
	{ id: "sb.text.tertiary", label: "控えめな文字", group: "背景と文字", region: "leftEdge", cssVar: "--lg-mute-2", initial: "#38525b" },
	{ id: "sb.border", label: "境界線", group: "背景と文字", region: "leftEdge", cssVar: "--lg-hairline", initial: "#12222b" },
	{ id: "sb.conn.auto", label: "操作のアクセント", group: "背景と文字", region: "leftEdge", cssVar: "--sb-conn-auto", initial: "#FFF76B" },
	{ id: "sb.veil", label: "重ねる光（hover・repo の地）", group: "背景と文字", region: "leftEdge", cssVar: "--lg-veil", initial: "#fff" },
	{ id: "sb.selection.bg", label: "Lane＋メイン背景", group: "選択行", region: "leftEdge", cssVar: "--sb-selection-bg", initial: "#151c27" },
	{ id: "sb.selection.border", label: "選択 Lane の輪郭色", group: "選択行", region: "leftEdge", cssVar: "--sb-selection-border", initial: "#68758b" },
	{ id: "sb.activity.thinking", label: "思考中", group: "状態ポイント", region: "leftEdge", cssVar: "--sb-activity-thinking", initial: "#c3b4e8" },
	{ id: "sb.activity.working", label: "作業中", group: "状態ポイント", region: "leftEdge", cssVar: "--sb-activity-working", initial: "#a7c9ec" },
	{ id: "sb.activity.waiting", label: "確認待ち", group: "状態ポイント", region: "leftEdge", cssVar: "--sb-activity-waiting", initial: "#ef777d" },
	{ id: "sb.activity.completed", label: "応答完了", group: "状態ポイント", region: "leftEdge", cssVar: "--sb-activity-completed", initial: "#527ec6" },
	{ id: "sb.activity.idle", label: "停止中", group: "状態ポイント", region: "leftEdge", cssVar: "--sb-activity-idle", initial: "#8c98a5" },
	{ id: "sb.activity.error", label: "エラー", group: "状態ポイント", region: "leftEdge", cssVar: "--sb-activity-error", initial: "#ef777d" },
	{ id: "sb.selection.width", label: "選択 Lane の線幅", group: "選択行", region: "leftEdge", cssVar: "--sb-selection-width", initial: 1, constraints: px(0, 3) },
	{ id: "chat.text.body", label: "本文", group: "Chat の文字", region: "center", cssVar: "--chat-text-body", initial: 15, constraints: px(12, 22) },
	{ id: "chat.text.user", label: "自分のメッセージ", group: "Chat の文字", region: "center", cssVar: "--chat-text-user", initial: 13.5, constraints: px(10, 20) },
	{ id: "chat.text.tool", label: "ツール・思考", group: "Chat の文字", region: "center", cssVar: "--chat-text-tool", initial: 12, constraints: px(9, 17) },
	{ id: "chat.text.meta", label: "メタ情報", group: "Chat の文字", region: "center", cssVar: "--chat-text-meta", initial: 11, constraints: px(8, 15) },
	{ id: "chat.text.micro", label: "詳細ラベル", group: "Chat の文字", region: "center", cssVar: "--chat-text-micro", initial: 10, constraints: px(7, 14) },
	{ id: "shell.center.nameplate.height", label: "pane の名札の高さ", group: "pane の名札", region: "center", cssVar: "--vp-nameplate-h", initial: 28, constraints: px(22, 40, 1) },
	{ id: "shell.resizer.breathe.ms", label: "境界の明滅周期", group: "境界の動き", cssVar: "--vp-resizer-breathe-ms", initial: 1694, constraints: { min: 300, max: 2000, step: 1, unit: "ms" } },
	{ id: "shell.resizer.breathe.dip", label: "境界の沈み込み", group: "境界の動き", cssVar: "--vp-resizer-breathe-dip", initial: 0.775, constraints: { min: 0.2, max: 1, step: 0.025 } },
	{ id: "shell.center.perspective", label: "3D 奥行き遠近感", group: "3D 空間の動き", region: "center", cssVar: "--vp-stage-perspective", initial: 1400, constraints: px(600, 2400, 20) },
	{ id: "shell.center.depthZ", label: "訪問時の背景退避の深さ", group: "3D 空間の動き", region: "center", cssVar: "--vp-scene-depth-z", initial: -72, constraints: px(-180, 0, 2) },
	{ id: "shell.center.depthTilt", label: "訪問時の背景チルト角", group: "3D 空間の動き", region: "center", cssVar: "--vp-scene-tilt-deg", initial: 1.5, constraints: { min: 0, max: 8, step: 0.25, unit: "deg" } },
	{ id: "shell.leftEdge.hingeDeg", label: "Peek 開閉の立体ヒンジ角", group: "3D 空間の動き", region: "leftEdge", cssVar: "--vp-rail-hinge-deg", initial: 14, constraints: { min: 0, max: 30, step: 1, unit: "deg" } },
];

export interface ShellLayoutFieldSpec {
	readonly id: string;
	readonly label: string;
	readonly group: string;
	readonly region: "leftEdge" | "rightEdge";
	readonly initial: number;
	readonly constraints: FieldConstraints;
	read(state: Readonly<ShellLayoutState>): number;
	write(value: number): void;
}

export const SHELL_LAYOUT_FIELDS: readonly ShellLayoutFieldSpec[] = [
	{
		id: "shell.leftEdge.peek.width",
		label: "左 peek の幅",
		group: "幅",
		region: "leftEdge",
		initial: DEFAULT_SIDEBAR,
		constraints: { min: SIDEBAR_MIN, max: SIDEBAR_MAX, step: 1, unit: "px" },
		read: (s) => s.sidebarWidth,
		write: setPeekWidth,
	},
	{
		id: "shell.rightEdge.width",
		label: "右の幅（画面に対する割合）",
		group: "幅",
		region: "rightEdge",
		initial: DEFAULT_RIGHT_PCT,
		constraints: { min: RIGHT_MIN_PCT, max: RIGHT_MAX_PCT, step: 0.5, unit: "%" },
		read: (s) => s.rightSidebarPct,
		write: setRightPct,
	},
];

const LAYOUT_FIELD_IDS: ReadonlySet<string> = new Set(SHELL_LAYOUT_FIELDS.map((f) => f.id));

export function appFieldSpecs(registries: readonly FieldRegistrySource[] = APP_FIELD_REGISTRIES): AppFieldSpec[] {
	return [...BASE_FIELD_SPECS, ...collectBundledFields(registries)];
}

const APP_FIELD_REGION: ReadonlyMap<string, Region | undefined> = new Map([
	...appFieldSpecs().map((s) => [s.id, s.region] as const),
	...SHELL_LAYOUT_FIELDS.map((f) => [f.id, f.region] as const),
]);

export function appFieldRegion(id: string): Region | undefined {
	return APP_FIELD_REGION.get(id);
}

export function isShellLayoutField(id: string): boolean {
	return LAYOUT_FIELD_IDS.has(id);
}

const CREO_MANAGED_VAR = /^--(?:color-(?:brand|surface)-|typography-|layout-gap-sibling$|_)/;
const APP_MANAGED_VARS = managedVarsOf(appFieldSpecs());

export function isEditorManagedVar(name: string): boolean {
	return CREO_MANAGED_VAR.test(name) || APP_MANAGED_VARS.has(name);
}

/** 既定値は stylesheet に残す（初期値に戻したら inline を消す）— テーマのプリセットの値が流れ込めるように。 */
function cssField(spec: AppFieldSpec, computed: CSSStyleDeclaration): EditorField {
	const initial = typeof spec.initial === "number" ? spec.initial : computed.getPropertyValue(spec.cssVar).trim() || spec.initial;
	return {
		id: spec.id,
		label: spec.label,
		cssVar: spec.cssVar,
		initial,
		group: spec.group,
		constraints: spec.constraints,
		type: typeof initial === "number" ? "number" : "color",
		semantic: semanticOfRegion(spec.region),
		scope: "token",
		apply: (value) => {
			if (value === initial) document.documentElement.style.removeProperty(spec.cssVar);
		},
	};
}

function layoutField(spec: ShellLayoutFieldSpec): EditorField {
	return {
		id: spec.id,
		label: spec.label,
		group: spec.group,
		initial: spec.initial,
		constraints: spec.constraints,
		type: "number",
		semantic: semanticOfRegion(spec.region),
		scope: "instance",
	};
}

export function appFields(registries: readonly FieldRegistrySource[] = APP_FIELD_REGISTRIES): EditorField[] {
	const computed = getComputedStyle(document.documentElement);
	return [...SHELL_LAYOUT_FIELDS.map(layoutField), ...appFieldSpecs(registries).map((spec) => cssField(spec, computed))];
}

// shell-layout → Editor の写し返しは silent（書き口への送り返し・テーマ保存・Link 送信を起こさない）。
// 書き口は値を丸めて同値なら何もしないので、送った後も写し返して丸め前の値を Editor に残さない。
export function bindShellLayoutFields(host: EditorHost): () => void {
	const sync = (state: Readonly<ShellLayoutState>) => {
		for (const f of SHELL_LAYOUT_FIELDS) {
			const value = f.read(state);
			if (host.getValue(f.id) !== value) host.setValue(f.id, value, { silent: true });
		}
	};
	const offs = SHELL_LAYOUT_FIELDS.map((f) =>
		host.subscribe<unknown>(f.id, (value) => {
			if (typeof value === "number") f.write(value);
			sync(shellLayoutState());
		}),
	);
	sync(shellLayoutState());
	offs.push(onShellLayoutChange(sync));
	return () => {
		for (const off of offs) off();
	};
}

export function AppTokenBinds() {
	const host = useEditorHost();
	onCleanup(host.register(appFields()));
	onCleanup(bindShellLayoutFields(host));
	return null;
}
