/** chat 入力の slash 補完の判断。候補は `system/init` の `slash_commands[]` だけを信じる（CLI 側で絞り込み済み — 除外リストを持たない）。 */

/** slash 補完の絞り込み語（`/` 抜き）。行頭でしか効かず、空白が来たら引数なので閉じる。 */
export function slashQuery(text: string): string | null {
	if (!text.startsWith("/")) return null;
	const rest = text.slice(1);
	if (/\s/.test(rest)) return null;
	return rest;
}

export function filterSlashCommands(
	all: readonly string[],
	query: string,
): string[] {
	if (query === "") return [...all];
	const q = query.toLowerCase();
	const rank = (name: string): number => {
		const n = name.toLowerCase();
		const at = n.indexOf(":");
		const tail = at >= 0 ? n.slice(at + 1) : n;
		if (n.startsWith(q)) return 0;
		if (tail.startsWith(q)) return 1;
		if (n.includes(q)) return 2;
		return -1;
	};
	return (
		all
			.map((name) => ({ name, r: rank(name) }))
			.filter((x) => x.r >= 0)
			// 同順位は短い順 — 辞書順だけだと `plugin:skill` 形式が組み込みを追い越す。
			.sort(
				(a, b) =>
					a.r - b.r ||
					a.name.length - b.name.length ||
					a.name.localeCompare(b.name),
			)
			.map((x) => x.name)
	);
}

export function moveSelection(at: number, dir: -1 | 1, len: number): number {
	if (len <= 0) return 0;
	return (at + dir + len) % len;
}

/** 確定後の入力欄。末尾に空白を足す（無いと次の打鍵が絞り込みに食われ引数を打てない）。 */
export function applyCompletion(name: string): string {
	return `/${name} `;
}
