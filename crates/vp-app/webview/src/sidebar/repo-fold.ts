export interface FoldContent {
	hint: boolean;
	subs: number;
	sessions: number;
	form: boolean;
}

export function foldItemCount(c: FoldContent): number {
	if (c.hint) return 1;
	return c.subs + c.sessions + (c.form ? 1 : 0);
}

export function foldedSummary(c: FoldContent): string | null {
	if (c.hint) return null;
	const parts: string[] = [];
	if (c.subs > 0) parts.push(`sub lane ${c.subs} 本`);
	if (c.sessions > 0) parts.push(`追加セッション ${c.sessions} 個`);
	if (c.form) parts.push("lane 作成フォーム");
	return parts.length > 0 ? `${parts.join("・")}を畳んでいます` : null;
}
