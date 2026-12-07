import type { EditorField, EditorSemantic } from "@chronista-club/creo-ui-editor-host";
import type { Region } from "@chronista-club/creo-ui/shells";
import type { EditorSection } from "./EditorPanel";

export interface FieldConstraints {
	readonly min?: number;
	readonly max?: number;
	readonly step?: number;
	readonly unit?: string;
}

/** ⚠️ `cssVar` は `:root` に既定値の宣言がある token に限る — 要素側で同じ変数を宣言していると、`:root` の inline style は子孫に届かない。 */
export interface BundledFieldSpec {
	readonly key: string;
	readonly label: string;
	readonly group: string;
	readonly cssVar: string;
	readonly initial: number | string;
	readonly constraints?: FieldConstraints;
}

export interface AppFieldSpec {
	readonly id: string;
	readonly label: string;
	readonly group: string;
	readonly region?: Region;
	readonly cssVar: string;
	readonly initial: number | string;
	readonly constraints?: FieldConstraints;
}

export interface FieldRegistrySource {
	readonly prefix: string;
	readonly region: Region;
	readonly entries: readonly { readonly id: string; readonly fields?: readonly BundledFieldSpec[] }[];
}

export function collectBundledFields(sources: readonly FieldRegistrySource[]): AppFieldSpec[] {
	const out: AppFieldSpec[] = [];
	for (const source of sources) {
		for (const entry of source.entries) {
			for (const f of entry.fields ?? []) {
				out.push({
					id: `${source.prefix}.${entry.id}.${f.key}`,
					label: f.label,
					group: f.group,
					region: source.region,
					cssVar: f.cssVar,
					initial: f.initial,
					...(f.constraints ? { constraints: f.constraints } : {}),
				});
			}
		}
	}
	return out;
}

export function semanticOfRegion(region: Region | undefined): EditorSemantic {
	switch (region) {
		case "leftEdge":
			return "source";
		case "rightEdge":
			return "tool";
		case "downEdge":
			return "utility";
		default:
			return "global";
	}
}

/** 保存済みテーマの互換のためだけに登録する field（値は読むが、どのタブにも出さない）。 */
const HIDDEN_FIELD_IDS: ReadonlySet<string> = new Set([
	"sb.text.base",
	"typography.size.xs",
	"typography.size.s",
	"typography.size.m",
	"typography.size.xl",
	"layout.gap.sibling",
]);

// ⚠️ タブは semantic からは決めない — creo-ui の token 自動発見は semantic が既定で `tool` なので、VP の左右の edge に混ざる。
export function editorSectionOf(
	field: Pick<EditorField, "id" | "scope">,
	region: Region | undefined,
): Exclude<EditorSection, "MIDI"> | undefined {
	if (field.scope === "component") return "COMPONENT";
	if (HIDDEN_FIELD_IDS.has(field.id)) return undefined;
	if (field.id.startsWith("chat.")) return "CHAT";
	if (region === "leftEdge" || region === "rightEdge") return "SIDEBAR";
	return "THEME";
}

export function managedVarsOf(specs: readonly AppFieldSpec[]): ReadonlySet<string> {
	return new Set(specs.map((s) => s.cssVar));
}
